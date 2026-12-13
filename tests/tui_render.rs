use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use genai_top::demo::generate_demo_spans;
use genai_top::pricing::PricingEngine;
use genai_top::store::{Store, StoreConfig};
use genai_top::tui::state::{ActiveTab, AppState, InspectorSubTab};
use genai_top::tui::views::render_app;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn renders_empty_db_at_120x40_and_80x24_without_panicking() {
    let store = Store::open(StoreConfig::ephemeral()).unwrap();
    let mut state = AppState::new(false, None, None);
    state.refresh_from_store(&store);

    for (w, h) in [(120, 40), (80, 24)] {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        for tab_key in [
            KeyCode::Char('1'),
            KeyCode::Char('2'),
            KeyCode::Char('3'),
            KeyCode::Char('4'),
        ] {
            state.handle_key(key(tab_key), &store);
            terminal.draw(|f| render_app(f, &state)).unwrap();
        }
    }
}

#[test]
fn renders_demo_db_all_views_and_drives_keybinding_state_machine() {
    let store = Store::open(StoreConfig::ephemeral()).unwrap();
    let pricing = PricingEngine::new();
    store
        .ingest_blocking(generate_demo_spans(&pricing))
        .unwrap();

    let mut state = AppState::new(
        false,
        Some("127.0.0.1:4318".parse().unwrap()),
        Some("127.0.0.1:4317".parse().unwrap()),
    );
    state.refresh_from_store(&store);

    // 3 canonical root traces (orphan subagent stitched into claude-code trace!)
    assert_eq!(state.traces.len(), 3);
    let stitched_total_spend = state.summary.total_cost_usd;

    for (w, h) in [(120, 40), (80, 24)] {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();

        // View 1: Traces list
        state.handle_key(key(KeyCode::Char('1')), &store);
        terminal.draw(|f| render_app(f, &state)).unwrap();
        let text1 = buffer_text(&terminal);
        assert!(text1.contains("genai-top"));
        assert!(text1.contains('$'));
        assert!(text1.contains('⚡'));
        assert!(text1.contains("claude-sonnet-4-5") || text1.contains("gpt-4o"));

        // Filter via '/' -> filter to "claude" -> Enter -> verify filtered -> '/' + Esc clears
        state.handle_key(key(KeyCode::Char('/')), &store);
        assert!(state.filter_mode);
        for c in "claude".chars() {
            state.handle_key(key(KeyCode::Char(c)), &store);
        }
        state.handle_key(key(KeyCode::Enter), &store);
        assert!(!state.filter_mode);
        assert_eq!(state.traces.len(), 1);
        assert!(state.traces[0].stitched_child_count > 0);

        // Sort cycle via 's'
        let prev_sort = state.sort;
        state.handle_key(key(KeyCode::Char('s')), &store);
        assert_ne!(state.sort, prev_sort);

        // Drill into Waterfall via Enter (on the claude-code stitched trace!)
        state.handle_key(key(KeyCode::Enter), &store);
        assert_eq!(state.active_tab, ActiveTab::Waterfall);
        terminal.draw(|f| render_app(f, &state)).unwrap();
        let text2 = buffer_text(&terminal);
        assert!(text2.contains("Waterfall"));
        assert!(text2.contains('⚡'));

        // Collapse ('h') and expand ('l') root node in Waterfall
        let full_rows = state.waterfall_rows.len();
        assert!(full_rows > 1);
        state.handle_key(key(KeyCode::Char('h')), &store);
        assert_eq!(state.waterfall_rows.len(), 1);
        state.handle_key(key(KeyCode::Char('l')), &store);
        assert_eq!(state.waterfall_rows.len(), full_rows);

        // Drill into Inspector via Enter and render all 4 sub-tabs (a, b, c, d)
        state.handle_key(key(KeyCode::Char('j')), &store); // move to first LLM span
        state.handle_key(key(KeyCode::Enter), &store);
        assert_eq!(state.active_tab, ActiveTab::Inspector);

        for (k, expected_tab, marker) in [
            (
                KeyCode::Char('a'),
                InspectorSubTab::Conversation,
                "Conversation",
            ),
            (KeyCode::Char('b'), InspectorSubTab::ToolIo, "Tool I/O"),
            (
                KeyCode::Char('c'),
                InspectorSubTab::CostUsage,
                "Cost & Usage",
            ),
            (
                KeyCode::Char('d'),
                InspectorSubTab::RawAttrs,
                "Raw Attributes",
            ),
        ] {
            state.handle_key(key(k), &store);
            assert_eq!(state.inspector_tab, expected_tab);
            terminal.draw(|f| render_app(f, &state)).unwrap();
            let text3 = buffer_text(&terminal);
            assert!(text3.contains(marker));
        }

        // Toggle thinking blocks ('t')
        let before_thinking = state.show_thinking;
        state.handle_key(key(KeyCode::Char('t')), &store);
        assert_ne!(state.show_thinking, before_thinking);

        // View 4: Summary
        state.handle_key(key(KeyCode::Char('4')), &store);
        assert_eq!(state.active_tab, ActiveTab::Summary);
        terminal.draw(|f| render_app(f, &state)).unwrap();
        let text4 = buffer_text(&terminal);
        assert!(text4.contains("Total Spend"));
        assert!(text4.contains("Cache Savings"));
        assert!(text4.contains("By Model"));
        assert!(text4.contains("By Tool"));

        // Clear filter before toggling raw mode 'S'
        state.handle_key(key(KeyCode::Char('1')), &store);
        state.handle_key(key(KeyCode::Char('/')), &store);
        state.handle_key(key(KeyCode::Esc), &store);
        assert_eq!(state.traces.len(), 3);

        // Toggle raw mode ('S'): now 4 raw traces, and total spend is IDENTICAL (zero double-counting!)
        state.handle_key(key(KeyCode::Char('S')), &store);
        assert!(state.raw_mode);
        assert_eq!(state.traces.len(), 4);
        assert!((state.summary.total_cost_usd - stitched_total_spend).abs() < 1e-10);
        // Toggle back to stitched mode
        state.handle_key(key(KeyCode::Char('S')), &store);
        assert!(!state.raw_mode);
        assert_eq!(state.traces.len(), 3);

        // Help modal ('?' open, Esc close)
        state.handle_key(key(KeyCode::Char('?')), &store);
        assert!(state.show_help);
        terminal.draw(|f| render_app(f, &state)).unwrap();
        assert!(buffer_text(&terminal).contains("Global Keybindings"));
        state.handle_key(key(KeyCode::Esc), &store);
        assert!(!state.show_help);
    }

    // Pause (' ') and quit ('q')
    state.handle_key(key(KeyCode::Char(' ')), &store);
    assert!(state.paused);
    state.handle_key(key(KeyCode::Char('q')), &store);
    assert!(state.should_quit);
}
