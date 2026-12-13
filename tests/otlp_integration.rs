use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;

use flate2::Compression;
use flate2::write::GzEncoder;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode, header};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use opentelemetry_proto::tonic::collector::trace::v1::trace_service_client::TraceServiceClient;
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value::Value};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span, Status};
use prost::Message as ProstMessage;
use tonic::codec::CompressionEncoding;

use genai_top::ingest::{CollectorConfig, CollectorHandle};
use genai_top::model::{PriceStatus, TraceQuery};
use genai_top::pricing::PricingEngine;
use genai_top::store::{Store, StoreConfig};

fn kv_str(k: &str, v: &str) -> KeyValue {
    KeyValue {
        key: k.to_string(),
        value: Some(AnyValue {
            value: Some(Value::StringValue(v.to_string())),
        }),
        ..Default::default()
    }
}

fn kv_int(k: &str, v: i64) -> KeyValue {
    KeyValue {
        key: k.to_string(),
        value: Some(AnyValue {
            value: Some(Value::IntValue(v)),
        }),
        ..Default::default()
    }
}

fn make_otlp_request(trace_hex: &str, span_hex: &str, model: &str) -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: vec![kv_str("service.name", "otlp-test-svc")],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                spans: vec![Span {
                    trace_id: hex::decode(trace_hex).unwrap(),
                    span_id: hex::decode(span_hex).unwrap(),
                    name: format!("chat {model}"),
                    kind: 3,
                    start_time_unix_nano: 1_770_000_000_000_000_000,
                    end_time_unix_nano: 1_770_000_000_400_000_000,
                    attributes: vec![
                        kv_str("gen_ai.operation.name", "chat"),
                        kv_str("gen_ai.provider.name", "openai"),
                        kv_str("gen_ai.request.model", model),
                        kv_int("gen_ai.usage.input_tokens", 2_000),
                        kv_int("gen_ai.usage.cache_read.input_tokens", 1_000),
                        kv_int("gen_ai.usage.output_tokens", 400),
                    ],
                    status: Some(Status {
                        code: 1,
                        message: String::new(),
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

async fn start_collector() -> (Store, CollectorHandle) {
    let store = Store::open(StoreConfig::ephemeral()).unwrap();
    let pricing = Arc::new(PricingEngine::new());
    let cfg = CollectorConfig {
        http_addr: Some("127.0.0.1:0".parse().unwrap()),
        grpc_addr: Some("127.0.0.1:0".parse().unwrap()),
    };
    let handle = CollectorHandle::start(cfg, store.clone(), pricing)
        .await
        .unwrap();
    (store, handle)
}

async fn post_http(
    addr: SocketAddr,
    path: &str,
    content_type: Option<&str>,
    gzip: bool,
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>) {
    let client = Client::builder(TokioExecutor::new()).build_http();
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(format!("http://{addr}{path}"));
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    if gzip {
        builder = builder.header(header::CONTENT_ENCODING, "gzip");
    }
    let req = builder.body(Full::new(Bytes::from(body))).unwrap();
    let resp = client.request(req).await.unwrap();
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, bytes)
}

fn gzip_compress(data: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

#[tokio::test]
async fn http_proto_json_resilient_gzip_noop_and_errors() {
    let (store, handle) = start_collector().await;
    let http_addr = handle.http_addr.unwrap();

    // 1. Standard protobuf
    let proto_req = make_otlp_request(
        "11111111111111111111111111111111",
        "1111111111111111",
        "gpt-4o",
    );
    let (st, resp_bytes) = post_http(
        http_addr,
        "/v1/traces",
        Some("application/x-protobuf"),
        false,
        proto_req.encode_to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let decoded = ExportTraceServiceResponse::decode(resp_bytes.as_slice()).unwrap();
    assert!(decoded.partial_success.is_none());

    // 2. Standard JSON
    let json_req = make_otlp_request(
        "22222222222222222222222222222222",
        "2222222222222222",
        "gpt-4o-mini",
    );
    let (st, _) = post_http(
        http_addr,
        "/v1/traces",
        Some("application/json"),
        false,
        serde_json::to_vec(&json_req).unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 3. Resilient JSON: string enums, numeric timestamps, empty arrayValue {}, parentSpanId: null, charset=utf-8
    let tricky_json = r#"{
        "resourceSpans": [{
            "resource": {
                "attributes": [
                    {"key": "service.name", "value": {"stringValue": "quirky-sdk"}},
                    {"key": "empty.tags", "value": {"arrayValue": {}}},
                    {"key": "empty.kv", "value": {"kvlistValue": {}}}
                ]
            },
            "scopeSpans": [{
                "spans": [{
                    "traceId": "33333333333333333333333333333333",
                    "spanId": "3333333333333333",
                    "parentSpanId": null,
                    "name": "chat claude-sonnet-4-5",
                    "kind": "SPAN_KIND_CLIENT",
                    "startTimeUnixNano": 1770000000000000000,
                    "endTimeUnixNano": 1770000000500000000,
                    "attributes": [
                        {"key": "gen_ai.operation.name", "value": {"stringValue": "chat"}},
                        {"key": "gen_ai.provider.name", "value": {"stringValue": "anthropic"}},
                        {"key": "gen_ai.request.model", "value": {"stringValue": "claude-sonnet-4-5"}},
                        {"key": "gen_ai.usage.input_tokens", "value": {"intValue": "500"}},
                        {"key": "gen_ai.usage.output_tokens", "value": {"intValue": "100"}}
                    ],
                    "events": null,
                    "links": null,
                    "status": {"code": "STATUS_CODE_ERROR", "message": "rate limited"}
                }]
            }]
        }]
    }"#;
    let (st, _) = post_http(
        http_addr,
        "/v1/traces",
        Some("application/json; charset=utf-8"),
        false,
        tricky_json.as_bytes().to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 4. Gzip protobuf & gzip JSON
    let gz_proto = make_otlp_request(
        "44444444444444444444444444444444",
        "4444444444444444",
        "gpt-4o",
    );
    let (st, _) = post_http(
        http_addr,
        "/v1/traces",
        Some("application/x-protobuf"),
        true,
        gzip_compress(&gz_proto.encode_to_vec()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let gz_json = make_otlp_request(
        "55555555555555555555555555555555",
        "5555555555555555",
        "gpt-4o",
    );
    let (st, _) = post_http(
        http_addr,
        "/v1/traces",
        Some("application/json"),
        true,
        gzip_compress(&serde_json::to_vec(&gz_json).unwrap()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 5. Gzip zip-bomb (> 32 MiB decompressed) -> 413 Payload Too Large
    let big_payload = vec![b' '; 33 * 1024 * 1024];
    let compressed_bomb = gzip_compress(&big_payload);
    assert!(compressed_bomb.len() < 1024 * 1024); // tiny on wire, huge decompressed
    let (st, _) = post_http(
        http_addr,
        "/v1/traces",
        Some("application/json"),
        true,
        compressed_bomb,
    )
    .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);

    // 6. Error codes: malformed proto (400), malformed JSON (400), unsupported CT (415)
    let (st, _) = post_http(
        http_addr,
        "/v1/traces",
        Some("application/x-protobuf"),
        false,
        vec![0xff, 0xff, 0xff, 0xff],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = post_http(
        http_addr,
        "/v1/traces",
        Some("application/json"),
        false,
        b"{not valid json".to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = post_http(
        http_addr,
        "/v1/traces",
        Some("text/plain"),
        false,
        b"hello".to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // 7. No-op /v1/logs & /v1/metrics -> 200 OK
    let (st, _) = post_http(
        http_addr,
        "/v1/logs",
        Some("application/json"),
        false,
        b"{}".to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = post_http(
        http_addr,
        "/v1/metrics",
        Some("application/x-protobuf"),
        false,
        Vec::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 8. All-zero trace_id rejected via partial_success
    let bad_req = make_otlp_request(
        "00000000000000000000000000000000",
        "9999999999999999",
        "gpt-4o",
    );
    let (st, resp_bytes) = post_http(
        http_addr,
        "/v1/traces",
        Some("application/x-protobuf"),
        false,
        bad_req.encode_to_vec(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let decoded = ExportTraceServiceResponse::decode(resp_bytes.as_slice()).unwrap();
    assert_eq!(decoded.partial_success.unwrap().rejected_spans, 1);

    // Verify all 5 valid traces persisted and priced
    let traces = store.list_traces(&TraceQuery::default()).unwrap();
    assert_eq!(traces.len(), 5);
    let tricky = store
        .get_span_detail("33333333333333333333333333333333", "3333333333333333")
        .unwrap()
        .unwrap();
    assert_eq!(tricky.status_code, 2);
    assert_eq!(tricky.cost.price_status, PriceStatus::Priced);
    assert!(tricky.cost.total_cost_usd > 0.0);

    handle.shutdown().await;
    store.shutdown();
}

#[tokio::test]
async fn grpc_plain_gzip_and_50_way_concurrent_burst() {
    let (store, handle) = start_collector().await;
    let http_addr = handle.http_addr.unwrap();
    let grpc_addr = handle.grpc_addr.unwrap();
    let grpc_uri = format!("http://{grpc_addr}");

    // Plain gRPC
    let mut client = TraceServiceClient::connect(grpc_uri.clone()).await.unwrap();
    client
        .export(make_otlp_request(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaa",
            "gpt-4o",
        ))
        .await
        .unwrap();

    // Gzip-compressed gRPC
    let mut gz_client = TraceServiceClient::connect(grpc_uri.clone())
        .await
        .unwrap()
        .send_compressed(CompressionEncoding::Gzip)
        .accept_compressed(CompressionEncoding::Gzip);
    gz_client
        .export(make_otlp_request(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "bbbbbbbbbbbbbbbb",
            "claude-sonnet-4-5",
        ))
        .await
        .unwrap();

    // 50-way concurrent HTTP + gRPC burst
    let mut tasks = Vec::new();
    for i in 1..=50u64 {
        let tid = format!("{:032x}", 0x1000 + i);
        let sid = format!("{:016x}", 0x2000 + i);
        if i % 2 == 0 {
            let uri = grpc_uri.clone();
            tasks.push(tokio::spawn(async move {
                let mut c = TraceServiceClient::connect(uri).await.unwrap();
                c.export(make_otlp_request(&tid, &sid, "gpt-4o-mini"))
                    .await
                    .unwrap();
            }));
        } else {
            tasks.push(tokio::spawn(async move {
                let req = make_otlp_request(&tid, &sid, "gpt-4o-mini");
                let (st, _) = post_http(
                    http_addr,
                    "/v1/traces",
                    Some("application/x-protobuf"),
                    false,
                    req.encode_to_vec(),
                )
                .await;
                assert_eq!(st, StatusCode::OK);
            }));
        }
    }
    for t in tasks {
        t.await.unwrap();
    }

    let traces = store.list_traces(&TraceQuery::default()).unwrap();
    assert_eq!(traces.len(), 52);

    handle.shutdown().await;
    store.shutdown();
}
