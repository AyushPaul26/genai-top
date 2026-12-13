use std::collections::{BTreeSet, HashSet};

use rusqlite::{Connection, TransactionBehavior, params};

use crate::error::Result;
use crate::model::{NormalizedSpan, compute_cache_hit_ratio, compute_duration_ms};
use crate::stitch::{StitchConfig, canonical_root_trace, stitch_batch};

/// Atomically ingests a batch of normalized spans in a single `BEGIN IMMEDIATE` transaction,
/// runs bidirectional orphan stitching, recomputes direct trace rollups, and performs
/// hysteresis-throttled ring-buffer pruning.
pub fn ingest_spans_tx(
    conn: &mut Connection,
    spans: &[NormalizedSpan],
    stitch_config: &StitchConfig,
    max_traces: usize,
    prune_cycles: &mut u64,
    file_backed: bool,
) -> Result<()> {
    if spans.is_empty() {
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now_ns = current_time_ns();

    let mut touched_traces: HashSet<String> = HashSet::new();

    for span in spans {
        touched_traces.insert(span.trace_id.clone());

        // Ensure parent `traces` row exists for FK integrity.
        tx.execute(
            "INSERT OR IGNORE INTO traces (trace_id, first_seen_at_ns, updated_at_ns)
             VALUES (?1, ?2, ?2)",
            params![span.trace_id, now_ns],
        )?;

        let finish_reasons_json =
            serde_json::to_string(&span.finish_reasons).unwrap_or_else(|_| "[]".to_string());

        tx.execute(
            "INSERT INTO spans (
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
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10,
                ?11, ?12, ?13,
                ?14, ?15, ?16, ?17, ?18, ?19,
                ?20, ?21, ?22, ?23, ?24, ?25,
                ?26, ?27, ?28,
                ?29, ?30, ?31,
                ?32, ?33, ?34,
                ?35, ?36, ?37,
                ?38, ?39, ?40,
                ?41, ?42, ?43,
                ?44, ?45, ?46,
                ?47, ?48, ?49, ?50,
                ?51, ?52, ?53, ?54,
                ?55
            )
            ON CONFLICT(trace_id, span_id) DO UPDATE SET
                parent_span_id = excluded.parent_span_id,
                name = excluded.name,
                otel_kind = excluded.otel_kind,
                status_code = excluded.status_code,
                status_message = excluded.status_message,
                start_time_ns = excluded.start_time_ns,
                end_time_ns = excluded.end_time_ns,
                duration_ms = excluded.duration_ms,
                service_name = excluded.service_name,
                scope_name = excluded.scope_name,
                scope_version = excluded.scope_version,
                span_kind = excluded.span_kind,
                operation_name = excluded.operation_name,
                provider = excluded.provider,
                request_model = excluded.request_model,
                response_model = excluded.response_model,
                effective_model = excluded.effective_model,
                agent_name = excluded.agent_name,
                tool_name = excluded.tool_name,
                tool_call_id = excluded.tool_call_id,
                mcp_method = excluded.mcp_method,
                conversation_id = excluded.conversation_id,
                session_id = excluded.session_id,
                parent_session_id = excluded.parent_session_id,
                process_pid = excluded.process_pid,
                process_parent_pid = excluded.process_parent_pid,
                finish_reasons_json = excluded.finish_reasons_json,
                service_tier = excluded.service_tier,
                processing_mode = excluded.processing_mode,
                input_tokens = excluded.input_tokens,
                uncached_input_tokens = excluded.uncached_input_tokens,
                output_tokens = excluded.output_tokens,
                cache_read_tokens = excluded.cache_read_tokens,
                cache_write_tokens = excluded.cache_write_tokens,
                reasoning_tokens = excluded.reasoning_tokens,
                base_input_cost_usd = excluded.base_input_cost_usd,
                cache_read_cost_usd = excluded.cache_read_cost_usd,
                cache_write_cost_usd = excluded.cache_write_cost_usd,
                output_cost_usd = excluded.output_cost_usd,
                total_cost_usd = excluded.total_cost_usd,
                cache_savings_usd = excluded.cache_savings_usd,
                price_status = excluded.price_status,
                matched_price_provider = excluded.matched_price_provider,
                matched_price_model = excluded.matched_price_model,
                input_messages_json = excluded.input_messages_json,
                output_messages_json = excluded.output_messages_json,
                tool_arguments_json = excluded.tool_arguments_json,
                tool_result_json = excluded.tool_result_json,
                stitched_parent_trace_id = CASE
                    WHEN spans.parent_span_id = excluded.parent_span_id THEN spans.stitched_parent_trace_id
                    ELSE excluded.stitched_parent_trace_id
                END,
                stitched_parent_span_id = CASE
                    WHEN spans.parent_span_id = excluded.parent_span_id THEN spans.stitched_parent_span_id
                    ELSE excluded.stitched_parent_span_id
                END,
                stitch_reason = CASE
                    WHEN spans.parent_span_id = excluded.parent_span_id THEN spans.stitch_reason
                    ELSE excluded.stitch_reason
                END,
                stitch_confidence = CASE
                    WHEN spans.parent_span_id = excluded.parent_span_id THEN spans.stitch_confidence
                    ELSE excluded.stitch_confidence
                END,
                ingested_at_ns = excluded.ingested_at_ns",
            params![
                span.trace_id,
                span.span_id,
                span.parent_span_id,
                span.name,
                span.otel_kind,
                span.status_code,
                span.status_message,
                span.start_time_ns,
                span.end_time_ns,
                span.duration_ms.max(0.0),
                span.service_name,
                span.scope_name,
                span.scope_version,
                span.span_kind.as_str(),
                span.operation_name,
                span.provider,
                span.request_model,
                span.response_model,
                span.effective_model,
                span.agent_name,
                span.tool_name,
                span.tool_call_id,
                span.mcp_method,
                span.conversation_id,
                span.session_id,
                span.parent_session_id,
                span.process_pid,
                span.process_parent_pid,
                finish_reasons_json,
                span.service_tier,
                span.processing_mode,
                span.input_tokens as i64,
                span.uncached_input_tokens as i64,
                span.output_tokens as i64,
                span.cache_read_tokens as i64,
                span.cache_write_tokens as i64,
                span.reasoning_tokens as i64,
                span.cost.base_input_cost_usd,
                span.cost.cache_read_cost_usd,
                span.cost.cache_write_cost_usd,
                span.cost.output_cost_usd,
                span.cost.total_cost_usd,
                span.cost.cache_savings_usd,
                span.cost.price_status.as_str(),
                span.cost.matched_price_provider,
                span.cost.matched_price_model,
                span.input_messages_json,
                span.output_messages_json,
                span.tool_arguments_json,
                span.tool_result_json,
                span.stitched_parent_trace_id,
                span.stitched_parent_span_id,
                span.stitch_reason,
                span.stitch_confidence,
                span.ingested_at_ns,
            ],
        )?;

        // Replace span_events idempotently.
        tx.execute(
            "DELETE FROM span_events WHERE trace_id = ?1 AND span_id = ?2",
            params![span.trace_id, span.span_id],
        )?;
        if !span.events.is_empty() {
            let mut ev_stmt = tx.prepare_cached(
                "INSERT INTO span_events (trace_id, span_id, seq, time_ns, name, attributes_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for ev in &span.events {
                ev_stmt.execute(params![
                    span.trace_id,
                    span.span_id,
                    ev.seq,
                    ev.time_ns,
                    ev.name,
                    ev.attributes_json,
                ])?;
            }
        }

        // Replace attributes idempotently.
        tx.execute(
            "DELETE FROM attributes WHERE trace_id = ?1 AND span_id = ?2",
            params![span.trace_id, span.span_id],
        )?;
        if !span.attributes.is_empty() {
            let mut attr_stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO attributes (trace_id, span_id, scope, key, value_type, value_text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for attr in &span.attributes {
                attr_stmt.execute(params![
                    span.trace_id,
                    span.span_id,
                    attr.scope,
                    attr.key,
                    attr.value_type,
                    attr.value_text,
                ])?;
            }
        }
    }

    // Bidirectional orphan stitching inside the same transaction.
    let stitched_roots = stitch_batch(&tx, spans, stitch_config)?;

    // Recompute direct-only rollups for all touched traces and their canonical roots (Amendment 2).
    let mut rollup_targets = touched_traces.clone();
    for tid in &touched_traces {
        let root = canonical_root_trace(&tx, tid)?;
        rollup_targets.insert(root);
    }
    rollup_targets.extend(stitched_roots);

    for tid in &rollup_targets {
        recompute_direct_trace_rollup(&tx, tid, now_ns)?;
    }

    // Ring-buffer retention pruning with 5% hysteresis.
    let pruned = if max_traces > 0 {
        prune_traces_with_hysteresis(&tx, max_traces)?
    } else {
        false
    };

    tx.commit()?;

    if pruned && file_backed {
        *prune_cycles = prune_cycles.saturating_add(1);
        if (*prune_cycles).is_multiple_of(200) {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        }
    }

    Ok(())
}

/// Recomputes direct-only per-`trace_id` rollup metrics in `traces` from `spans WHERE trace_id = ?1`.
/// Stitched canonical rollups are aggregated on read by `COALESCE(stitched_into_trace_id, trace_id)`
/// so raw mode and stitched mode never double-count.
pub fn recompute_direct_trace_rollup(tx: &Connection, trace_id: &str, now_ns: i64) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "SELECT span_id, parent_span_id, name, service_name, span_kind,
                status_code, start_time_ns, end_time_ns, duration_ms,
                effective_model, conversation_id, session_id,
                input_tokens, uncached_input_tokens, output_tokens,
                cache_read_tokens, cache_write_tokens, reasoning_tokens,
                total_cost_usd, cache_savings_usd, price_status
         FROM spans
         WHERE trace_id = ?1
         ORDER BY start_time_ns ASC, span_id ASC",
    )?;

    let rows = stmt.query_map(params![trace_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i32>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, i64>(7)?,
            row.get::<_, f64>(8)?,
            row.get::<_, Option<String>>(9)?,
            row.get::<_, Option<String>>(10)?,
            row.get::<_, Option<String>>(11)?,
            row.get::<_, i64>(12)?,
            row.get::<_, i64>(13)?,
            row.get::<_, i64>(14)?,
            row.get::<_, i64>(15)?,
            row.get::<_, i64>(16)?,
            row.get::<_, i64>(17)?,
            row.get::<_, f64>(18)?,
            row.get::<_, f64>(19)?,
            row.get::<_, String>(20)?,
        ))
    })?;

    let mut root_span_id: Option<String> = None;
    let mut root_name = String::new();
    let mut root_kind = "other".to_string();
    let mut service_name = String::new();
    let mut conversation_id: Option<String> = None;
    let mut session_id: Option<String> = None;
    let mut models: BTreeSet<String> = BTreeSet::new();

    let mut min_start: i64 = 0;
    let mut max_end: i64 = 0;
    let mut max_span_dur: f64 = 0.0;
    let mut span_count: i64 = 0;
    let mut llm_turns: i64 = 0;
    let mut tool_calls: i64 = 0;
    let mut mcp_calls: i64 = 0;
    let mut error_count: i64 = 0;
    let mut input_tokens: u64 = 0;
    let mut uncached_input_tokens: u64 = 0;
    let mut output_tokens: u64 = 0;
    let mut cache_read_tokens: u64 = 0;
    let mut cache_write_tokens: u64 = 0;
    let mut reasoning_tokens: u64 = 0;
    let mut total_cost_usd: f64 = 0.0;
    let mut cache_savings_usd: f64 = 0.0;
    let mut has_unpriced_models: i64 = 0;

    let mut found_explicit_root = false;

    for row in rows {
        let (
            span_id,
            parent_span_id,
            name,
            svc,
            kind,
            status_code,
            start_ns,
            end_ns,
            dur_ms,
            model,
            conv,
            sess,
            in_tok,
            unc_tok,
            out_tok,
            cr_tok,
            cw_tok,
            reas_tok,
            cost,
            savings,
            price_status,
        ) = row?;

        span_count += 1;

        if parent_span_id.is_empty() && !found_explicit_root {
            root_span_id = Some(span_id);
            root_name = name;
            root_kind = kind.clone();
            found_explicit_root = true;
        } else if root_span_id.is_none() {
            root_span_id = Some(span_id);
            root_name = name;
            root_kind = kind.clone();
        }

        if service_name.is_empty() && !svc.is_empty() {
            service_name = svc;
        }
        if conversation_id.is_none() && conv.as_deref().is_some_and(|s| !s.is_empty()) {
            conversation_id = conv;
        }
        if session_id.is_none() && sess.as_deref().is_some_and(|s| !s.is_empty()) {
            session_id = sess;
        }
        if let Some(m) = model
            && !m.is_empty()
        {
            models.insert(m);
        }

        if start_ns > 0 && (min_start == 0 || start_ns < min_start) {
            min_start = start_ns;
        }
        if end_ns > 0 && end_ns > max_end {
            max_end = end_ns;
        }
        if dur_ms > max_span_dur {
            max_span_dur = dur_ms;
        }

        match kind.as_str() {
            "llm_chat" => llm_turns += 1,
            "tool_call" => tool_calls += 1,
            "mcp_call" => mcp_calls += 1,
            _ => {}
        }
        if status_code == 2 {
            error_count += 1;
        }

        input_tokens = input_tokens.saturating_add(in_tok.max(0) as u64);
        uncached_input_tokens = uncached_input_tokens.saturating_add(unc_tok.max(0) as u64);
        output_tokens = output_tokens.saturating_add(out_tok.max(0) as u64);
        cache_read_tokens = cache_read_tokens.saturating_add(cr_tok.max(0) as u64);
        cache_write_tokens = cache_write_tokens.saturating_add(cw_tok.max(0) as u64);
        reasoning_tokens = reasoning_tokens.saturating_add(reas_tok.max(0) as u64);

        total_cost_usd += cost;
        cache_savings_usd += savings;
        if price_status == "unpriced" {
            has_unpriced_models = 1;
        }
    }

    if span_count == 0 {
        return Ok(());
    }

    let duration_ms = if min_start > 0 && max_end >= min_start {
        compute_duration_ms(min_start, max_end)
    } else {
        max_span_dur.max(0.0)
    };
    let total_tokens = input_tokens.saturating_add(output_tokens);
    let cache_hit_ratio = compute_cache_hit_ratio(cache_read_tokens, input_tokens);
    let status = if error_count > 0 { "error" } else { "ok" };
    let models_vec: Vec<String> = models.into_iter().collect();
    let models_json = serde_json::to_string(&models_vec).unwrap_or_else(|_| "[]".to_string());

    let stitched_child_count: i64 = tx.query_row(
        "SELECT COALESCE(SUM(span_count), 0) FROM traces WHERE stitched_into_trace_id = ?1",
        params![trace_id],
        |row| row.get(0),
    )?;

    tx.execute(
        "UPDATE traces SET
            root_span_id = ?1,
            service_name = ?2,
            root_name = ?3,
            root_kind = ?4,
            conversation_id = ?5,
            session_id = ?6,
            models_json = ?7,
            start_time_ns = ?8,
            end_time_ns = ?9,
            duration_ms = ?10,
            span_count = ?11,
            llm_turns = ?12,
            tool_calls = ?13,
            mcp_calls = ?14,
            error_count = ?15,
            input_tokens = ?16,
            uncached_input_tokens = ?17,
            output_tokens = ?18,
            cache_read_tokens = ?19,
            cache_write_tokens = ?20,
            reasoning_tokens = ?21,
            total_tokens = ?22,
            cache_hit_ratio = ?23,
            total_cost_usd = ?24,
            cache_savings_usd = ?25,
            has_unpriced_models = ?26,
            stitched_child_count = ?27,
            status = ?28,
            updated_at_ns = ?29
         WHERE trace_id = ?30",
        params![
            root_span_id,
            service_name,
            root_name,
            root_kind,
            conversation_id,
            session_id,
            models_json,
            min_start,
            max_end,
            duration_ms,
            span_count,
            llm_turns,
            tool_calls,
            mcp_calls,
            error_count,
            input_tokens as i64,
            uncached_input_tokens as i64,
            output_tokens as i64,
            cache_read_tokens as i64,
            cache_write_tokens as i64,
            reasoning_tokens as i64,
            total_tokens as i64,
            cache_hit_ratio,
            total_cost_usd,
            cache_savings_usd,
            has_unpriced_models,
            stitched_child_count,
            status,
            now_ns,
            trace_id,
        ],
    )?;

    Ok(())
}

/// Prunes oldest root traces (plus any absorbed orphan traces pointing to them via
/// `stitched_into_trace_id`) once root trace count exceeds `max_traces + max(10, max_traces / 20)`.
pub fn prune_traces_with_hysteresis(tx: &Connection, max_traces: usize) -> Result<bool> {
    let root_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM traces WHERE stitched_into_trace_id IS NULL",
        [],
        |row| row.get(0),
    )?;
    let hysteresis = (max_traces / 20).max(10);
    let threshold = max_traces.saturating_add(hysteresis) as i64;
    if root_count <= threshold {
        return Ok(false);
    }
    let to_delete = root_count - (max_traces as i64);
    prune_oldest_roots(tx, to_delete)?;
    Ok(true)
}

/// Immediately prunes oldest root traces down to `max_traces` (cascading to stitched children).
pub fn prune_oldest_roots(tx: &Connection, delete_count: i64) -> Result<usize> {
    if delete_count <= 0 {
        return Ok(0);
    }
    let mut stmt = tx.prepare_cached(
        "SELECT trace_id FROM traces
         WHERE stitched_into_trace_id IS NULL
         ORDER BY start_time_ns ASC, first_seen_at_ns ASC
         LIMIT ?1",
    )?;
    let root_ids: Vec<String> = stmt
        .query_map(params![delete_count], |row| row.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut deleted = 0usize;
    for root_id in &root_ids {
        // Delete absorbed orphans pointing to this canonical root first, then the root itself.
        // ON DELETE CASCADE removes all spans, span_events, and attributes atomically.
        deleted += tx.execute(
            "DELETE FROM traces WHERE stitched_into_trace_id = ?1",
            params![root_id],
        )?;
        deleted += tx.execute("DELETE FROM traces WHERE trace_id = ?1", params![root_id])?;
    }
    Ok(deleted)
}

pub fn current_time_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
