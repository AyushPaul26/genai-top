pub mod grpc;
pub mod http;

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::{AppError, Result};
use crate::ingest::grpc::OtlpGrpcService;
use crate::ingest::http::{HttpState, build_router};
use crate::pricing::PricingEngine;
use crate::store::Store;

#[derive(Debug, Clone)]
pub struct CollectorConfig {
    pub http_addr: Option<SocketAddr>,
    pub grpc_addr: Option<SocketAddr>,
}

pub struct CollectorHandle {
    pub http_addr: Option<SocketAddr>,
    pub grpc_addr: Option<SocketAddr>,
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

impl CollectorHandle {
    pub async fn start(
        config: CollectorConfig,
        store: Store,
        pricing: Arc<PricingEngine>,
    ) -> Result<Self> {
        let cancel = CancellationToken::new();
        let mut tasks = Vec::new();
        let mut bound_http = None;
        let mut bound_grpc = None;

        if let Some(addr) = config.http_addr {
            let listener = TcpListener::bind(addr).await.map_err(|e| {
                AppError::Ingest(format!("failed to bind OTLP/HTTP on {addr}: {e}"))
            })?;
            let local_addr = listener.local_addr()?;
            bound_http = Some(local_addr);

            let router = build_router(HttpState {
                store: store.clone(),
                pricing: Arc::clone(&pricing),
            });
            let shutdown_tok = cancel.clone();
            let handle = tokio::spawn(async move {
                let server = axum::serve(listener, router).with_graceful_shutdown(async move {
                    shutdown_tok.cancelled().await;
                });
                if let Err(e) = server.await {
                    tracing::error!(error = %e, "OTLP/HTTP server exited with error");
                }
            });
            tasks.push(handle);
        }

        if let Some(addr) = config.grpc_addr {
            let listener = TcpListener::bind(addr).await.map_err(|e| {
                AppError::Ingest(format!("failed to bind OTLP/gRPC on {addr}: {e}"))
            })?;
            let local_addr = listener.local_addr()?;
            bound_grpc = Some(local_addr);

            let svc = OtlpGrpcService::new(store.clone(), Arc::clone(&pricing)).into_server();
            let incoming = TcpListenerStream(listener);
            let shutdown_tok = cancel.clone();
            let handle = tokio::spawn(async move {
                let res = tonic::transport::Server::builder()
                    .add_service(svc)
                    .serve_with_incoming_shutdown(incoming, async move {
                        shutdown_tok.cancelled().await;
                    })
                    .await;
                if let Err(e) = res {
                    tracing::error!(error = %e, "OTLP/gRPC server exited with error");
                }
            });
            tasks.push(handle);
        }

        Ok(Self {
            http_addr: bound_http,
            grpc_addr: bound_grpc,
            cancel,
            tasks,
        })
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Gracefully stops HTTP & gRPC listeners and waits for in-flight requests to drain.
    pub async fn shutdown(self) {
        self.cancel.cancel();
        for task in self.tasks {
            let _ = task.await;
        }
    }
}

/// Minimal `tokio_stream`-free `Stream` wrapper over `tokio::net::TcpListener` for `tonic::transport::Server`.
struct TcpListenerStream(TcpListener);

impl tonic::codegen::tokio_stream::Stream for TcpListenerStream {
    type Item = std::io::Result<TcpStream>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.0.poll_accept(cx) {
            Poll::Ready(Ok((stream, _))) => Poll::Ready(Some(Ok(stream))),
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
            Poll::Pending => Poll::Pending,
        }
    }
}
