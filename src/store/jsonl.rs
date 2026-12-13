use std::collections::BTreeMap;
use std::io::{Read, Write};

use flate2::read::GzDecoder;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{
    AnyValue, ArrayValue, InstrumentationScope, KeyValue, KeyValueList, any_value::Value,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span, Status, span::Event};
use prost::Message as ProstMessage;
use rusqlite::Connection;
use serde_json::Value as JsonValue;

use crate::error::{AppError, Result};
use crate::model::{NormalizedSpan, SpanAttribute, TraceQuery, TraceSort};
use crate::normalize::normalize_export_request;
use crate::pricing::PricingEngine;
use crate::store::read::{get_span_detail, get_trace_spans, list_traces, resolve_trace_id};
use crate::store::write::current_time_ns;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    OtlpJsonl,
    NormalizedJsonl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestFormat {
    Auto,
    OtlpJson,
    OtlpProto,
}

/// Decodes OTLP/JSON with resilient normalization fallback (Amendment 3).
/// Shared between OTLP HTTP receiver and JSONL file ingest.
pub fn decode_otlp_json_bytes(bytes: &[u8]) -> Result<ExportTraceServiceRequest> {
    if let Ok(req) = serde_json::from_slice::<ExportTraceServiceRequest>(bytes) {
        return Ok(req);
    }
    let mut val: JsonValue = serde_json::from_slice(bytes)?;
    normalize_otlp_json_value(&mut val);
    let req: ExportTraceServiceRequest = serde_json::from_value(val)?;
    Ok(req)
}

/// Normalizes real-world OTLP/JSON quirks so `opentelemetry-proto`'s strict serde accepts them:
/// - Converts `SPAN_KIND_*` / `STATUS_CODE_*` string enums to integers
/// - Injects `"values": []` into empty `{}` `arrayValue` / `kvlistValue` objects
/// - Strips `null`-valued proto fields
/// - Converts numeric `*UnixNano` timestamps to strings
/// - Normalizes `"NaN"` / `"Infinity"` / `"-Infinity"` in `doubleValue` and strips unknown AnyValue keys
pub fn normalize_otlp_json_value(v: &mut JsonValue) {
    match v {
        JsonValue::Array(arr) => {
            for item in arr {
                normalize_otlp_json_value(item);
            }
        }
        JsonValue::Object(map) => {
            // Strip null-valued proto fields before descending.
            map.retain(|_, val| !val.is_null());

            // Convert string enums for Span.kind
            if let Some(kind_val) = map.get_mut("kind")
                && let Some(s) = kind_val.as_str()
            {
                let code = match s {
                    "SPAN_KIND_UNSPECIFIED" => 0,
                    "SPAN_KIND_INTERNAL" => 1,
                    "SPAN_KIND_SERVER" => 2,
                    "SPAN_KIND_CLIENT" => 3,
                    "SPAN_KIND_PRODUCER" => 4,
                    "SPAN_KIND_CONSUMER" => 5,
                    _ => s.parse::<i32>().unwrap_or(0),
                };
                *kind_val = JsonValue::Number(code.into());
            }

            // Convert string enums for Status.code
            if let Some(code_val) = map.get_mut("code")
                && let Some(s) = code_val.as_str()
            {
                let code = match s {
                    "STATUS_CODE_UNSET" => 0,
                    "STATUS_CODE_OK" => 1,
                    "STATUS_CODE_ERROR" => 2,
                    _ => s.parse::<i32>().unwrap_or(0),
                };
                *code_val = JsonValue::Number(code.into());
            }

            // Convert numeric *UnixNano timestamps to strings (expected by opentelemetry-proto serde).
            for ts_key in ["startTimeUnixNano", "endTimeUnixNano", "timeUnixNano"] {
                if let Some(ts_val) = map.get_mut(ts_key)
                    && let Some(n) = ts_val.as_u64()
                {
                    *ts_val = JsonValue::String(n.to_string());
                }
            }

            // Convert intValue numbers to string or keep valid i64; handle doubleValue NaN/Inf.
            if let Some(dv) = map.get_mut("doubleValue")
                && let Some(s) = dv.as_str()
            {
                match s {
                    "NaN" | "Infinity" | "-Infinity" => {
                        *dv = serde_json::Number::from_f64(0.0)
                            .map(JsonValue::Number)
                            .unwrap_or(JsonValue::Null);
                    }
                    other => {
                        if let Ok(parsed) = other.parse::<f64>()
                            && let Some(num) = serde_json::Number::from_f64(parsed)
                        {
                            *dv = JsonValue::Number(num);
                        }
                    }
                }
            }

            // Ensure arrayValue / kvlistValue always have `"values": []` if omitted.
            for container_key in ["arrayValue", "kvlistValue"] {
                if let Some(JsonValue::Object(inner)) = map.get_mut(container_key)
                    && !inner.contains_key("values")
                {
                    inner.insert("values".to_string(), JsonValue::Array(Vec::new()));
                }
            }

            // Strip unknown keys inside AnyValue objects (objects that look like AnyValue).
            const ANY_VALUE_KEYS: &[&str] = &[
                "stringValue",
                "boolValue",
                "intValue",
                "doubleValue",
                "arrayValue",
                "kvlistValue",
                "bytesValue",
                "stringValueStrindex",
            ];
            let has_any_value_key = map.keys().any(|k| ANY_VALUE_KEYS.contains(&k.as_str()));
            if has_any_value_key {
                map.retain(|k, _| ANY_VALUE_KEYS.contains(&k.as_str()));
            }

            // Recurse into children.
            for val in map.values_mut() {
                normalize_otlp_json_value(val);
            }
        }
        _ => {}
    }
}

/// Reads OTLP JSON, OTLP NDJSON, or OTLP protobuf (with automatic gzip detection) and normalizes spans.
pub fn parse_ingest_reader<R: Read>(
    mut reader: R,
    format: IngestFormat,
    pricing: &PricingEngine,
) -> Result<(Vec<NormalizedSpan>, i64)> {
    let mut raw = Vec::new();
    reader.read_to_end(&mut raw)?;
    if raw.is_empty() {
        return Ok((Vec::new(), 0));
    }

    let bytes = if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        let mut decoder = GzDecoder::new(raw.as_slice());
        let mut out = Vec::new();
        decoder.read_to_end(&mut out)?;
        out
    } else {
        raw
    };

    let now_ns = current_time_ns();
    let effective_fmt = match format {
        IngestFormat::Auto => {
            let trimmed = bytes.iter().copied().find(|b| !b.is_ascii_whitespace());
            if trimmed == Some(b'{') {
                IngestFormat::OtlpJson
            } else {
                IngestFormat::OtlpProto
            }
        }
        other => other,
    };

    match effective_fmt {
        IngestFormat::OtlpProto => {
            let req = ExportTraceServiceRequest::decode(bytes.as_slice())?;
            let res = normalize_export_request(&req, pricing, now_ns);
            Ok((res.spans, res.rejected_spans))
        }
        IngestFormat::OtlpJson => {
            // Try as a single JSON document first; if that fails, parse line-by-line NDJSON.
            if let Ok(req) = decode_otlp_json_bytes(&bytes) {
                let res = normalize_export_request(&req, pricing, now_ns);
                return Ok((res.spans, res.rejected_spans));
            }
            let text = std::str::from_utf8(&bytes)
                .map_err(|e| AppError::Ingest(format!("invalid UTF-8 JSON input: {e}")))?;
            let mut all_spans = Vec::new();
            let mut total_rejected = 0i64;
            for (idx, line) in text.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let req = decode_otlp_json_bytes(trimmed.as_bytes()).map_err(|e| {
                    AppError::Ingest(format!("failed to parse OTLP JSON line {}: {e}", idx + 1))
                })?;
                let res = normalize_export_request(&req, pricing, now_ns);
                all_spans.extend(res.spans);
                total_rejected += res.rejected_spans;
            }
            Ok((all_spans, total_rejected))
        }
        IngestFormat::Auto => unreachable!(),
    }
}

/// Exports stored traces in either replayable OTLP JSONL (grouped by resource & scope) or normalized JSONL.
pub fn export_traces<W: Write>(
    conn: &Connection,
    mut writer: W,
    format: ExportFormat,
    trace_prefix: Option<&str>,
    last_n: Option<usize>,
    raw_mode: bool,
) -> Result<usize> {
    let trace_ids: Vec<String> = if let Some(prefix) = trace_prefix {
        vec![resolve_trace_id(conn, prefix, raw_mode)?]
    } else {
        let query = TraceQuery {
            filter: String::new(),
            sort: TraceSort::Recent,
            raw_mode,
            limit: last_n,
        };
        list_traces(conn, &query)?
            .into_iter()
            .map(|t| t.trace_id)
            .collect()
    };

    let mut exported_count = 0usize;
    for tid in &trace_ids {
        let spans = get_trace_spans(conn, tid, raw_mode)?;
        let mut detailed = Vec::with_capacity(spans.len());
        for s in spans {
            if let Some(full) = get_span_detail(conn, &s.trace_id, &s.span_id)? {
                detailed.push(full);
            }
        }
        if detailed.is_empty() {
            continue;
        }
        match format {
            ExportFormat::OtlpJsonl => {
                let req = spans_to_otlp_request(&detailed);
                serde_json::to_writer(&mut writer, &req)?;
                writer.write_all(b"\n")?;
                exported_count += 1;
            }
            ExportFormat::NormalizedJsonl => {
                for span in &detailed {
                    serde_json::to_writer(&mut writer, span)?;
                    writer.write_all(b"\n")?;
                    exported_count += 1;
                }
            }
        }
    }
    writer.flush()?;
    Ok(exported_count)
}

/// Reconstructs an OTLP `ExportTraceServiceRequest` grouping spans by `(resource_attrs)` and `(scope_name, scope_version)` (Amendment 6).
pub fn spans_to_otlp_request(spans: &[NormalizedSpan]) -> ExportTraceServiceRequest {
    type ResourceKey = Vec<(String, String, String)>;
    type ScopeKey = (String, String, Vec<(String, String, String)>);

    let mut by_resource: BTreeMap<ResourceKey, BTreeMap<ScopeKey, Vec<Span>>> = BTreeMap::new();

    for ns in spans {
        let mut res_key: ResourceKey = ns
            .attributes
            .iter()
            .filter(|a| a.scope == "resource")
            .map(|a| (a.key.clone(), a.value_type.clone(), a.value_text.clone()))
            .collect();
        if res_key.is_empty() && !ns.service_name.is_empty() {
            res_key.push((
                "service.name".to_string(),
                "string".to_string(),
                ns.service_name.clone(),
            ));
        }
        res_key.sort();

        let mut scope_attrs: Vec<(String, String, String)> = ns
            .attributes
            .iter()
            .filter(|a| a.scope == "scope")
            .map(|a| (a.key.clone(), a.value_type.clone(), a.value_text.clone()))
            .collect();
        scope_attrs.sort();
        let scope_key: ScopeKey = (ns.scope_name.clone(), ns.scope_version.clone(), scope_attrs);

        let span_attrs: Vec<KeyValue> = ns
            .attributes
            .iter()
            .filter(|a| a.scope == "span")
            .map(span_attr_to_kv)
            .collect();

        let events: Vec<Event> = ns
            .events
            .iter()
            .map(|ev| {
                let attrs = serde_json::from_str::<JsonValue>(&ev.attributes_json)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .map(|obj| {
                        obj.into_iter()
                            .map(|(k, v)| KeyValue {
                                key: k,
                                value: Some(json_to_any_value(&v)),
                                ..Default::default()
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Event {
                    time_unix_nano: ev.time_ns.max(0) as u64,
                    name: ev.name.clone(),
                    attributes: attrs,
                    ..Default::default()
                }
            })
            .collect();

        let proto_span = Span {
            trace_id: hex::decode(&ns.trace_id).unwrap_or_default(),
            span_id: hex::decode(&ns.span_id).unwrap_or_default(),
            parent_span_id: if ns.parent_span_id.is_empty() {
                Vec::new()
            } else {
                hex::decode(&ns.parent_span_id).unwrap_or_default()
            },
            name: ns.name.clone(),
            kind: ns.otel_kind,
            start_time_unix_nano: ns.start_time_ns.max(0) as u64,
            end_time_unix_nano: ns.end_time_ns.max(0) as u64,
            attributes: span_attrs,
            events,
            status: Some(Status {
                message: ns.status_message.clone(),
                code: ns.status_code,
            }),
            ..Default::default()
        };

        by_resource
            .entry(res_key)
            .or_default()
            .entry(scope_key)
            .or_default()
            .push(proto_span);
    }

    let resource_spans = by_resource
        .into_iter()
        .map(|(res_key, scope_map)| {
            let res_attrs: Vec<KeyValue> = res_key
                .into_iter()
                .map(|(k, vt, text)| tuple_to_kv(k, &vt, &text))
                .collect();
            let scope_spans = scope_map
                .into_iter()
                .map(|((sname, sver, sattrs), spans)| {
                    let s_kvs: Vec<KeyValue> = sattrs
                        .into_iter()
                        .map(|(k, vt, text)| tuple_to_kv(k, &vt, &text))
                        .collect();
                    ScopeSpans {
                        scope: if sname.is_empty() && sver.is_empty() && s_kvs.is_empty() {
                            None
                        } else {
                            Some(InstrumentationScope {
                                name: sname,
                                version: sver,
                                attributes: s_kvs,
                                ..Default::default()
                            })
                        },
                        spans,
                        ..Default::default()
                    }
                })
                .collect();
            ResourceSpans {
                resource: Some(Resource {
                    attributes: res_attrs,
                    ..Default::default()
                }),
                scope_spans,
                ..Default::default()
            }
        })
        .collect();

    ExportTraceServiceRequest { resource_spans }
}

fn span_attr_to_kv(attr: &SpanAttribute) -> KeyValue {
    tuple_to_kv(attr.key.clone(), &attr.value_type, &attr.value_text)
}

fn tuple_to_kv(key: String, value_type: &str, value_text: &str) -> KeyValue {
    let val = match value_type {
        "int" => value_text
            .parse::<i64>()
            .map(Value::IntValue)
            .unwrap_or_else(|_| Value::StringValue(value_text.to_string())),
        "double" => value_text
            .parse::<f64>()
            .map(Value::DoubleValue)
            .unwrap_or_else(|_| Value::StringValue(value_text.to_string())),
        "bool" => value_text
            .parse::<bool>()
            .map(Value::BoolValue)
            .unwrap_or_else(|_| Value::StringValue(value_text.to_string())),
        "bytes" => hex::decode(value_text)
            .map(Value::BytesValue)
            .unwrap_or_else(|_| Value::StringValue(value_text.to_string())),
        "json" => serde_json::from_str::<JsonValue>(value_text)
            .map(|j| {
                json_to_any_value(&j)
                    .value
                    .unwrap_or(Value::StringValue(value_text.to_string()))
            })
            .unwrap_or_else(|_| Value::StringValue(value_text.to_string())),
        _ => Value::StringValue(value_text.to_string()),
    };
    KeyValue {
        key,
        value: Some(AnyValue { value: Some(val) }),
        ..Default::default()
    }
}

fn json_to_any_value(j: &JsonValue) -> AnyValue {
    let value = match j {
        JsonValue::String(s) => Some(Value::StringValue(s.clone())),
        JsonValue::Bool(b) => Some(Value::BoolValue(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(Value::IntValue(i))
            } else {
                n.as_f64().map(Value::DoubleValue)
            }
        }
        JsonValue::Array(arr) => Some(Value::ArrayValue(ArrayValue {
            values: arr.iter().map(json_to_any_value).collect(),
        })),
        JsonValue::Object(obj) => Some(Value::KvlistValue(KeyValueList {
            values: obj
                .iter()
                .map(|(k, v)| KeyValue {
                    key: k.clone(),
                    value: Some(json_to_any_value(v)),
                    ..Default::default()
                })
                .collect(),
        })),
        JsonValue::Null => None,
    };
    AnyValue { value }
}
