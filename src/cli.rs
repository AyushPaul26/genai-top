use std::fs::File;
use std::io::{self, BufReader, BufWriter};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand, ValueEnum};
use tokio_util::sync::CancellationToken;

use crate::budget::{
    AssertScope, BudgetRules, OutputFormat, evaluate_store, format_report, parse_cache_hit_ratio,
};
use crate::demo::{generate_demo_spans, send_demo_otlp};
use crate::error::{AppError, Result};
use crate::ingest::{CollectorConfig, CollectorHandle};
use crate::pricing::PricingEngine;
use crate::stitch::StitchConfig;
use crate::store::jsonl::{ExportFormat, IngestFormat, export_traces, parse_ingest_reader};
use crate::store::{Store, StoreConfig, default_db_path};
use crate::tui::run_tui;

#[derive(Debug, Parser)]
#[command(
    name = "genai-top",
    version,
    about = "Zero-Docker local OTLP collector, SQLite WAL store, ratatui TUI, and CI budget gate for OpenTelemetry GenAI traces"
)]
pub struct Cli {
    /// SQLite database path (default: <data_local_dir>/genai-top/traces.db)
    #[arg(long, env = "GENAI_TOP_DB", global = true)]
    pub db: Option<PathBuf>,

    /// Use in-memory SQLite (discarded on exit)
    #[arg(long, global = true)]
    pub ephemeral: bool,

    /// Ring-buffer retention cap in root traces (0 = unlimited)
    #[arg(long, default_value_t = 1000, global = true)]
    pub max_traces: usize,

    /// Disable automatic orphan-subagent span stitching
    #[arg(long, global = true)]
    pub no_stitch: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Clone, Args)]
pub struct CollectorArgs {
    /// OTLP/HTTP bind address
    #[arg(long, default_value = "127.0.0.1:4318")]
    pub http_addr: SocketAddr,

    /// OTLP/gRPC bind address
    #[arg(long, default_value = "127.0.0.1:4317")]
    pub grpc_addr: SocketAddr,

    /// Disable OTLP/HTTP receiver
    #[arg(long)]
    pub no_http: bool,

    /// Disable OTLP/gRPC receiver
    #[arg(long)]
    pub no_grpc: bool,
}

impl Default for CollectorArgs {
    fn default() -> Self {
        Self {
            http_addr: "127.0.0.1:4318".parse().expect("valid default http addr"),
            grpc_addr: "127.0.0.1:4317".parse().expect("valid default grpc addr"),
            no_http: false,
            no_grpc: false,
        }
    }
}

impl CollectorArgs {
    pub fn to_collector_config(&self) -> CollectorConfig {
        CollectorConfig {
            http_addr: (!self.no_http).then_some(self.http_addr),
            grpc_addr: (!self.no_grpc).then_some(self.grpc_addr),
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start collector + interactive ratatui TUI (default)
    Tui(TuiArgs),

    /// Run headless OTLP collector (no TUI; SIGINT/SIGTERM shutdown)
    Serve(ServeArgs),

    /// Headless CI budget gate against stored traces
    Assert(AssertArgs),

    /// Generate realistic synthetic agent+tool+MCP+orphan traces
    Demo(DemoArgs),

    /// Import OTLP JSON/NDJSON/protobuf file (or '-' for stdin) into --db
    Ingest(IngestArgs),

    /// Export stored traces to stdout or --output
    Export(ExportArgs),
}

#[derive(Debug, Clone, Args)]
pub struct TuiArgs {
    #[command(flatten)]
    pub collector: CollectorArgs,

    /// Inspect --db without starting OTLP receivers
    #[arg(long)]
    pub read_only: bool,

    /// Pre-populate synthetic demo traces before opening TUI
    #[arg(long)]
    pub seed_demo: bool,

    /// Live refresh debounce interval in milliseconds
    #[arg(long, default_value_t = 200)]
    pub refresh_ms: u64,
}

impl Default for TuiArgs {
    fn default() -> Self {
        Self {
            collector: CollectorArgs::default(),
            read_only: false,
            seed_demo: false,
            refresh_ms: 200,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct ServeArgs {
    #[command(flatten)]
    pub collector: CollectorArgs,

    /// Seed synthetic demo traces on startup
    #[arg(long)]
    pub seed_demo: bool,
}

#[derive(Debug, Clone, Args)]
pub struct AssertArgs {
    /// Evaluate one specific trace (exact or unique prefix match)
    #[arg(long, conflicts_with_all = ["last", "all"])]
    pub trace: Option<String>,

    /// Evaluate most recent root trace (default if no selector)
    #[arg(long, conflicts_with_all = ["trace", "all"])]
    pub last: bool,

    /// Evaluate aggregate across all root traces in DB
    #[arg(long, conflicts_with_all = ["trace", "last"])]
    pub all: bool,

    /// Fail if total USD cost > threshold
    #[arg(long)]
    pub max_usd: Option<f64>,

    /// Fail if cache-hit ratio (0.0..1.0 or 0..100%) < threshold
    #[arg(long)]
    pub min_cache_hit: Option<String>,

    /// Fail if total tokens > threshold
    #[arg(long)]
    pub max_tokens: Option<u64>,

    /// Fail if total tool+MCP calls > threshold
    #[arg(long)]
    pub max_tool_calls: Option<u64>,

    /// Fail if trace duration (ms) > threshold (MAX trace duration on --all)
    #[arg(long)]
    pub max_duration_ms: Option<f64>,

    /// Fail if error span count > threshold
    #[arg(long)]
    pub max_errors: Option<u64>,

    /// Fail if any LLM span had an unpriced model
    #[arg(long)]
    pub fail_on_unpriced: bool,

    /// Output format
    #[arg(long, value_enum, default_value_t = AssertFormatArg::Human)]
    pub format: AssertFormatArg,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum AssertFormatArg {
    Human,
    Json,
    Markdown,
}

impl From<AssertFormatArg> for OutputFormat {
    fn from(v: AssertFormatArg) -> Self {
        match v {
            AssertFormatArg::Human => OutputFormat::Human,
            AssertFormatArg::Json => OutputFormat::Json,
            AssertFormatArg::Markdown => OutputFormat::Markdown,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct DemoArgs {
    /// Seed into --db and exit without opening TUI
    #[arg(long)]
    pub headless: bool,

    /// POST generated traces as real OTLP/HTTP protobuf to <URL>/v1/traces
    #[arg(long)]
    pub send_otlp: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct IngestArgs {
    /// Path to OTLP JSON/NDJSON/protobuf file, or '-' for stdin
    pub input: String,

    /// Input format
    #[arg(long, value_enum, default_value_t = IngestFormatArg::Auto)]
    pub format: IngestFormatArg,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum IngestFormatArg {
    Auto,
    OtlpJson,
    OtlpProto,
}

impl From<IngestFormatArg> for IngestFormat {
    fn from(v: IngestFormatArg) -> Self {
        match v {
            IngestFormatArg::Auto => IngestFormat::Auto,
            IngestFormatArg::OtlpJson => IngestFormat::OtlpJson,
            IngestFormatArg::OtlpProto => IngestFormat::OtlpProto,
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct ExportArgs {
    /// Destination file (default: stdout)
    #[arg(long)]
    pub output: Option<PathBuf>,

    /// Export a single trace (+ its stitched orphans unless --no-stitch)
    #[arg(long)]
    pub trace: Option<String>,

    /// Export last N root traces
    #[arg(long)]
    pub last: Option<usize>,

    /// Output format
    #[arg(long, value_enum, default_value_t = ExportFormatArg::OtlpJsonl)]
    pub format: ExportFormatArg,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ExportFormatArg {
    OtlpJsonl,
    NormalizedJsonl,
}

impl From<ExportFormatArg> for ExportFormat {
    fn from(v: ExportFormatArg) -> Self {
        match v {
            ExportFormatArg::OtlpJsonl => ExportFormat::OtlpJsonl,
            ExportFormatArg::NormalizedJsonl => ExportFormat::NormalizedJsonl,
        }
    }
}

impl Cli {
    pub fn is_interactive_tui(&self) -> bool {
        match &self.command {
            None | Some(Command::Tui(_)) => true,
            Some(Command::Demo(args)) => !args.headless && args.send_otlp.is_none(),
            _ => false,
        }
    }
}

pub async fn run(cli: Cli) -> Result<()> {
    let pricing = Arc::new(PricingEngine::new());
    let stitch = StitchConfig {
        enabled: !cli.no_stitch,
        ..Default::default()
    };

    match cli.command {
        None => {
            run_tui_command(
                TuiArgs::default(),
                cli.db,
                cli.ephemeral,
                cli.max_traces,
                stitch,
                pricing,
            )
            .await
        }
        Some(Command::Tui(args)) => {
            run_tui_command(args, cli.db, cli.ephemeral, cli.max_traces, stitch, pricing).await
        }
        Some(Command::Serve(args)) => {
            run_serve_command(args, cli.db, cli.ephemeral, cli.max_traces, stitch, pricing).await
        }
        Some(Command::Assert(args)) => run_assert_command(args, cli.db, cli.no_stitch),
        Some(Command::Demo(args)) => {
            run_demo_command(args, cli.db, cli.ephemeral, cli.max_traces, stitch, pricing).await
        }
        Some(Command::Ingest(args)) => run_ingest_command(
            args,
            cli.db,
            cli.ephemeral,
            cli.max_traces,
            stitch,
            &pricing,
        ),
        Some(Command::Export(args)) => run_export_command(args, cli.db, cli.no_stitch),
    }
}

async fn run_tui_command(
    args: TuiArgs,
    db: Option<PathBuf>,
    ephemeral: bool,
    max_traces: usize,
    stitch: StitchConfig,
    pricing: Arc<PricingEngine>,
) -> Result<()> {
    if args.read_only && ephemeral {
        return Err(AppError::Usage(
            "--read-only cannot be combined with --ephemeral".into(),
        ));
    }

    let store_cfg = if args.read_only {
        StoreConfig::read_only(db.unwrap_or_else(default_db_path))
    } else if ephemeral {
        StoreConfig {
            path: None,
            read_only: false,
            max_traces,
            stitch,
        }
    } else {
        StoreConfig {
            path: Some(db.unwrap_or_else(default_db_path)),
            read_only: false,
            max_traces,
            stitch,
        }
    };

    let store = Store::open(store_cfg)?;

    if args.seed_demo && !args.read_only {
        let spans = generate_demo_spans(&pricing);
        store.ingest_batch(spans).await?;
    }

    let cancel = CancellationToken::new();
    spawn_signal_listener(cancel.clone());

    let collector = if args.read_only {
        None
    } else {
        let cfg = args.collector.to_collector_config();
        Some(CollectorHandle::start(cfg, store.clone(), Arc::clone(&pricing)).await?)
    };

    let (http_addr, grpc_addr) = match collector.as_ref() {
        Some(c) => (c.http_addr, c.grpc_addr),
        None => (None, None),
    };

    let tui_res = run_tui(
        store.clone(),
        args.read_only,
        http_addr,
        grpc_addr,
        args.refresh_ms,
        cancel.clone(),
    )
    .await;

    // Graceful shutdown order (Amendment 1): stop listeners -> drop senders & drain writer.
    if let Some(c) = collector {
        c.shutdown().await;
    }
    store.shutdown();

    tui_res
}

async fn run_serve_command(
    args: ServeArgs,
    db: Option<PathBuf>,
    ephemeral: bool,
    max_traces: usize,
    stitch: StitchConfig,
    pricing: Arc<PricingEngine>,
) -> Result<()> {
    let store_cfg = if ephemeral {
        StoreConfig {
            path: None,
            read_only: false,
            max_traces,
            stitch,
        }
    } else {
        StoreConfig {
            path: Some(db.unwrap_or_else(default_db_path)),
            read_only: false,
            max_traces,
            stitch,
        }
    };

    let store = Store::open(store_cfg)?;
    if args.seed_demo {
        let spans = generate_demo_spans(&pricing);
        let count = spans.len();
        store.ingest_batch(spans).await?;
        tracing::info!(spans = count, "seeded demo traces");
    }

    let collector = CollectorHandle::start(
        args.collector.to_collector_config(),
        store.clone(),
        Arc::clone(&pricing),
    )
    .await?;

    if let Some(h) = collector.http_addr {
        tracing::info!(addr = %h, "OTLP/HTTP listening on /v1/traces");
    }
    if let Some(g) = collector.grpc_addr {
        tracing::info!(addr = %g, "OTLP/gRPC listening on TraceService/Export");
    }

    let cancel = CancellationToken::new();
    spawn_signal_listener(cancel.clone());
    cancel.cancelled().await;

    tracing::info!("shutting down collector and draining SQLite writer");
    collector.shutdown().await;
    store.shutdown();
    Ok(())
}

fn run_assert_command(args: AssertArgs, db: Option<PathBuf>, no_stitch: bool) -> Result<()> {
    let min_cache_hit = match args.min_cache_hit.as_deref() {
        Some(raw) => Some(parse_cache_hit_ratio(raw)?),
        None => None,
    };

    let rules = BudgetRules {
        max_usd: args.max_usd,
        min_cache_hit,
        max_tokens: args.max_tokens,
        max_tool_calls: args.max_tool_calls,
        max_duration_ms: args.max_duration_ms,
        max_errors: args.max_errors,
        fail_on_unpriced: args.fail_on_unpriced,
    };
    rules.validate()?;

    let scope = if let Some(tid) = args.trace {
        AssertScope::Trace(tid)
    } else if args.all {
        AssertScope::All
    } else {
        AssertScope::Last
    };

    let db_path = db.unwrap_or_else(default_db_path);
    let store = Store::open(StoreConfig::read_only(db_path))?;

    let report = evaluate_store(&store, &scope, &rules, no_stitch)?;
    let rendered = format_report(&report, args.format.into())?;
    print!("{rendered}");
    if !rendered.ends_with('\n') {
        println!();
    }

    if report.passed {
        Ok(())
    } else {
        Err(AppError::BudgetViolation)
    }
}

async fn run_demo_command(
    args: DemoArgs,
    db: Option<PathBuf>,
    ephemeral: bool,
    max_traces: usize,
    stitch: StitchConfig,
    pricing: Arc<PricingEngine>,
) -> Result<()> {
    if let Some(url) = args.send_otlp {
        let count = send_demo_otlp(&url).await?;
        println!("Sent {count} demo spans to {url}");
        return Ok(());
    }

    if args.headless {
        let store_cfg = if ephemeral {
            StoreConfig {
                path: None,
                read_only: false,
                max_traces,
                stitch,
            }
        } else {
            StoreConfig {
                path: Some(db.unwrap_or_else(default_db_path)),
                read_only: false,
                max_traces,
                stitch,
            }
        };
        let store = Store::open(store_cfg)?;
        let spans = generate_demo_spans(&pricing);
        let count = spans.len();
        store.ingest_batch(spans).await?;
        let traces = store.list_traces(&Default::default())?;
        let target = store
            .db_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ":memory:".to_string());
        store.shutdown();
        println!(
            "Seeded {count} demo spans ({} traces) into {target}",
            traces.len()
        );
        return Ok(());
    }

    // Amendment 6: interactive `genai-top demo` without `--db` defaults to `--ephemeral`.
    let effective_ephemeral = ephemeral || db.is_none();
    let tui_args = TuiArgs {
        seed_demo: true,
        ..Default::default()
    };
    run_tui_command(
        tui_args,
        db,
        effective_ephemeral,
        max_traces,
        stitch,
        pricing,
    )
    .await
}

fn run_ingest_command(
    args: IngestArgs,
    db: Option<PathBuf>,
    ephemeral: bool,
    max_traces: usize,
    stitch: StitchConfig,
    pricing: &PricingEngine,
) -> Result<()> {
    let (spans, rejected) = if args.input == "-" {
        let stdin = io::stdin();
        parse_ingest_reader(stdin.lock(), args.format.into(), pricing)?
    } else {
        let file = File::open(&args.input)
            .map_err(|e| AppError::NotFound(format!("cannot open input '{}': {e}", args.input)))?;
        parse_ingest_reader(BufReader::new(file), args.format.into(), pricing)?
    };

    let store_cfg = if ephemeral {
        StoreConfig {
            path: None,
            read_only: false,
            max_traces,
            stitch,
        }
    } else {
        StoreConfig {
            path: Some(db.unwrap_or_else(default_db_path)),
            read_only: false,
            max_traces,
            stitch,
        }
    };

    let store = Store::open(store_cfg)?;
    let count = spans.len();
    store.ingest_blocking(spans)?;
    store.shutdown();

    if rejected > 0 {
        println!("Ingested {count} spans ({rejected} rejected)");
    } else {
        println!("Ingested {count} spans");
    }
    Ok(())
}

fn run_export_command(args: ExportArgs, db: Option<PathBuf>, no_stitch: bool) -> Result<()> {
    let db_path = db.unwrap_or_else(default_db_path);
    let store = Store::open(StoreConfig::read_only(db_path))?;

    let fmt: ExportFormat = args.format.into();
    match args.output {
        Some(path) => {
            let file = File::create(&path)?;
            let writer = BufWriter::new(file);
            let n = store.with_reader(|c| {
                export_traces(c, writer, fmt, args.trace.as_deref(), args.last, no_stitch)
            })?;
            eprintln!("Exported {n} records to {}", path.display());
        }
        None => {
            let stdout = io::stdout();
            let writer = BufWriter::new(stdout.lock());
            store.with_reader(|c| {
                export_traces(c, writer, fmt, args.trace.as_deref(), args.last, no_stitch)
            })?;
        }
    }
    Ok(())
}

fn spawn_signal_listener(cancel: CancellationToken) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        let _ = s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        cancel.cancel();
    });
}
