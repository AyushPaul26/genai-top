pub mod jsonl;
pub mod read;
pub mod schema;
pub mod write;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use rusqlite::{Connection, OpenFlags};
use tokio::sync::{mpsc, oneshot, watch};

use crate::error::{AppError, Result};
use crate::model::{NormalizedSpan, SummaryStats, TraceQuery, TraceSummary};
use crate::stitch::StitchConfig;

const WRITER_CHANNEL_CAP: usize = 256;
const MAX_GROUP_COMMIT_BATCHES: usize = 32;

struct IngestBatch {
    spans: Vec<NormalizedSpan>,
    ack: oneshot::Sender<Result<()>>,
}

#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub path: Option<PathBuf>,
    pub read_only: bool,
    pub max_traces: usize,
    pub stitch: StitchConfig,
}

impl StoreConfig {
    pub fn ephemeral() -> Self {
        Self {
            path: None,
            read_only: false,
            max_traces: 1000,
            stitch: StitchConfig::default(),
        }
    }

    pub fn file(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            read_only: false,
            max_traces: 1000,
            stitch: StitchConfig::default(),
        }
    }

    pub fn read_only(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            read_only: true,
            max_traces: 0,
            stitch: StitchConfig::default(),
        }
    }
}

/// Cloneable handle to the SQLite WAL / in-memory store with a durable group-commit writer actor
/// and generation watch channel for low-CPU TUI live refresh.
#[derive(Clone)]
pub struct Store {
    reader: Arc<Mutex<Connection>>,
    writer_tx: Option<mpsc::Sender<IngestBatch>>,
    gen_rx: watch::Receiver<u64>,
    writer_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    is_read_only: bool,
    is_file_backed: bool,
    db_path: Option<PathBuf>,
}

impl Store {
    pub fn open(config: StoreConfig) -> Result<Self> {
        let (gen_tx, gen_rx) = watch::channel(0u64);

        if config.read_only {
            let path = config.path.as_ref().ok_or_else(|| {
                AppError::Usage("read-only mode requires a database file path".into())
            })?;
            if !path.exists() {
                return Err(AppError::NotFound(format!(
                    "database file does not exist: {}",
                    path.display()
                )));
            }
            let conn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            schema::configure_connection(&conn, false, true)?;
            schema::check_schema_version(&conn)?;
            return Ok(Self {
                reader: Arc::new(Mutex::new(conn)),
                writer_tx: None,
                gen_rx,
                writer_handle: Arc::new(Mutex::new(None)),
                is_read_only: true,
                is_file_backed: true,
                db_path: config.path,
            });
        }

        let (writer_conn, reader_arc, file_backed) = match config.path.as_ref() {
            Some(path) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)?;
                }
                let w_conn = Connection::open(path)?;
                schema::configure_connection(&w_conn, true, true)?;
                schema::init_schema(&w_conn)?;

                let r_conn = Connection::open_with_flags(
                    path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                schema::configure_connection(&r_conn, false, true)?;

                (
                    WriterConn::Owned(w_conn),
                    Arc::new(Mutex::new(r_conn)),
                    true,
                )
            }
            None => {
                let conn = Connection::open_in_memory()?;
                schema::configure_connection(&conn, true, false)?;
                schema::init_schema(&conn)?;
                let shared = Arc::new(Mutex::new(conn));
                (WriterConn::Shared(Arc::clone(&shared)), shared, false)
            }
        };

        let (tx, rx) = mpsc::channel::<IngestBatch>(WRITER_CHANNEL_CAP);
        let max_traces = config.max_traces;
        let stitch_cfg = config.stitch;

        let handle = std::thread::Builder::new()
            .name("genai-top-writer".to_string())
            .spawn(move || {
                run_writer_actor(writer_conn, rx, gen_tx, stitch_cfg, max_traces, file_backed);
            })?;

        Ok(Self {
            reader: reader_arc,
            writer_tx: Some(tx),
            gen_rx,
            writer_handle: Arc::new(Mutex::new(Some(handle))),
            is_read_only: false,
            is_file_backed: file_backed,
            db_path: config.path,
        })
    }

    pub fn is_read_only(&self) -> bool {
        self.is_read_only
    }

    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    pub fn generation_receiver(&self) -> watch::Receiver<u64> {
        self.gen_rx.clone()
    }

    pub fn current_generation(&self) -> u64 {
        *self.gen_rx.borrow()
    }

    /// Durably ingests a batch of normalized spans and resolves only after SQLite `COMMIT`.
    pub async fn ingest_batch(&self, spans: Vec<NormalizedSpan>) -> Result<()> {
        if spans.is_empty() {
            return Ok(());
        }
        let tx = self
            .writer_tx
            .as_ref()
            .ok_or_else(|| AppError::Usage("cannot ingest into a read-only store".into()))?;
        let (ack_tx, ack_rx) = oneshot::channel();
        tx.send(IngestBatch { spans, ack: ack_tx })
            .await
            .map_err(|_| AppError::Other("store writer actor has stopped".into()))?;
        ack_rx
            .await
            .map_err(|_| AppError::Other("store writer dropped ack channel".into()))?
    }

    /// Blocking convenience wrapper for synchronous CLI commands (`demo --headless`, `ingest`, tests).
    pub fn ingest_blocking(&self, spans: Vec<NormalizedSpan>) -> Result<()> {
        if spans.is_empty() {
            return Ok(());
        }
        let tx = self
            .writer_tx
            .as_ref()
            .ok_or_else(|| AppError::Usage("cannot ingest into a read-only store".into()))?;
        let (ack_tx, ack_rx) = oneshot::channel();
        tx.blocking_send(IngestBatch { spans, ack: ack_tx })
            .map_err(|_| AppError::Other("store writer actor has stopped".into()))?;
        ack_rx
            .blocking_recv()
            .map_err(|_| AppError::Other("store writer dropped ack channel".into()))?
    }

    /// Drops the writer channel on this handle and joins the writer thread if no other senders exist.
    pub fn shutdown(mut self) {
        self.writer_tx.take();
        if let Ok(mut guard) = self.writer_handle.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }

    pub fn with_reader<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let guard = self
            .reader
            .lock()
            .map_err(|_| AppError::Other("reader mutex poisoned".into()))?;
        f(&guard)
    }

    pub fn list_traces(&self, query: &TraceQuery) -> Result<Vec<TraceSummary>> {
        self.with_reader(|c| read::list_traces(c, query))
    }

    pub fn resolve_trace_id(&self, prefix: &str, raw_mode: bool) -> Result<String> {
        self.with_reader(|c| read::resolve_trace_id(c, prefix, raw_mode))
    }

    pub fn get_trace_summary(
        &self,
        trace_id: &str,
        raw_mode: bool,
    ) -> Result<Option<TraceSummary>> {
        self.with_reader(|c| read::get_trace_summary(c, trace_id, raw_mode))
    }

    pub fn get_last_trace_summary(&self, raw_mode: bool) -> Result<Option<TraceSummary>> {
        self.with_reader(|c| read::get_last_trace_summary(c, raw_mode))
    }

    pub fn get_trace_spans(&self, trace_id: &str, raw_mode: bool) -> Result<Vec<NormalizedSpan>> {
        self.with_reader(|c| read::get_trace_spans(c, trace_id, raw_mode))
    }

    pub fn get_span_detail(&self, trace_id: &str, span_id: &str) -> Result<Option<NormalizedSpan>> {
        self.with_reader(|c| read::get_span_detail(c, trace_id, span_id))
    }

    pub fn get_summary_stats(&self, raw_mode: bool) -> Result<SummaryStats> {
        self.with_reader(|c| read::get_summary_stats(c, raw_mode))
    }

    pub fn data_version(&self) -> Result<i64> {
        self.with_reader(read::data_version)
    }

    pub fn is_file_backed(&self) -> bool {
        self.is_file_backed
    }
}

enum WriterConn {
    Owned(Connection),
    Shared(Arc<Mutex<Connection>>),
}

fn run_writer_actor(
    mut writer_conn: WriterConn,
    mut rx: mpsc::Receiver<IngestBatch>,
    gen_tx: watch::Sender<u64>,
    stitch_cfg: StitchConfig,
    max_traces: usize,
    file_backed: bool,
) {
    let mut prune_cycles = 0u64;
    let mut generation = 0u64;

    while let Some(first) = rx.blocking_recv() {
        let mut combined_spans = first.spans;
        let mut acks = vec![first.ack];

        // Drain up to MAX_GROUP_COMMIT_BATCHES - 1 queued batches into one group-commit tx.
        for _ in 1..MAX_GROUP_COMMIT_BATCHES {
            match rx.try_recv() {
                Ok(next) => {
                    combined_spans.extend(next.spans);
                    acks.push(next.ack);
                }
                Err(_) => break,
            }
        }

        let res = match &mut writer_conn {
            WriterConn::Owned(conn) => write::ingest_spans_tx(
                conn,
                &combined_spans,
                &stitch_cfg,
                max_traces,
                &mut prune_cycles,
                file_backed,
            ),
            WriterConn::Shared(mutex) => match mutex.lock() {
                Ok(mut guard) => write::ingest_spans_tx(
                    &mut guard,
                    &combined_spans,
                    &stitch_cfg,
                    max_traces,
                    &mut prune_cycles,
                    file_backed,
                ),
                Err(_) => Err(AppError::Other("shared sqlite mutex poisoned".into())),
            },
        };

        match res {
            Ok(()) => {
                generation = generation.saturating_add(1);
                let _ = gen_tx.send(generation);
                for ack in acks {
                    let _ = ack.send(Ok(()));
                }
            }
            Err(err) => {
                let msg = err.to_string();
                for ack in acks {
                    let _ = ack.send(Err(AppError::Other(msg.clone())));
                }
            }
        }
    }
}

/// Default database path: `<platform_data_dir>/genai-top/traces.db`.
pub fn default_db_path() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("genai-top")
        .join("traces.db")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CostBreakdown, PriceStatus, SpanAttribute, SpanKind};
    use crate::pricing::PricingEngine;

    fn sample_span(trace_hex: &str, span_hex: &str, start_ns: i64, cost: f64) -> NormalizedSpan {
        NormalizedSpan {
            trace_id: trace_hex.to_string(),
            span_id: span_hex.to_string(),
            parent_span_id: String::new(),
            name: format!("chat-{trace_hex}"),
            start_time_ns: start_ns,
            end_time_ns: start_ns + 500_000_000,
            duration_ms: 500.0,
            service_name: "agent-svc".to_string(),
            span_kind: SpanKind::LlmChat,
            effective_model: Some("gpt-4o".to_string()),
            request_model: Some("gpt-4o".to_string()),
            provider: Some("openai".to_string()),
            input_tokens: 1_000,
            uncached_input_tokens: 600,
            cache_read_tokens: 400,
            output_tokens: 200,
            cost: CostBreakdown {
                total_cost_usd: cost,
                price_status: PriceStatus::Priced,
                ..Default::default()
            },
            attributes: vec![
                SpanAttribute {
                    scope: "resource".into(),
                    key: "service.name".into(),
                    value_type: "string".into(),
                    value_text: "agent-svc".into(),
                },
                SpanAttribute {
                    scope: "span".into(),
                    key: "gen_ai.request.model".into(),
                    value_type: "string".into(),
                    value_text: "gpt-4o".into(),
                },
                SpanAttribute {
                    scope: "span".into(),
                    key: "gen_ai.provider.name".into(),
                    value_type: "string".into(),
                    value_text: "openai".into(),
                },
                SpanAttribute {
                    scope: "span".into(),
                    key: "gen_ai.usage.input_tokens".into(),
                    value_type: "int".into(),
                    value_text: "1000".into(),
                },
                SpanAttribute {
                    scope: "span".into(),
                    key: "gen_ai.usage.cache_read.input_tokens".into(),
                    value_type: "int".into(),
                    value_text: "400".into(),
                },
                SpanAttribute {
                    scope: "span".into(),
                    key: "gen_ai.usage.output_tokens".into(),
                    value_type: "int".into(),
                    value_text: "200".into(),
                },
            ],
            ingested_at_ns: start_ns,
            ..Default::default()
        }
    }

    #[test]
    fn schema_idempotent_and_upsert_deduplicates() {
        let store = Store::open(StoreConfig::ephemeral()).unwrap();
        let s1 = sample_span(
            "00000000000000000000000000000001",
            "0000000000000001",
            1_770_000_000_000_000_000,
            0.05,
        );
        store.ingest_blocking(vec![s1.clone()]).unwrap();
        store.ingest_blocking(vec![s1]).unwrap();

        let traces = store.list_traces(&TraceQuery::default()).unwrap();
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].span_count, 1);
        assert!((traces[0].total_cost_usd - 0.05).abs() < 1e-9);
    }

    #[test]
    fn ring_buffer_hysteresis_prunes_oldest() {
        let mut cfg = StoreConfig::ephemeral();
        cfg.max_traces = 5;
        let store = Store::open(cfg).unwrap();

        // Threshold = 5 + max(10, 0) = 15. Insert 16 traces -> should prune down to 5!
        let mut batch = Vec::new();
        for i in 1..=16u64 {
            let tid = format!("{i:032x}");
            let sid = format!("{i:016x}");
            batch.push(sample_span(
                &tid,
                &sid,
                1_770_000_000_000_000_000 + (i as i64) * 1_000_000_000,
                0.01,
            ));
        }
        store.ingest_blocking(batch).unwrap();

        let traces = store.list_traces(&TraceQuery::default()).unwrap();
        assert_eq!(traces.len(), 5);
        // Most recent trace (16) should remain; oldest (1) should be pruned.
        assert_eq!(traces[0].trace_id, format!("{:032x}", 16));
        assert!(traces.iter().all(|t| t.trace_id != format!("{:032x}", 1)));
    }

    #[test]
    fn otlp_jsonl_round_trip_preserves_rollups() {
        let store1 = Store::open(StoreConfig::ephemeral()).unwrap();
        let pricing = PricingEngine::new();
        let mut s = sample_span(
            "000000000000000000000000000000aa",
            "00000000000000bb",
            1_770_000_000_000_000_000,
            0.0,
        );
        s.cost = pricing.price_span(&s);
        let original_cost = s.cost.total_cost_usd;
        store1.ingest_blocking(vec![s]).unwrap();

        let mut buf = Vec::new();
        store1
            .with_reader(|c| {
                jsonl::export_traces(
                    c,
                    &mut buf,
                    jsonl::ExportFormat::OtlpJsonl,
                    None,
                    None,
                    false,
                )
            })
            .unwrap();

        let (reimported, rejected) =
            jsonl::parse_ingest_reader(buf.as_slice(), jsonl::IngestFormat::Auto, &pricing)
                .unwrap();
        assert_eq!(rejected, 0);
        assert_eq!(reimported.len(), 1);

        let store2 = Store::open(StoreConfig::ephemeral()).unwrap();
        store2.ingest_blocking(reimported).unwrap();

        let t1 = store1.list_traces(&TraceQuery::default()).unwrap();
        let t2 = store2.list_traces(&TraceQuery::default()).unwrap();
        assert_eq!(t1[0].trace_id, t2[0].trace_id);
        assert_eq!(t1[0].total_tokens, t2[0].total_tokens);
        assert!((t2[0].total_cost_usd - original_cost).abs() < 1e-10);
    }
}
