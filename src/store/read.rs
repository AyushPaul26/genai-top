use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};

use crate::error::{AppError, Result};
use crate::model::{
    CostBreakdown, ModelStats, NormalizedSpan, PriceStatus, SpanAttribute, SpanEvent, SpanKind,
    SummaryStats, ToolStats, TraceQuery, TraceSort, TraceSummary, compute_cache_hit_ratio,
    compute_duration_ms, percentile_sorted,
};

pub fn data_version(conn: &Connection) -> Result<i64> {
    let v: i64 = conn.query_row("PRAGMA data_version;", [], |row| row.get(0))?;
    Ok(v)
}

/// Lists traces in either canonical stitched mode (default) or raw un-stitched mode.
/// Because `traces` stores direct-only rollups and `stitched_into_trace_id` is flattened to the
/// canonical root, grouping by `COALESCE(stitched_into_trace_id, trace_id)` never double-counts.
pub fn list_traces(conn: &Connection, query: &TraceQuery) -> Result<Vec<TraceSummary>> {
    let mut traces = if query.raw_mode {
        load_raw_traces(conn)?
    } else {
        load_canonical_traces(conn)?
    };

    let filter_lower = query.filter.trim().to_ascii_lowercase();
    if !filter_lower.is_empty() {
        traces.retain(|t| matches_filter(t, &filter_lower));
    }

    sort_traces(&mut traces, query.sort);

    if let Some(limit) = query.limit {
        traces.truncate(limit);
    }

    Ok(traces)
}

pub fn resolve_trace_id(conn: &Connection, prefix: &str, raw_mode: bool) -> Result<String> {
    let needle = prefix.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return Err(AppError::Usage("trace ID prefix cannot be empty".into()));
    }

    // Exact match check first.
    let exact: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT trace_id, stitched_into_trace_id FROM traces WHERE trace_id = ?1",
            params![needle],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    if let Some((tid, stitched_into)) = exact {
        return if raw_mode {
            Ok(tid)
        } else {
            Ok(stitched_into.unwrap_or(tid))
        };
    }

    let like_pattern = format!("{needle}%");
    let mut stmt = if raw_mode {
        conn.prepare_cached(
            "SELECT trace_id FROM traces WHERE trace_id LIKE ?1 ORDER BY start_time_ns DESC",
        )?
    } else {
        conn.prepare_cached(
            "SELECT DISTINCT COALESCE(stitched_into_trace_id, trace_id) AS canonical_id
             FROM traces
             WHERE trace_id LIKE ?1
             ORDER BY canonical_id ASC",
        )?
    };

    let matches: Vec<String> = stmt
        .query_map(params![like_pattern], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    match matches.len() {
        0 => Err(AppError::NotFound(format!("trace not found: {prefix}"))),
        1 => Ok(matches.into_iter().next().unwrap()),
        n => Err(AppError::Ambiguous(format!(
            "ambiguous trace prefix '{prefix}': matches {n} traces ({})",
            matches
                .iter()
                .take(4)
                .map(|s| &s[..s.len().min(12)])
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

pub fn get_trace_summary(
    conn: &Connection,
    trace_id: &str,
    raw_mode: bool,
) -> Result<Option<TraceSummary>> {
    let traces = if raw_mode {
        load_raw_traces(conn)?
    } else {
        load_canonical_traces(conn)?
    };
    Ok(traces.into_iter().find(|t| t.trace_id == trace_id))
}

pub fn get_last_trace_summary(conn: &Connection, raw_mode: bool) -> Result<Option<TraceSummary>> {
    let mut traces = if raw_mode {
        load_raw_traces(conn)?
    } else {
        load_canonical_traces(conn)?
    };
    sort_traces(&mut traces, TraceSort::Recent);
    Ok(traces.into_iter().next())
}

/// Loads all spans belonging to a trace (including flattened stitched orphan traces in stitched mode).
pub fn get_trace_spans(
    conn: &Connection,
    trace_id: &str,
    raw_mode: bool,
) -> Result<Vec<NormalizedSpan>> {
    let sql = if raw_mode {
        "SELECT
            trace_id, span_id, parent_span_id, name, otel_kind,
            status_code, status_message, start_time_ns, end_time_ns, duration_ms,
            service_name, scope_name, scope_version,
            span_kind, operation_name, provider, request_model, response_model, effective_model,
            agent_name, tool_name, tool_call_id, mcp_method, conversation_id, session_id,
            parent_session_id, process_pid, process_parent_pid,
            finish_reasons_json, service_tier, processing_mode,
            input_tokens, uncached_input_tokens, output_tokens,
            cache_read_tokens, cache_write_tokens, reasoning_tokens,
            base_input_cost_usd, cache_read_cost_usd, cache_write_cost_usd,
            output_cost_usd, total_cost_usd, cache_savings_usd,
            price_status, matched_price_provider, matched_price_model,
            input_messages_json, output_messages_json, tool_arguments_json, tool_result_json,
            stitched_parent_trace_id, stitched_parent_span_id, stitch_reason, stitch_confidence,
            ingested_at_ns
         FROM spans
         WHERE trace_id = ?1
         ORDER BY start_time_ns ASC, span_id ASC"
    } else {
        "SELECT
            trace_id, span_id, parent_span_id, name, otel_kind,
            status_code, status_message, start_time_ns, end_time_ns, duration_ms,
            service_name, scope_name, scope_version,
            span_kind, operation_name, provider, request_model, response_model, effective_model,
            agent_name, tool_name, tool_call_id, mcp_method, conversation_id, session_id,
            parent_session_id, process_pid, process_parent_pid,
            finish_reasons_json, service_tier, processing_mode,
            input_tokens, uncached_input_tokens, output_tokens,
            cache_read_tokens, cache_write_tokens, reasoning_tokens,
            base_input_cost_usd, cache_read_cost_usd, cache_write_cost_usd,
            output_cost_usd, total_cost_usd, cache_savings_usd,
            price_status, matched_price_provider, matched_price_model,
            input_messages_json, output_messages_json, tool_arguments_json, tool_result_json,
            stitched_parent_trace_id, stitched_parent_span_id, stitch_reason, stitch_confidence,
            ingested_at_ns
         FROM spans
         WHERE trace_id = ?1
            OR trace_id IN (SELECT trace_id FROM traces WHERE stitched_into_trace_id = ?1)
         ORDER BY start_time_ns ASC, span_id ASC"
    };

    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt.query_map(params![trace_id], row_to_normalized_span)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Loads one span together with its `span_events` and raw `attributes`.
pub fn get_span_detail(
    conn: &Connection,
    trace_id: &str,
    span_id: &str,
) -> Result<Option<NormalizedSpan>> {
    let mut stmt = conn.prepare_cached(
        "SELECT
            trace_id, span_id, parent_span_id, name, otel_kind,
            status_code, status_message, start_time_ns, end_time_ns, duration_ms,
            service_name, scope_name, scope_version,
            span_kind, operation_name, provider, request_model, response_model, effective_model,
            agent_name, tool_name, tool_call_id, mcp_method, conversation_id, session_id,
            parent_session_id, process_pid, process_parent_pid,
            finish_reasons_json, service_tier, processing_mode,
            input_tokens, uncached_input_tokens, output_tokens,
            cache_read_tokens, cache_write_tokens, reasoning_tokens,
            base_input_cost_usd, cache_read_cost_usd, cache_write_cost_usd,
            output_cost_usd, total_cost_usd, cache_savings_usd,
            price_status, matched_price_provider, matched_price_model,
            input_messages_json, output_messages_json, tool_arguments_json, tool_result_json,
            stitched_parent_trace_id, stitched_parent_span_id, stitch_reason, stitch_confidence,
            ingested_at_ns
         FROM spans
         WHERE trace_id = ?1 AND span_id = ?2",
    )?;
    let mut rows = stmt.query(params![trace_id, span_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let mut span = row_to_normalized_span(row)?;

    let mut ev_stmt = conn.prepare_cached(
        "SELECT seq, time_ns, name, attributes_json
         FROM span_events
         WHERE trace_id = ?1 AND span_id = ?2
         ORDER BY seq ASC",
    )?;
    span.events = ev_stmt
        .query_map(params![trace_id, span_id], |r| {
            Ok(SpanEvent {
                seq: r.get(0)?,
                time_ns: r.get(1)?,
                name: r.get(2)?,
                attributes_json: r.get(3)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut attr_stmt = conn.prepare_cached(
        "SELECT scope, key, value_type, value_text
         FROM attributes
         WHERE trace_id = ?1 AND span_id = ?2
         ORDER BY scope ASC, key ASC",
    )?;
    span.attributes = attr_stmt
        .query_map(params![trace_id, span_id], |r| {
            Ok(SpanAttribute {
                scope: r.get(0)?,
                key: r.get(1)?,
                value_type: r.get(2)?,
                value_text: r.get(3)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    Ok(Some(span))
}

/// Computes global Summary statistics (KPI totals, By-Model table, By-Tool/MCP table)
/// with exact p50/p95 computed in Rust by sorting durations and zero double-counting.
pub fn get_summary_stats(conn: &Connection, raw_mode: bool) -> Result<SummaryStats> {
    let traces = if raw_mode {
        load_raw_traces(conn)?
    } else {
        load_canonical_traces(conn)?
    };

    let mut summary = SummaryStats {
        trace_count: traces.len() as u64,
        ..Default::default()
    };

    for t in &traces {
        summary.span_count += t.span_count;
        summary.llm_turns += t.llm_turns;
        summary.tool_calls += t.tool_calls;
        summary.mcp_calls += t.mcp_calls;
        summary.error_count += t.error_count;
        summary.input_tokens += t.input_tokens;
        summary.output_tokens += t.output_tokens;
        summary.cache_read_tokens += t.cache_read_tokens;
        summary.cache_write_tokens += t.cache_write_tokens;
        summary.reasoning_tokens += t.reasoning_tokens;
        summary.total_tokens += t.total_tokens;
        summary.total_cost_usd += t.total_cost_usd;
        summary.cache_savings_usd += t.cache_savings_usd;
        if t.duration_ms > summary.max_trace_duration_ms {
            summary.max_trace_duration_ms = t.duration_ms;
        }
        if t.has_unpriced_models {
            summary.has_unpriced_models = true;
        }
    }
    summary.cache_hit_ratio =
        compute_cache_hit_ratio(summary.cache_read_tokens, summary.input_tokens);

    // By-Model aggregation across all spans (each span counted exactly once).
    #[derive(Default)]
    struct ModelAccum {
        provider: String,
        calls: u64,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        total_cost_usd: f64,
        cache_savings_usd: f64,
        error_count: u64,
        durations: Vec<f64>,
    }

    let mut model_map: BTreeMap<String, ModelAccum> = BTreeMap::new();
    let mut m_stmt = conn.prepare_cached(
        "SELECT effective_model, COALESCE(matched_price_provider, provider, ''),
                input_tokens, output_tokens, cache_read_tokens,
                total_cost_usd, cache_savings_usd, duration_ms, status_code
         FROM spans
         WHERE effective_model IS NOT NULL AND effective_model != ''",
    )?;
    let m_rows = m_stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, f64>(5)?,
            row.get::<_, f64>(6)?,
            row.get::<_, f64>(7)?,
            row.get::<_, i32>(8)?,
        ))
    })?;
    for r in m_rows {
        let (model, provider, in_t, out_t, cr_t, cost, sav, dur, st) = r?;
        let entry = model_map.entry(model).or_default();
        if entry.provider.is_empty() && !provider.is_empty() {
            entry.provider = provider;
        }
        entry.calls += 1;
        entry.input_tokens += in_t.max(0) as u64;
        entry.output_tokens += out_t.max(0) as u64;
        entry.cache_read_tokens += cr_t.max(0) as u64;
        entry.total_cost_usd += cost;
        entry.cache_savings_usd += sav;
        if st == 2 {
            entry.error_count += 1;
        }
        entry.durations.push(dur.max(0.0));
    }

    let mut models: Vec<ModelStats> = model_map
        .into_iter()
        .map(|(model, mut acc)| {
            acc.durations.sort_by(f64::total_cmp);
            let total_tokens = acc.input_tokens.saturating_add(acc.output_tokens);
            ModelStats {
                model,
                provider: acc.provider,
                calls: acc.calls,
                input_tokens: acc.input_tokens,
                output_tokens: acc.output_tokens,
                cache_read_tokens: acc.cache_read_tokens,
                total_tokens,
                cache_hit_ratio: compute_cache_hit_ratio(acc.cache_read_tokens, acc.input_tokens),
                total_cost_usd: acc.total_cost_usd,
                cache_savings_usd: acc.cache_savings_usd,
                p50_ms: percentile_sorted(&acc.durations, 0.50),
                p95_ms: percentile_sorted(&acc.durations, 0.95),
                error_count: acc.error_count,
            }
        })
        .collect();
    models.sort_by(|a, b| {
        b.total_cost_usd
            .total_cmp(&a.total_cost_usd)
            .then_with(|| b.calls.cmp(&a.calls))
    });
    summary.models = models;

    // By-Tool / MCP aggregation across tool_call & mcp_call spans.
    #[derive(Default)]
    struct ToolAccum {
        kind: SpanKind,
        calls: u64,
        error_count: u64,
        durations: Vec<f64>,
    }

    let mut tool_map: BTreeMap<(String, String), ToolAccum> = BTreeMap::new();
    let mut t_stmt = conn.prepare_cached(
        "SELECT span_kind, COALESCE(tool_name, mcp_method, name), duration_ms, status_code
         FROM spans
         WHERE span_kind IN ('tool_call', 'mcp_call')",
    )?;
    let t_rows = t_stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, f64>(2)?,
            row.get::<_, i32>(3)?,
        ))
    })?;
    for r in t_rows {
        let (kind_str, name, dur, st) = r?;
        let key = (name, kind_str.clone());
        let entry = tool_map.entry(key).or_insert_with(|| ToolAccum {
            kind: SpanKind::from_str_lossy(&kind_str),
            ..Default::default()
        });
        entry.calls += 1;
        if st == 2 {
            entry.error_count += 1;
        }
        entry.durations.push(dur.max(0.0));
    }

    let mut tools: Vec<ToolStats> = tool_map
        .into_iter()
        .map(|((name, _), mut acc)| {
            acc.durations.sort_by(f64::total_cmp);
            ToolStats {
                name,
                kind: acc.kind,
                calls: acc.calls,
                p50_ms: percentile_sorted(&acc.durations, 0.50),
                p95_ms: percentile_sorted(&acc.durations, 0.95),
                error_count: acc.error_count,
            }
        })
        .collect();
    tools.sort_by(|a, b| {
        b.calls
            .cmp(&a.calls)
            .then_with(|| b.p95_ms.total_cmp(&a.p95_ms))
    });
    summary.tools = tools;

    Ok(summary)
}

fn load_raw_traces(conn: &Connection) -> Result<Vec<TraceSummary>> {
    let mut stmt = conn.prepare_cached(
        "SELECT
            trace_id, root_span_id, service_name, root_name, root_kind,
            conversation_id, session_id, models_json,
            start_time_ns, end_time_ns, duration_ms,
            span_count, llm_turns, tool_calls, mcp_calls, error_count,
            input_tokens, uncached_input_tokens, output_tokens,
            cache_read_tokens, cache_write_tokens, reasoning_tokens, total_tokens,
            cache_hit_ratio, total_cost_usd, cache_savings_usd,
            has_unpriced_models, stitched_child_count, stitched_into_trace_id, status
         FROM traces",
    )?;
    let rows = stmt.query_map([], row_to_trace_summary)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Computes canonical stitched rollups on read by grouping direct-only `traces` rows by
/// `COALESCE(stitched_into_trace_id, trace_id)` so totals are always exact and never double-counted.
fn load_canonical_traces(conn: &Connection) -> Result<Vec<TraceSummary>> {
    let raw = load_raw_traces(conn)?;
    let mut groups: BTreeMap<String, Vec<TraceSummary>> = BTreeMap::new();
    for t in raw {
        let canonical = t
            .stitched_into_trace_id
            .clone()
            .unwrap_or_else(|| t.trace_id.clone());
        groups.entry(canonical).or_default().push(t);
    }

    let mut out = Vec::with_capacity(groups.len());
    for (canonical_id, members) in groups {
        // Prefer the actual canonical root trace row for root metadata.
        let root_idx = members
            .iter()
            .position(|m| m.trace_id == canonical_id)
            .unwrap_or(0);
        let root = &members[root_idx];

        let mut agg = TraceSummary {
            trace_id: canonical_id,
            root_span_id: root.root_span_id.clone(),
            service_name: root.service_name.clone(),
            root_name: root.root_name.clone(),
            root_kind: root.root_kind,
            conversation_id: root.conversation_id.clone(),
            session_id: root.session_id.clone(),
            stitched_into_trace_id: None,
            ..Default::default()
        };

        let mut models: BTreeSet<String> = BTreeSet::new();
        let mut min_start: i64 = 0;
        let mut max_end: i64 = 0;
        let mut max_dur: f64 = 0.0;
        let mut stitched_child_spans: u64 = 0;

        for m in &members {
            if agg.service_name.is_empty() && !m.service_name.is_empty() {
                agg.service_name = m.service_name.clone();
            }
            for model in &m.models {
                models.insert(model.clone());
            }
            if m.start_time_ns > 0 && (min_start == 0 || m.start_time_ns < min_start) {
                min_start = m.start_time_ns;
            }
            if m.end_time_ns > 0 && m.end_time_ns > max_end {
                max_end = m.end_time_ns;
            }
            if m.duration_ms > max_dur {
                max_dur = m.duration_ms;
            }
            if m.trace_id != agg.trace_id {
                stitched_child_spans += m.span_count;
            }
            agg.span_count += m.span_count;
            agg.llm_turns += m.llm_turns;
            agg.tool_calls += m.tool_calls;
            agg.mcp_calls += m.mcp_calls;
            agg.error_count += m.error_count;
            agg.input_tokens += m.input_tokens;
            agg.uncached_input_tokens += m.uncached_input_tokens;
            agg.output_tokens += m.output_tokens;
            agg.cache_read_tokens += m.cache_read_tokens;
            agg.cache_write_tokens += m.cache_write_tokens;
            agg.reasoning_tokens += m.reasoning_tokens;
            agg.total_tokens += m.total_tokens;
            agg.total_cost_usd += m.total_cost_usd;
            agg.cache_savings_usd += m.cache_savings_usd;
            agg.has_unpriced_models |= m.has_unpriced_models;
        }

        agg.models = models.into_iter().collect();
        agg.start_time_ns = min_start;
        agg.end_time_ns = max_end;
        agg.duration_ms = if min_start > 0 && max_end >= min_start {
            compute_duration_ms(min_start, max_end)
        } else {
            max_dur.max(0.0)
        };
        agg.cache_hit_ratio = compute_cache_hit_ratio(agg.cache_read_tokens, agg.input_tokens);
        agg.stitched_child_count = stitched_child_spans;
        agg.status = if agg.error_count > 0 {
            "error".to_string()
        } else {
            "ok".to_string()
        };

        out.push(agg);
    }

    Ok(out)
}

fn matches_filter(t: &TraceSummary, needle: &str) -> bool {
    t.trace_id.to_ascii_lowercase().contains(needle)
        || t.service_name.to_ascii_lowercase().contains(needle)
        || t.root_name.to_ascii_lowercase().contains(needle)
        || t.status.to_ascii_lowercase().contains(needle)
        || t.session_id
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().contains(needle))
        || t.models
            .iter()
            .any(|m| m.to_ascii_lowercase().contains(needle))
}

fn sort_traces(traces: &mut [TraceSummary], sort: TraceSort) {
    match sort {
        TraceSort::Recent => traces.sort_by(|a, b| {
            b.start_time_ns
                .cmp(&a.start_time_ns)
                .then_with(|| a.trace_id.cmp(&b.trace_id))
        }),
        TraceSort::Cost => traces.sort_by(|a, b| {
            b.total_cost_usd
                .total_cmp(&a.total_cost_usd)
                .then_with(|| b.start_time_ns.cmp(&a.start_time_ns))
        }),
        TraceSort::Tokens => traces.sort_by(|a, b| {
            b.total_tokens
                .cmp(&a.total_tokens)
                .then_with(|| b.start_time_ns.cmp(&a.start_time_ns))
        }),
        TraceSort::Duration => traces.sort_by(|a, b| {
            b.duration_ms
                .total_cmp(&a.duration_ms)
                .then_with(|| b.start_time_ns.cmp(&a.start_time_ns))
        }),
        TraceSort::Errors => traces.sort_by(|a, b| {
            b.error_count
                .cmp(&a.error_count)
                .then_with(|| b.start_time_ns.cmp(&a.start_time_ns))
        }),
    }
}

fn row_to_trace_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<TraceSummary> {
    let root_kind_str: String = row.get(4)?;
    let models_json: String = row.get(7)?;
    let models: Vec<String> = serde_json::from_str(&models_json).unwrap_or_default();
    let has_unpriced: i64 = row.get(26)?;
    Ok(TraceSummary {
        trace_id: row.get(0)?,
        root_span_id: row.get(1)?,
        service_name: row.get(2)?,
        root_name: row.get(3)?,
        root_kind: SpanKind::from_str_lossy(&root_kind_str),
        conversation_id: row.get(5)?,
        session_id: row.get(6)?,
        models,
        start_time_ns: row.get(8)?,
        end_time_ns: row.get(9)?,
        duration_ms: row.get::<_, f64>(10)?.max(0.0),
        span_count: row.get::<_, i64>(11)?.max(0) as u64,
        llm_turns: row.get::<_, i64>(12)?.max(0) as u64,
        tool_calls: row.get::<_, i64>(13)?.max(0) as u64,
        mcp_calls: row.get::<_, i64>(14)?.max(0) as u64,
        error_count: row.get::<_, i64>(15)?.max(0) as u64,
        input_tokens: row.get::<_, i64>(16)?.max(0) as u64,
        uncached_input_tokens: row.get::<_, i64>(17)?.max(0) as u64,
        output_tokens: row.get::<_, i64>(18)?.max(0) as u64,
        cache_read_tokens: row.get::<_, i64>(19)?.max(0) as u64,
        cache_write_tokens: row.get::<_, i64>(20)?.max(0) as u64,
        reasoning_tokens: row.get::<_, i64>(21)?.max(0) as u64,
        total_tokens: row.get::<_, i64>(22)?.max(0) as u64,
        cache_hit_ratio: row.get(23)?,
        total_cost_usd: row.get(24)?,
        cache_savings_usd: row.get(25)?,
        has_unpriced_models: has_unpriced != 0,
        stitched_child_count: row.get::<_, i64>(27)?.max(0) as u64,
        stitched_into_trace_id: row.get(28)?,
        status: row.get(29)?,
    })
}

fn row_to_normalized_span(row: &rusqlite::Row<'_>) -> rusqlite::Result<NormalizedSpan> {
    let span_kind_str: String = row.get(13)?;
    let finish_json: String = row.get(28)?;
    let finish_reasons: Vec<String> = serde_json::from_str(&finish_json).unwrap_or_default();
    let price_status_str: String = row.get(43)?;

    Ok(NormalizedSpan {
        trace_id: row.get(0)?,
        span_id: row.get(1)?,
        parent_span_id: row.get(2)?,
        name: row.get(3)?,
        otel_kind: row.get(4)?,
        status_code: row.get(5)?,
        status_message: row.get(6)?,
        start_time_ns: row.get(7)?,
        end_time_ns: row.get(8)?,
        duration_ms: row.get::<_, f64>(9)?.max(0.0),
        service_name: row.get(10)?,
        scope_name: row.get(11)?,
        scope_version: row.get(12)?,
        span_kind: SpanKind::from_str_lossy(&span_kind_str),
        operation_name: row.get(14)?,
        provider: row.get(15)?,
        request_model: row.get(16)?,
        response_model: row.get(17)?,
        effective_model: row.get(18)?,
        agent_name: row.get(19)?,
        tool_name: row.get(20)?,
        tool_call_id: row.get(21)?,
        mcp_method: row.get(22)?,
        conversation_id: row.get(23)?,
        session_id: row.get(24)?,
        parent_session_id: row.get(25)?,
        process_pid: row.get(26)?,
        process_parent_pid: row.get(27)?,
        finish_reasons,
        service_tier: row.get(29)?,
        processing_mode: row.get(30)?,
        speed_mode: None,
        input_tokens: row.get::<_, i64>(31)?.max(0) as u64,
        uncached_input_tokens: row.get::<_, i64>(32)?.max(0) as u64,
        output_tokens: row.get::<_, i64>(33)?.max(0) as u64,
        cache_read_tokens: row.get::<_, i64>(34)?.max(0) as u64,
        cache_write_tokens: row.get::<_, i64>(35)?.max(0) as u64,
        cache_write_1h_tokens: 0,
        reasoning_tokens: row.get::<_, i64>(36)?.max(0) as u64,
        cost: CostBreakdown {
            base_input_cost_usd: row.get(37)?,
            cache_read_cost_usd: row.get(38)?,
            cache_write_cost_usd: row.get(39)?,
            output_cost_usd: row.get(40)?,
            total_cost_usd: row.get(41)?,
            cache_savings_usd: row.get(42)?,
            price_status: PriceStatus::from_str_lossy(&price_status_str),
            matched_price_provider: row.get(44)?,
            matched_price_model: row.get(45)?,
        },
        input_messages_json: row.get(46)?,
        output_messages_json: row.get(47)?,
        tool_arguments_json: row.get(48)?,
        tool_result_json: row.get(49)?,
        stitched_parent_trace_id: row.get(50)?,
        stitched_parent_span_id: row.get(51)?,
        stitch_reason: row.get(52)?,
        stitch_confidence: row.get(53)?,
        ingested_at_ns: row.get(54)?,
        events: Vec::new(),
        attributes: Vec::new(),
    })
}
