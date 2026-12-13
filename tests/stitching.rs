use genai_top::model::{CostBreakdown, NormalizedSpan, PriceStatus, SpanKind, TraceQuery};
use genai_top::stitch::StitchConfig;
use genai_top::store::{Store, StoreConfig};

const BASE: i64 = 1_770_000_000_000_000_000;
const MS: i64 = 1_000_000;

#[allow(clippy::too_many_arguments)]
fn make_span(
    trace_id: &str,
    span_id: &str,
    parent_span_id: &str,
    name: &str,
    kind: SpanKind,
    start_ms: i64,
    end_ms: i64,
    service: &str,
    session_id: Option<&str>,
    conversation_id: Option<&str>,
    cost_usd: f64,
    tokens: u64,
) -> NormalizedSpan {
    NormalizedSpan {
        trace_id: trace_id.to_string(),
        span_id: span_id.to_string(),
        parent_span_id: parent_span_id.to_string(),
        name: name.to_string(),
        start_time_ns: BASE + start_ms * MS,
        end_time_ns: BASE + end_ms * MS,
        duration_ms: (end_ms - start_ms).max(0) as f64,
        service_name: service.to_string(),
        span_kind: kind,
        session_id: session_id.map(str::to_string),
        conversation_id: conversation_id.map(str::to_string),
        effective_model: (kind == SpanKind::LlmChat).then(|| "claude-sonnet-4-5".to_string()),
        input_tokens: tokens,
        uncached_input_tokens: tokens,
        cost: CostBreakdown {
            total_cost_usd: cost_usd,
            price_status: if cost_usd > 0.0 {
                PriceStatus::Priced
            } else {
                PriceStatus::NotApplicable
            },
            ..Default::default()
        },
        ingested_at_ns: BASE,
        ..Default::default()
    }
}

#[test]
fn forward_and_reverse_arrival_stitch_and_preserve_raw_columns() {
    // 1. Forward arrival: parent arrives before orphan child.
    let store_fwd = Store::open(StoreConfig::ephemeral()).unwrap();
    let parent_root = make_span(
        "aaaa0000000000000000000000000001",
        "1000000000000001",
        "",
        "invoke_agent main",
        SpanKind::Agent,
        0,
        5_000,
        "claude-code",
        Some("sess-1"),
        None,
        0.0,
        0,
    );
    let parent_tool = make_span(
        "aaaa0000000000000000000000000001",
        "1000000000000002",
        "1000000000000001",
        "execute_tool Agent",
        SpanKind::ToolCall,
        1_000,
        4_000,
        "claude-code",
        Some("sess-1"),
        None,
        0.0,
        0,
    );
    let orphan_root = make_span(
        "bbbb0000000000000000000000000002",
        "2000000000000001",
        "",
        "invoke_agent subagent",
        SpanKind::Agent,
        1_200,
        3_800,
        "claude-code",
        Some("sess-1"),
        None,
        0.0,
        0,
    );
    let orphan_llm = make_span(
        "bbbb0000000000000000000000000002",
        "2000000000000002",
        "2000000000000001",
        "chat claude-sonnet-4-5",
        SpanKind::LlmChat,
        1_300,
        2_500,
        "claude-code",
        Some("sess-1"),
        None,
        0.12,
        4_000,
    );

    store_fwd
        .ingest_blocking(vec![parent_root.clone(), parent_tool.clone()])
        .unwrap();
    store_fwd
        .ingest_blocking(vec![orphan_root.clone(), orphan_llm.clone()])
        .unwrap();

    let canonical = store_fwd.list_traces(&TraceQuery::default()).unwrap();
    assert_eq!(canonical.len(), 1);
    assert_eq!(canonical[0].trace_id, "aaaa0000000000000000000000000001");
    assert_eq!(canonical[0].stitched_child_count, 2);
    assert!((canonical[0].total_cost_usd - 0.12).abs() < 1e-9);

    // Verify non-destructive invariant: raw trace_id & parent_span_id untouched; attached to ToolCall (not outer Agent).
    let detail = store_fwd
        .get_span_detail("bbbb0000000000000000000000000002", "2000000000000001")
        .unwrap()
        .unwrap();
    assert_eq!(detail.trace_id, "bbbb0000000000000000000000000002");
    assert_eq!(detail.parent_span_id, "");
    assert_eq!(
        detail.stitched_parent_span_id.as_deref(),
        Some("1000000000000002")
    );
    assert_eq!(detail.stitch_reason.as_deref(), Some("session_id+window"));
    assert!((detail.stitch_confidence.unwrap() - 0.90).abs() < 1e-9);

    // 2. Reverse arrival: child finishes & arrives BEFORE parent!
    let store_rev = Store::open(StoreConfig::ephemeral()).unwrap();
    store_rev
        .ingest_blocking(vec![orphan_root, orphan_llm])
        .unwrap();
    // Before parent arrives, orphan is its own trace.
    assert_eq!(
        store_rev.list_traces(&TraceQuery::default()).unwrap().len(),
        1
    );
    // Parent arrives in later batch -> retroactively stitches!
    store_rev
        .ingest_blocking(vec![parent_root, parent_tool])
        .unwrap();

    let rev_traces = store_rev.list_traces(&TraceQuery::default()).unwrap();
    assert_eq!(rev_traces.len(), 1);
    assert_eq!(rev_traces[0].trace_id, "aaaa0000000000000000000000000001");
    assert_eq!(rev_traces[0].span_count, 4);
    assert!((rev_traces[0].total_cost_usd - 0.12).abs() < 1e-9);

    let rev_detail = store_rev
        .get_span_detail("bbbb0000000000000000000000000002", "2000000000000001")
        .unwrap()
        .unwrap();
    assert_eq!(
        rev_detail.stitched_parent_span_id.as_deref(),
        Some("1000000000000002")
    );
}

#[test]
fn three_level_nested_flattening_late_child_rollup_pruning_and_raw_non_double_count() {
    let mut cfg = StoreConfig::ephemeral();
    cfg.max_traces = 1; // Hysteresis threshold = 1 + 10 = 11 root traces
    let store = Store::open(cfg).unwrap();

    let ta = "0000000000000000000000000000000a";
    let tb = "0000000000000000000000000000000b";
    let tc = "0000000000000000000000000000000c";

    // Reverse multi-hop arrival: C arrives first, then B (stitched C->B), then A (flattens B & C -> A)!
    let c_root = make_span(
        tc,
        "c000000000000001",
        "",
        "subagent-C",
        SpanKind::Agent,
        2_000,
        3_000,
        "svc",
        Some("s-chain"),
        None,
        0.0,
        0,
    );
    let c_llm = make_span(
        tc,
        "c000000000000002",
        "c000000000000001",
        "chat C",
        SpanKind::LlmChat,
        2_100,
        2_900,
        "svc",
        Some("s-chain"),
        None,
        0.30,
        3_000,
    );
    let b_tool = make_span(
        tb,
        "b000000000000001",
        "",
        "execute_tool subagent-B",
        SpanKind::ToolCall,
        1_500,
        3_500,
        "svc",
        Some("s-chain"),
        None,
        0.0,
        0,
    );
    let a_tool = make_span(
        ta,
        "a000000000000001",
        "",
        "execute_tool root-A",
        SpanKind::ToolCall,
        1_000,
        4_000,
        "svc",
        Some("s-chain"),
        None,
        0.10,
        1_000,
    );

    store.ingest_blocking(vec![c_root, c_llm]).unwrap();
    store.ingest_blocking(vec![b_tool]).unwrap();
    store.ingest_blocking(vec![a_tool]).unwrap();

    // Verify flattened canonical root: only A appears in stitched view, containing all 4 spans.
    let stitched = store.list_traces(&TraceQuery::default()).unwrap();
    assert_eq!(stitched.len(), 1);
    assert_eq!(stitched[0].trace_id, ta);
    assert_eq!(stitched[0].span_count, 4);
    assert!((stitched[0].total_cost_usd - 0.40).abs() < 1e-9);

    // Late-arriving span in middle trace B -> must update A's stitched rollup!
    let b_late = make_span(
        tb,
        "b000000000000002",
        "b000000000000001",
        "chat B late",
        SpanKind::LlmChat,
        1_600,
        1_900,
        "svc",
        Some("s-chain"),
        None,
        0.25,
        2_000,
    );
    store.ingest_blocking(vec![b_late]).unwrap();

    let stitched2 = store.list_traces(&TraceQuery::default()).unwrap();
    assert_eq!(stitched2.len(), 1);
    assert_eq!(stitched2[0].span_count, 5);
    assert!((stitched2[0].total_cost_usd - 0.65).abs() < 1e-9);
    assert_eq!(stitched2[0].total_tokens, 6_000);

    // Raw mode non-double-counting check!
    let raw = store
        .list_traces(&TraceQuery {
            raw_mode: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(raw.len(), 3);
    let raw_cost_sum: f64 = raw.iter().map(|t| t.total_cost_usd).sum();
    let raw_tok_sum: u64 = raw.iter().map(|t| t.total_tokens).sum();
    let raw_span_sum: u64 = raw.iter().map(|t| t.span_count).sum();
    assert!((raw_cost_sum - 0.65).abs() < 1e-9);
    assert_eq!(raw_tok_sum, 6_000);
    assert_eq!(raw_span_sum, 5);

    let summary = store.get_summary_stats(false).unwrap();
    assert!((summary.total_cost_usd - 0.65).abs() < 1e-9);
    assert_eq!(summary.total_tokens, 6_000);
    assert_eq!(summary.trace_count, 1);

    // Pruning cascade: insert 12 newer independent root traces (> 1 + 10 threshold) -> prunes A AND cascades to B & C!
    let mut newer = Vec::new();
    for i in 1..=12u64 {
        newer.push(make_span(
            &format!("{:032x}", 0x5000 + i),
            &format!("{:016x}", 0x5000 + i),
            "",
            "independent",
            SpanKind::LlmChat,
            10_000 + (i as i64) * 1_000,
            10_500 + (i as i64) * 1_000,
            "other-svc",
            None,
            None,
            0.01,
            100,
        ));
    }
    store.ingest_blocking(newer).unwrap();

    // A, B, and C must ALL be gone (no dangling orphan rows in `traces` or `spans`)!
    assert!(store.get_trace_spans(ta, false).unwrap().is_empty());
    assert!(store.get_trace_spans(tb, true).unwrap().is_empty());
    assert!(store.get_trace_spans(tc, true).unwrap().is_empty());
    assert_eq!(store.list_traces(&TraceQuery::default()).unwrap().len(), 1);
}

#[test]
fn sequential_multi_turn_does_not_stitch_and_tier4_rejects_different_sessions() {
    let store = Store::open(StoreConfig::ephemeral()).unwrap();

    // Sequential multi-turn traces in the SAME session: turn 1 ends at 2000ms, turn 2 starts at 2000ms.
    let turn1 = make_span(
        "10000000000000000000000000000001",
        "1000000000000001",
        "",
        "invoke_agent turn-1",
        SpanKind::Agent,
        1_000,
        2_000,
        "claude-code",
        Some("same-session"),
        None,
        0.05,
        500,
    );
    let turn2 = make_span(
        "10000000000000000000000000000002",
        "1000000000000002",
        "",
        "invoke_agent turn-2",
        SpanKind::Agent,
        2_000, // starts at turn1.end -> NOT strictly overlapping!
        3_000,
        "claude-code",
        Some("same-session"),
        None,
        0.05,
        500,
    );
    store.ingest_blocking(vec![turn1, turn2]).unwrap();
    assert_eq!(store.list_traces(&TraceQuery::default()).unwrap().len(), 2);

    // Tier-4 different-session rejection: strictly contained in same service, subagent-like parent name,
    // BUT non-empty differing session_id -> MUST NOT stitch!
    let p_diff = make_span(
        "20000000000000000000000000000001",
        "2000000000000001",
        "",
        "execute_tool subagent_dispatch",
        SpanKind::ToolCall,
        5_000,
        9_000,
        "shared-svc",
        Some("session-alpha"),
        None,
        0.0,
        0,
    );
    let c_diff = make_span(
        "20000000000000000000000000000002",
        "2000000000000002",
        "",
        "invoke_agent child",
        SpanKind::Agent,
        5_500,
        8_500,
        "shared-svc",
        Some("session-beta"),
        None,
        0.02,
        200,
    );
    store.ingest_blocking(vec![p_diff, c_diff]).unwrap();
    assert_eq!(store.list_traces(&TraceQuery::default()).unwrap().len(), 4);
}

#[test]
fn ambiguity_guard_cycle_guard_and_no_stitch_flag() {
    // 1. Ambiguity guard: two identical parallel ToolCalls overlapping within 50ms -> do NOT stitch!
    let store = Store::open(StoreConfig::ephemeral()).unwrap();
    let p1 = make_span(
        "30000000000000000000000000000001",
        "3000000000000001",
        "",
        "execute_tool Agent",
        SpanKind::ToolCall,
        1_000,
        4_000, // 3000ms
        "svc",
        Some("ambig-sess"),
        None,
        0.0,
        0,
    );
    let p2 = make_span(
        "30000000000000000000000000000001",
        "3000000000000002",
        "",
        "execute_tool Agent",
        SpanKind::ToolCall,
        1_010,
        4_020, // 3010ms (within 50ms of p1!)
        "svc",
        Some("ambig-sess"),
        None,
        0.0,
        0,
    );
    let orphan = make_span(
        "30000000000000000000000000000002",
        "3000000000000003",
        "",
        "invoke_agent child",
        SpanKind::Agent,
        1_500,
        3_500,
        "svc",
        Some("ambig-sess"),
        None,
        0.01,
        100,
    );
    store.ingest_blocking(vec![p1, p2, orphan]).unwrap();
    assert_eq!(store.list_traces(&TraceQuery::default()).unwrap().len(), 2);

    // 2. Cycle guard: two mutually-overlapping Agent roots in different traces -> at most one direction stitches, never a cycle!
    let store_cyc = Store::open(StoreConfig::ephemeral()).unwrap();
    let x = make_span(
        "40000000000000000000000000000001",
        "4000000000000001",
        "",
        "invoke_agent X",
        SpanKind::Agent,
        1_000,
        5_000,
        "svc",
        Some("cyc-sess"),
        None,
        0.01,
        100,
    );
    let y = make_span(
        "40000000000000000000000000000002",
        "4000000000000002",
        "",
        "invoke_agent Y",
        SpanKind::Agent,
        1_050,
        4_900,
        "svc",
        Some("cyc-sess"),
        None,
        0.01,
        100,
    );
    store_cyc.ingest_blocking(vec![x, y]).unwrap();
    let cyc_traces = store_cyc.list_traces(&TraceQuery::default()).unwrap();
    assert_eq!(cyc_traces.len(), 1);
    assert_eq!(cyc_traces[0].span_count, 2);

    // 3. --no-stitch disables stitching completely.
    let mut no_stitch_cfg = StoreConfig::ephemeral();
    no_stitch_cfg.stitch = StitchConfig {
        enabled: false,
        ..Default::default()
    };
    let store_ns = Store::open(no_stitch_cfg).unwrap();
    let pa = make_span(
        "50000000000000000000000000000001",
        "5000000000000001",
        "",
        "execute_tool Agent",
        SpanKind::ToolCall,
        1_000,
        5_000,
        "svc",
        Some("s-ns"),
        None,
        0.0,
        0,
    );
    let ch = make_span(
        "50000000000000000000000000000002",
        "5000000000000002",
        "",
        "invoke_agent sub",
        SpanKind::Agent,
        1_500,
        4_000,
        "svc",
        Some("s-ns"),
        None,
        0.01,
        100,
    );
    store_ns.ingest_blocking(vec![pa, ch]).unwrap();
    assert_eq!(
        store_ns.list_traces(&TraceQuery::default()).unwrap().len(),
        2
    );
}
