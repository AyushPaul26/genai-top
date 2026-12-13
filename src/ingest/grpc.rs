use std::sync::Arc;

use opentelemetry_proto::tonic::collector::trace::v1::trace_service_server::{
    TraceService, TraceServiceServer,
};
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use tonic::codec::CompressionEncoding;
use tonic::{Request, Response, Status};

use crate::ingest::http::MAX_BODY_BYTES;
use crate::normalize::normalize_export_request;
use crate::pricing::PricingEngine;
use crate::store::Store;
use crate::store::write::current_time_ns;

#[derive(Clone)]
pub struct OtlpGrpcService {
    store: Store,
    pricing: Arc<PricingEngine>,
}

impl OtlpGrpcService {
    pub fn new(store: Store, pricing: Arc<PricingEngine>) -> Self {
        Self { store, pricing }
    }

    pub fn into_server(self) -> TraceServiceServer<Self> {
        TraceServiceServer::new(self)
            .accept_compressed(CompressionEncoding::Gzip)
            .send_compressed(CompressionEncoding::Gzip)
            .max_decoding_message_size(MAX_BODY_BYTES)
    }
}

#[tonic::async_trait]
impl TraceService for OtlpGrpcService {
    async fn export(
        &self,
        request: Request<ExportTraceServiceRequest>,
    ) -> std::result::Result<Response<ExportTraceServiceResponse>, Status> {
        let req = request.into_inner();
        let now_ns = current_time_ns();
        let normalized = normalize_export_request(&req, &self.pricing, now_ns);

        if !normalized.spans.is_empty() {
            self.store
                .ingest_batch(normalized.spans)
                .await
                .map_err(|e| Status::internal(format!("storage error: {e}")))?;
        }

        let resp = ExportTraceServiceResponse {
            partial_success: if normalized.rejected_spans > 0 {
                Some(ExportTracePartialSuccess {
                    rejected_spans: normalized.rejected_spans,
                    error_message: "rejected spans with empty or all-zero trace_id/span_id"
                        .to_string(),
                })
            } else {
                None
            },
        };

        Ok(Response::new(resp))
    }
}
