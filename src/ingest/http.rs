use std::io::Read;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use flate2::read::GzDecoder;
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use prost::Message as ProstMessage;

use crate::normalize::normalize_export_request;
use crate::pricing::PricingEngine;
use crate::store::Store;
use crate::store::jsonl::decode_otlp_json_bytes;
use crate::store::write::current_time_ns;

pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct HttpState {
    pub store: Store,
    pub pricing: Arc<PricingEngine>,
}

pub fn build_router(state: HttpState) -> Router {
    Router::new()
        .route("/v1/traces", post(handle_traces))
        .route("/v1/metrics", post(handle_noop_signal))
        .route("/v1/logs", post(handle_noop_signal))
        .route("/healthz", get(|| async { (StatusCode::OK, "ok") }))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Protobuf,
    Json,
    Unsupported,
}

fn parse_media_kind(headers: &HeaderMap) -> MediaKind {
    let Some(raw) = headers.get(header::CONTENT_TYPE) else {
        return MediaKind::Protobuf;
    };
    let Ok(s) = raw.to_str() else {
        return MediaKind::Unsupported;
    };
    let media_type = s
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match media_type.as_str() {
        "" | "application/x-protobuf" | "application/protobuf" => MediaKind::Protobuf,
        "application/json" => MediaKind::Json,
        _ => MediaKind::Unsupported,
    }
}

fn is_gzip_encoded(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|s| {
            s.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("gzip"))
        })
}

fn decode_body_bytes(headers: &HeaderMap, body: Bytes) -> Result<Vec<u8>, (StatusCode, String)> {
    if body.len() > MAX_BODY_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds 32 MiB limit".to_string(),
        ));
    }
    if !is_gzip_encoded(headers) {
        return Ok(body.to_vec());
    }
    let decoder = GzDecoder::new(body.as_ref());
    let mut limited = decoder.take((MAX_BODY_BYTES + 1) as u64);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid gzip body: {e}")))?;
    if out.len() > MAX_BODY_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "decompressed gzip body exceeds 32 MiB limit".to_string(),
        ));
    }
    Ok(out)
}

async fn handle_traces(
    State(state): State<HttpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let media = parse_media_kind(&headers);
    if media == MediaKind::Unsupported {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported Content-Type; expected application/x-protobuf or application/json",
        )
            .into_response();
    }

    let raw_bytes = match decode_body_bytes(&headers, body) {
        Ok(b) => b,
        Err((status, msg)) => return (status, msg).into_response(),
    };

    let export_req = match media {
        MediaKind::Protobuf => match ExportTraceServiceRequest::decode(raw_bytes.as_slice()) {
            Ok(req) => req,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("invalid OTLP protobuf: {e}"),
                )
                    .into_response();
            }
        },
        MediaKind::Json => match decode_otlp_json_bytes(&raw_bytes) {
            Ok(req) => req,
            Err(e) => {
                return (StatusCode::BAD_REQUEST, format!("invalid OTLP JSON: {e}"))
                    .into_response();
            }
        },
        MediaKind::Unsupported => unreachable!(),
    };

    let now_ns = current_time_ns();
    let normalized = normalize_export_request(&export_req, &state.pricing, now_ns);

    if !normalized.spans.is_empty()
        && let Err(e) = state.store.ingest_batch(normalized.spans).await
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("storage error: {e}"),
        )
            .into_response();
    }

    let resp_msg = ExportTraceServiceResponse {
        partial_success: if normalized.rejected_spans > 0 {
            Some(ExportTracePartialSuccess {
                rejected_spans: normalized.rejected_spans,
                error_message: "rejected spans with empty or all-zero trace_id/span_id".to_string(),
            })
        } else {
            None
        },
    };

    encode_trace_response(media, &resp_msg)
}

fn encode_trace_response(media: MediaKind, resp: &ExportTraceServiceResponse) -> Response {
    match media {
        MediaKind::Json => {
            let payload = serde_json::to_vec(resp).unwrap_or_else(|_| b"{}".to_vec());
            let mut res = (StatusCode::OK, payload).into_response();
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            res
        }
        MediaKind::Protobuf | MediaKind::Unsupported => {
            let payload = resp.encode_to_vec();
            let mut res = (StatusCode::OK, payload).into_response();
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/x-protobuf"),
            );
            res
        }
    }
}

/// No-op 200 OK handler for `/v1/metrics` and `/v1/logs` so OTel SDKs pointed at `:4318`
/// do not log retry errors (Amendment 3).
async fn handle_noop_signal(headers: HeaderMap, _body: Bytes) -> Response {
    match parse_media_kind(&headers) {
        MediaKind::Json => {
            let mut res = (StatusCode::OK, "{}").into_response();
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            res
        }
        MediaKind::Protobuf => {
            let mut res = (StatusCode::OK, Vec::<u8>::new()).into_response();
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/x-protobuf"),
            );
            res
        }
        MediaKind::Unsupported => (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported Content-Type",
        )
            .into_response(),
    }
}
