use std::collections::HashSet;

use rusqlite::{Connection, params};

use crate::error::Result;
use crate::model::{NormalizedSpan, SpanKind};

#[derive(Debug, Clone)]
pub struct StitchConfig {
    pub enabled: bool,
    /// Small local-clock jitter tolerance (default 100ms per Amendment 5 so sequential turns never stitch).
    pub jitter_ns: i64,
    /// Grace window for child span flush after parent returns (default 5s).
    pub end_grace_ns: i64,
    /// Ambiguity tie window in milliseconds (default 50ms).
    pub ambiguity_window_ms: f64,
}

impl Default for StitchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            jitter_ns: 100_000_000,      // 100 ms
            end_grace_ns: 5_000_000_000, // 5 s
            ambiguity_window_ms: 50.0,
        }
    }
}

#[derive(Debug, Clone)]
struct SpanRow {
    trace_id: String,
    span_id: String,
    name: String,
    service_name: String,
    span_kind: SpanKind,
    start_time_ns: i64,
    end_time_ns: i64,
    duration_ms: f64,
    conversation_id: Option<String>,
    session_id: Option<String>,
    parent_session_id: Option<String>,
    process_pid: Option<String>,
    process_parent_pid: Option<String>,
    stitched_parent_trace_id: Option<String>,
    stitched_parent_span_id: Option<String>,
    stitch_confidence: Option<f64>,
}

#[derive(Debug, Clone)]
struct CandidateMatch {
    parent: SpanRow,
    tier: u8,
    confidence: f64,
    reason: &'static str,
}

const SUBAGENT_KEYWORDS: &[&str] = &[
    "task", "agent", "subagent", "dispatch", "claude", "codex", "spawn", "delegate",
];

/// Runs bidirectional non-destructive orphan stitching inside an active SQLite write transaction.
/// Returns all canonical trace IDs whose rollups may have been affected.
pub fn stitch_batch(
    tx: &Connection,
    newly_ingested: &[NormalizedSpan],
    config: &StitchConfig,
) -> Result<HashSet<String>> {
    let mut affected_roots = HashSet::new();
    if !config.enabled || newly_ingested.is_empty() {
        return Ok(affected_roots);
    }

    // Direction A: Newly ingested orphan root spans -> search existing candidate parent spans.
    for span in newly_ingested {
        if !span.parent_span_id.is_empty() {
            continue;
        }
        let Some(orphan) = load_span_row(tx, &span.trace_id, &span.span_id)? else {
            continue;
        };
        if orphan.stitched_parent_span_id.is_some() {
            continue;
        }
        if let Some(root) = try_stitch_orphan(tx, &orphan, config)? {
            affected_roots.insert(root);
        }
    }

    // Direction B: Newly ingested parent candidates -> search existing unstitched orphan roots
    // AND allow re-parenting upgrade from an outer Agent span to a strictly narrower ToolCall/McpCall
    // within the same canonical trace (Amendment 5).
    for span in newly_ingested {
        if !span.span_kind.is_stitch_parent_candidate() {
            continue;
        }
        let Some(parent) = load_span_row(tx, &span.trace_id, &span.span_id)? else {
            continue;
        };
        let parent_canonical = canonical_root_trace(tx, &parent.trace_id)?;
        let orphans = find_candidate_orphans_for_parent(tx, &parent, config)?;
        for orphan in orphans {
            if orphan.trace_id == parent.trace_id {
                continue;
            }
            if orphan.stitched_parent_span_id.is_none() {
                if let Some(root) = try_stitch_orphan(tx, &orphan, config)? {
                    affected_roots.insert(root);
                }
            } else if let Some(ref existing_parent_trace) = orphan.stitched_parent_trace_id
                && let Some(ref existing_parent_span) = orphan.stitched_parent_span_id
            {
                // Amendment 5: upgrade from outer Agent to strictly narrower ToolCall/McpCall in same canonical trace.
                let existing_canonical = canonical_root_trace(tx, existing_parent_trace)?;
                if existing_canonical == parent_canonical
                    && let Some(existing_p) =
                        load_span_row(tx, existing_parent_trace, existing_parent_span)?
                    && existing_p.span_kind == SpanKind::Agent
                    && matches!(parent.span_kind, SpanKind::ToolCall | SpanKind::McpCall)
                    && parent.duration_ms < existing_p.duration_ms
                    && let Some(matched) = score_pair(&orphan, &parent, config, false)
                    && matched.confidence + 1e-6 >= orphan.stitch_confidence.unwrap_or(0.0)
                {
                    apply_stitch(tx, &orphan, &matched)?;
                    affected_roots.insert(parent_canonical.clone());
                }
            }
        }
    }

    Ok(affected_roots)
}

fn try_stitch_orphan(
    tx: &Connection,
    orphan: &SpanRow,
    config: &StitchConfig,
) -> Result<Option<String>> {
    if orphan.start_time_ns <= 0 {
        return Ok(None);
    }

    let raw_candidates = find_candidate_parents_for_orphan(tx, orphan, config)?;
    if raw_candidates.is_empty() {
        return Ok(None);
    }

    // Count service-matching candidates to know if Tier 4 single-unambiguous rule applies.
    let service_candidate_count = raw_candidates
        .iter()
        .filter(|p| {
            !orphan.service_name.is_empty()
                && p.service_name == orphan.service_name
                && matches!(p.span_kind, SpanKind::ToolCall | SpanKind::Agent)
                && !has_conflicting_ids(orphan, p)
        })
        .count();
    let single_service_candidate = service_candidate_count == 1;

    let mut matches: Vec<CandidateMatch> = Vec::new();
    for p in raw_candidates {
        // Cycle guard: reject if candidate's canonical root equals orphan's trace_id
        // or if orphan is already an ancestor of candidate.
        if would_create_cycle(tx, &orphan.trace_id, &p.trace_id)? {
            continue;
        }
        if let Some(m) = score_pair(orphan, &p, config, single_service_candidate) {
            matches.push(m);
        }
    }

    if matches.is_empty() {
        return Ok(None);
    }

    // 1. Pick highest-confidence tier (lowest tier number: 1 > 2 > 3 > 4).
    let best_tier = matches.iter().map(|m| m.tier).min().unwrap();
    let mut tier_matches: Vec<CandidateMatch> = matches
        .into_iter()
        .filter(|m| m.tier == best_tier)
        .collect();

    // 2. Within winning tier: prefer ToolCall > McpCall > Agent, then narrowest duration_ms.
    tier_matches.sort_by(|a, b| {
        b.parent
            .span_kind
            .stitch_parent_priority()
            .cmp(&a.parent.span_kind.stitch_parent_priority())
            .then_with(|| a.parent.duration_ms.total_cmp(&b.parent.duration_ms))
            .then_with(|| a.parent.start_time_ns.cmp(&b.parent.start_time_ns))
    });

    // 3. Ambiguity guard: if top two have identical kind and overlapping durations within 50ms, do not stitch.
    if tier_matches.len() >= 2 {
        let first = &tier_matches[0].parent;
        let second = &tier_matches[1].parent;
        if first.span_kind == second.span_kind
            && (first.duration_ms - second.duration_ms).abs() <= config.ambiguity_window_ms
            && spans_overlap(first, second)
        {
            return Ok(None);
        }
    }

    let winner = &tier_matches[0];
    let canonical = apply_stitch(tx, orphan, winner)?;
    Ok(Some(canonical))
}

fn score_pair(
    orphan: &SpanRow,
    parent: &SpanRow,
    config: &StitchConfig,
    single_service_candidate: bool,
) -> Option<CandidateMatch> {
    if parent.trace_id == orphan.trace_id || !parent.span_kind.is_stitch_parent_candidate() {
        return None;
    }
    if !passes_temporal_overlap(orphan, parent, config) {
        return None;
    }

    // Tier 1: conversation_id + window (0.95)
    if let (Some(oc), Some(pc)) = (
        non_empty(orphan.conversation_id.as_deref()),
        non_empty(parent.conversation_id.as_deref()),
    ) && oc == pc
    {
        return Some(CandidateMatch {
            parent: parent.clone(),
            tier: 1,
            confidence: 0.95,
            reason: "conversation_id+window",
        });
    }

    // Tier 2: session_id + window (0.90)
    if let (Some(os), Some(ps)) = (
        non_empty(orphan.session_id.as_deref()),
        non_empty(parent.session_id.as_deref()),
    ) && os == ps
    {
        return Some(CandidateMatch {
            parent: parent.clone(),
            tier: 2,
            confidence: 0.90,
            reason: "session_id+window",
        });
    }

    // Tier 3: parent_hint + window (0.80)
    let parent_hint_match = non_empty(orphan.parent_session_id.as_deref())
        .zip(non_empty(parent.session_id.as_deref()))
        .is_some_and(|(oh, ps)| oh == ps);
    let pid_match = non_empty(orphan.process_parent_pid.as_deref())
        .zip(non_empty(parent.process_pid.as_deref()))
        .is_some_and(|(oppid, ppid)| oppid == ppid);
    if parent_hint_match || pid_match {
        return Some(CandidateMatch {
            parent: parent.clone(),
            tier: 3,
            confidence: 0.80,
            reason: "parent_hint+window",
        });
    }

    // Tier 4: service_dispatch + window (0.65)
    // Negative correlation guard (Amendment 5): reject if both have non-empty differing session_id or conversation_id.
    if has_conflicting_ids(orphan, parent) {
        return None;
    }

    if !orphan.service_name.is_empty()
        && orphan.service_name == parent.service_name
        && matches!(parent.span_kind, SpanKind::ToolCall | SpanKind::Agent)
        && is_strictly_contained(orphan, parent, config.jitter_ns)
        && (is_subagent_like_name(&parent.name) || single_service_candidate)
    {
        return Some(CandidateMatch {
            parent: parent.clone(),
            tier: 4,
            confidence: 0.65,
            reason: "service_dispatch+window",
        });
    }

    None
}

/// Amendment 5: require true temporal overlap so sequential multi-turn traces never stitch.
fn passes_temporal_overlap(orphan: &SpanRow, parent: &SpanRow, config: &StitchConfig) -> bool {
    if orphan.start_time_ns <= 0 || parent.start_time_ns <= 0 || parent.end_time_ns <= 0 {
        return false;
    }
    // Orphan must start at or after parent start (with small local-clock jitter),
    // and strictly before parent ends (true overlap!).
    let starts_after_parent_start =
        orphan.start_time_ns >= parent.start_time_ns.saturating_sub(config.jitter_ns);
    let starts_before_parent_end = orphan.start_time_ns < parent.end_time_ns;
    let ends_within_grace = if orphan.end_time_ns > 0 {
        orphan.end_time_ns <= parent.end_time_ns.saturating_add(config.end_grace_ns)
    } else {
        true
    };
    starts_after_parent_start && starts_before_parent_end && ends_within_grace
}

fn is_strictly_contained(orphan: &SpanRow, parent: &SpanRow, jitter_ns: i64) -> bool {
    orphan.start_time_ns >= parent.start_time_ns.saturating_sub(jitter_ns)
        && orphan.start_time_ns < parent.end_time_ns
        && (orphan.end_time_ns <= 0
            || orphan.end_time_ns <= parent.end_time_ns.saturating_add(jitter_ns))
}

fn has_conflicting_ids(orphan: &SpanRow, parent: &SpanRow) -> bool {
    let diff_session = non_empty(orphan.session_id.as_deref())
        .zip(non_empty(parent.session_id.as_deref()))
        .is_some_and(|(o, p)| o != p);
    let diff_conv = non_empty(orphan.conversation_id.as_deref())
        .zip(non_empty(parent.conversation_id.as_deref()))
        .is_some_and(|(o, p)| o != p);
    diff_session || diff_conv
}

fn spans_overlap(a: &SpanRow, b: &SpanRow) -> bool {
    a.start_time_ns < b.end_time_ns && b.start_time_ns < a.end_time_ns
}

fn is_subagent_like_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SUBAGENT_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

/// Persists stitch link on the orphan root span AND maintains the flattened canonical root invariant
/// on `traces.stitched_into_trace_id` (Amendment 2).
fn apply_stitch(tx: &Connection, orphan: &SpanRow, matched: &CandidateMatch) -> Result<String> {
    let canonical_root = canonical_root_trace(tx, &matched.parent.trace_id)?;

    tx.execute(
        "UPDATE spans
         SET stitched_parent_trace_id = ?1,
             stitched_parent_span_id = ?2,
             stitch_reason = ?3,
             stitch_confidence = ?4
         WHERE trace_id = ?5 AND span_id = ?6",
        params![
            matched.parent.trace_id,
            matched.parent.span_id,
            matched.reason,
            matched.confidence,
            orphan.trace_id,
            orphan.span_id,
        ],
    )?;

    // Flattened canonical root invariant: if C was already stitched into B, and B now stitches into A,
    // update both B and C to point directly to A!
    tx.execute(
        "UPDATE traces
         SET stitched_into_trace_id = ?1
         WHERE trace_id = ?2 OR stitched_into_trace_id = ?2",
        params![canonical_root, orphan.trace_id],
    )?;

    Ok(canonical_root)
}

pub fn canonical_root_trace(tx: &Connection, trace_id: &str) -> Result<String> {
    let mut current = trace_id.to_string();
    let mut visited = HashSet::new();
    visited.insert(current.clone());

    loop {
        let next: Option<String> = tx
            .query_row(
                "SELECT stitched_into_trace_id FROM traces WHERE trace_id = ?1",
                params![current],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        match next {
            Some(parent_tid) if !parent_tid.is_empty() && visited.insert(parent_tid.clone()) => {
                current = parent_tid;
            }
            _ => return Ok(current),
        }
    }
}

fn would_create_cycle(
    tx: &Connection,
    orphan_trace_id: &str,
    candidate_parent_trace_id: &str,
) -> Result<bool> {
    if orphan_trace_id == candidate_parent_trace_id {
        return Ok(true);
    }
    let root = canonical_root_trace(tx, candidate_parent_trace_id)?;
    Ok(root == orphan_trace_id)
}

fn load_span_row(tx: &Connection, trace_id: &str, span_id: &str) -> Result<Option<SpanRow>> {
    let mut stmt = tx.prepare_cached(
        "SELECT trace_id, span_id, name, service_name, span_kind,
                start_time_ns, end_time_ns, duration_ms,
                conversation_id, session_id, parent_session_id,
                process_pid, process_parent_pid,
                stitched_parent_trace_id, stitched_parent_span_id, stitch_confidence
         FROM spans
         WHERE trace_id = ?1 AND span_id = ?2",
    )?;
    let mut rows = stmt.query(params![trace_id, span_id])?;
    if let Some(row) = rows.next()? {
        Ok(Some(row_to_span_row(row)?))
    } else {
        Ok(None)
    }
}

fn find_candidate_parents_for_orphan(
    tx: &Connection,
    orphan: &SpanRow,
    config: &StitchConfig,
) -> Result<Vec<SpanRow>> {
    let start_upper = orphan.start_time_ns.saturating_add(config.jitter_ns);
    let end_lower = orphan.start_time_ns;
    let mut stmt = tx.prepare_cached(
        "SELECT trace_id, span_id, name, service_name, span_kind,
                start_time_ns, end_time_ns, duration_ms,
                conversation_id, session_id, parent_session_id,
                process_pid, process_parent_pid,
                stitched_parent_trace_id, stitched_parent_span_id, stitch_confidence
         FROM spans
         WHERE trace_id != ?1
           AND span_kind IN ('tool_call', 'mcp_call', 'agent')
           AND start_time_ns > 0
           AND start_time_ns <= ?2
           AND end_time_ns > ?3",
    )?;
    let rows = stmt.query_map(
        params![orphan.trace_id, start_upper, end_lower],
        row_to_span_row,
    )?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn find_candidate_orphans_for_parent(
    tx: &Connection,
    parent: &SpanRow,
    config: &StitchConfig,
) -> Result<Vec<SpanRow>> {
    if parent.start_time_ns <= 0 || parent.end_time_ns <= 0 {
        return Ok(Vec::new());
    }
    let start_lower = parent.start_time_ns.saturating_sub(config.jitter_ns);
    let start_upper = parent.end_time_ns;
    let mut stmt = tx.prepare_cached(
        "SELECT trace_id, span_id, name, service_name, span_kind,
                start_time_ns, end_time_ns, duration_ms,
                conversation_id, session_id, parent_session_id,
                process_pid, process_parent_pid,
                stitched_parent_trace_id, stitched_parent_span_id, stitch_confidence
         FROM spans
         WHERE trace_id != ?1
           AND parent_span_id = ''
           AND start_time_ns >= ?2
           AND start_time_ns < ?3",
    )?;
    let rows = stmt.query_map(
        params![parent.trace_id, start_lower, start_upper],
        row_to_span_row,
    )?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn row_to_span_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SpanRow> {
    let kind_str: String = row.get(4)?;
    Ok(SpanRow {
        trace_id: row.get(0)?,
        span_id: row.get(1)?,
        name: row.get(2)?,
        service_name: row.get(3)?,
        span_kind: SpanKind::from_str_lossy(&kind_str),
        start_time_ns: row.get(5)?,
        end_time_ns: row.get(6)?,
        duration_ms: row.get(7)?,
        conversation_id: row.get(8)?,
        session_id: row.get(9)?,
        parent_session_id: row.get(10)?,
        process_pid: row.get(11)?,
        process_parent_pid: row.get(12)?,
        stitched_parent_trace_id: row.get(13)?,
        stitched_parent_span_id: row.get(14)?,
        stitch_confidence: row.get(15)?,
    })
}
