use rusqlite::Connection;

use crate::error::{AppError, Result};

pub const SCHEMA_VERSION: i64 = 1;

pub fn configure_connection(conn: &Connection, writable: bool, file_backed: bool) -> Result<()> {
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -16000;",
    )?;
    if writable && file_backed {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;",
        )?;
    } else if !writable {
        conn.execute_batch("PRAGMA query_only = ON;")?;
    }
    Ok(())
}

pub fn check_schema_version(conn: &Connection) -> Result<i64> {
    let version: i64 = conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(AppError::SchemaVersion {
            found: version,
            expected: SCHEMA_VERSION,
        });
    }
    Ok(version)
}

pub fn init_schema(conn: &Connection) -> Result<()> {
    let version = check_schema_version(conn)?;
    conn.execute_batch(DDL)?;
    if version == 0 {
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
    }
    Ok(())
}

const DDL: &str = r#"
CREATE TABLE IF NOT EXISTS traces (
    trace_id               TEXT PRIMARY KEY,
    root_span_id           TEXT,
    service_name           TEXT NOT NULL DEFAULT '',
    root_name              TEXT NOT NULL DEFAULT '',
    root_kind              TEXT NOT NULL DEFAULT 'other',
    conversation_id        TEXT,
    session_id             TEXT,
    models_json            TEXT NOT NULL DEFAULT '[]',
    start_time_ns          INTEGER NOT NULL DEFAULT 0,
    end_time_ns            INTEGER NOT NULL DEFAULT 0,
    duration_ms            REAL NOT NULL DEFAULT 0.0,
    span_count             INTEGER NOT NULL DEFAULT 0,
    llm_turns              INTEGER NOT NULL DEFAULT 0,
    tool_calls             INTEGER NOT NULL DEFAULT 0,
    mcp_calls              INTEGER NOT NULL DEFAULT 0,
    error_count            INTEGER NOT NULL DEFAULT 0,
    input_tokens           INTEGER NOT NULL DEFAULT 0,
    uncached_input_tokens  INTEGER NOT NULL DEFAULT 0,
    output_tokens          INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens      INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens     INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens       INTEGER NOT NULL DEFAULT 0,
    total_tokens           INTEGER NOT NULL DEFAULT 0,
    cache_hit_ratio        REAL,
    total_cost_usd         REAL NOT NULL DEFAULT 0.0,
    cache_savings_usd      REAL NOT NULL DEFAULT 0.0,
    has_unpriced_models    INTEGER NOT NULL DEFAULT 0,
    stitched_child_count   INTEGER NOT NULL DEFAULT 0,
    stitched_into_trace_id TEXT,
    status                 TEXT NOT NULL DEFAULT 'ok',
    first_seen_at_ns       INTEGER NOT NULL,
    updated_at_ns          INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS spans (
    trace_id                  TEXT NOT NULL,
    span_id                   TEXT NOT NULL,
    parent_span_id            TEXT NOT NULL DEFAULT '',
    name                      TEXT NOT NULL DEFAULT '',
    otel_kind                 INTEGER NOT NULL DEFAULT 0,
    status_code               INTEGER NOT NULL DEFAULT 0,
    status_message            TEXT NOT NULL DEFAULT '',
    start_time_ns             INTEGER NOT NULL DEFAULT 0,
    end_time_ns               INTEGER NOT NULL DEFAULT 0,
    duration_ms               REAL NOT NULL DEFAULT 0.0,
    service_name              TEXT NOT NULL DEFAULT '',
    scope_name                TEXT NOT NULL DEFAULT '',
    scope_version             TEXT NOT NULL DEFAULT '',

    span_kind                 TEXT NOT NULL DEFAULT 'other',
    operation_name            TEXT,
    provider                  TEXT,
    request_model             TEXT,
    response_model            TEXT,
    effective_model           TEXT,
    agent_name                TEXT,
    tool_name                 TEXT,
    tool_call_id              TEXT,
    mcp_method                TEXT,
    conversation_id           TEXT,
    session_id                TEXT,
    parent_session_id         TEXT,
    process_pid               TEXT,
    process_parent_pid        TEXT,
    finish_reasons_json       TEXT NOT NULL DEFAULT '[]',
    service_tier              TEXT,
    processing_mode           TEXT,

    input_tokens              INTEGER NOT NULL DEFAULT 0,
    uncached_input_tokens     INTEGER NOT NULL DEFAULT 0,
    output_tokens             INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens         INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens        INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens          INTEGER NOT NULL DEFAULT 0,

    base_input_cost_usd       REAL NOT NULL DEFAULT 0.0,
    cache_read_cost_usd       REAL NOT NULL DEFAULT 0.0,
    cache_write_cost_usd      REAL NOT NULL DEFAULT 0.0,
    output_cost_usd           REAL NOT NULL DEFAULT 0.0,
    total_cost_usd            REAL NOT NULL DEFAULT 0.0,
    cache_savings_usd         REAL NOT NULL DEFAULT 0.0,
    price_status              TEXT NOT NULL DEFAULT 'not_applicable',
    matched_price_provider    TEXT,
    matched_price_model       TEXT,

    input_messages_json       TEXT,
    output_messages_json      TEXT,
    tool_arguments_json       TEXT,
    tool_result_json          TEXT,

    stitched_parent_trace_id  TEXT,
    stitched_parent_span_id   TEXT,
    stitch_reason             TEXT,
    stitch_confidence         REAL,

    ingested_at_ns            INTEGER NOT NULL,

    PRIMARY KEY (trace_id, span_id),
    FOREIGN KEY (trace_id) REFERENCES traces(trace_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS span_events (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    trace_id        TEXT NOT NULL,
    span_id         TEXT NOT NULL,
    seq             INTEGER NOT NULL,
    time_ns         INTEGER NOT NULL DEFAULT 0,
    name            TEXT NOT NULL DEFAULT '',
    attributes_json TEXT NOT NULL DEFAULT '{}',
    FOREIGN KEY (trace_id, span_id) REFERENCES spans(trace_id, span_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS attributes (
    trace_id    TEXT NOT NULL,
    span_id     TEXT NOT NULL,
    scope       TEXT NOT NULL,
    key         TEXT NOT NULL,
    value_type  TEXT NOT NULL,
    value_text  TEXT NOT NULL,
    PRIMARY KEY (trace_id, span_id, scope, key),
    FOREIGN KEY (trace_id, span_id) REFERENCES spans(trace_id, span_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_traces_recent
    ON traces(stitched_into_trace_id, start_time_ns DESC);
CREATE INDEX IF NOT EXISTS idx_traces_cost
    ON traces(stitched_into_trace_id, total_cost_usd DESC);
CREATE INDEX IF NOT EXISTS idx_traces_stitched_into
    ON traces(stitched_into_trace_id) WHERE stitched_into_trace_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_spans_trace_time
    ON spans(trace_id, start_time_ns ASC);
CREATE INDEX IF NOT EXISTS idx_spans_stitched_parent
    ON spans(stitched_parent_trace_id, stitched_parent_span_id)
    WHERE stitched_parent_trace_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_spans_session_time
    ON spans(session_id, start_time_ns) WHERE session_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_spans_conv_time
    ON spans(conversation_id, start_time_ns) WHERE conversation_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_spans_service_kind_time
    ON spans(service_name, span_kind, start_time_ns, end_time_ns);
CREATE INDEX IF NOT EXISTS idx_spans_orphan_roots
    ON spans(parent_span_id, stitched_parent_span_id, start_time_ns)
    WHERE parent_span_id = '' AND stitched_parent_span_id IS NULL;

CREATE INDEX IF NOT EXISTS idx_spans_model ON spans(effective_model) WHERE effective_model IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_spans_tool  ON spans(tool_name) WHERE tool_name IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_span_events_span ON span_events(trace_id, span_id, seq);
"#;
