pub mod inspector;
pub mod summary;
pub mod traces;
pub mod waterfall;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::tui::state::{ActiveTab, AppState};
use crate::tui::theme::{
    ACCENT, BG_HEADER, ERROR, FG_MUTED, FG_PRIMARY, LIVE, PAUSED, READONLY, SAVINGS, STITCH,
    format_usd,
};

pub fn render_app(frame: &mut Frame<'_>, state: &AppState) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);

    render_header(frame, chunks[0], state);

    match state.active_tab {
        ActiveTab::Traces => traces::render(frame, chunks[1], state),
        ActiveTab::Waterfall => waterfall::render(frame, chunks[1], state),
        ActiveTab::Inspector => inspector::render(frame, chunks[1], state),
        ActiveTab::Summary => summary::render(frame, chunks[1], state),
    }

    render_footer(frame, chunks[2], state);

    if state.show_help {
        render_help_modal(frame, area);
    }
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let (pill_text, pill_color) = if state.read_only {
        ("○ READ-ONLY".to_string(), READONLY)
    } else if state.paused {
        ("◐ PAUSED".to_string(), PAUSED)
    } else {
        let mut ports = Vec::new();
        if let Some(g) = state.grpc_addr {
            ports.push(format!(":{}", g.port()));
        }
        if let Some(h) = state.http_addr {
            ports.push(format!(":{}", h.port()));
        }
        let suffix = if ports.is_empty() {
            String::new()
        } else {
            format!(" {}", ports.join("/"))
        };
        (format!("● LIVE{suffix}"), LIVE)
    };

    let mode_tag = if state.raw_mode { " [RAW]" } else { "" };

    let line1 = Line::from(vec![
        Span::styled(
            " genai-top ",
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            pill_text,
            Style::default().fg(pill_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            mode_tag,
            Style::default().fg(STITCH).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  │  "),
        Span::styled("Traces: ", Style::default().fg(FG_MUTED)),
        Span::styled(
            state.summary.trace_count.to_string(),
            Style::default().fg(FG_PRIMARY).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled("Spend: ", Style::default().fg(FG_MUTED)),
        Span::styled(
            format_usd(state.summary.total_cost_usd),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled("Saved: ", Style::default().fg(FG_MUTED)),
        Span::styled(
            format_usd(state.summary.cache_savings_usd),
            Style::default().fg(SAVINGS).add_modifier(Modifier::BOLD),
        ),
    ]);

    let tab_span = |label: &'static str, tab: ActiveTab| -> Span<'static> {
        if state.active_tab == tab {
            Span::styled(
                format!(" {label} "),
                Style::default()
                    .fg(Color::Black)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(format!(" {label} "), Style::default().fg(FG_MUTED))
        }
    };

    let mut line2_spans = vec![
        tab_span("[1] Traces", ActiveTab::Traces),
        Span::raw(" "),
        tab_span("[2] Waterfall", ActiveTab::Waterfall),
        Span::raw(" "),
        tab_span("[3] Inspector", ActiveTab::Inspector),
        Span::raw(" "),
        tab_span("[4] Summary", ActiveTab::Summary),
    ];

    if let Some(ref banner) = state.status_banner {
        line2_spans.push(Span::raw("  "));
        line2_spans.push(Span::styled(
            banner.clone(),
            Style::default().fg(ERROR).add_modifier(Modifier::BOLD),
        ));
    }

    let p = Paragraph::new(vec![line1, Line::from(line2_spans)])
        .style(Style::default().bg(BG_HEADER).fg(FG_PRIMARY));
    frame.render_widget(p, area);
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let hints = match state.active_tab {
        ActiveTab::Traces => {
            if state.filter_mode {
                "FILTER MODE: type to filter │ Enter: apply │ Esc: clear"
            } else {
                "j/k:move │ Enter:waterfall │ /:filter │ s:sort │ S:raw/stitch │ Space:pause │ ?:help │ q:quit"
            }
        }
        ActiveTab::Waterfall => {
            "j/k:move │ Enter:inspect │ h/l:collapse/expand │ e:next err │ S:raw/stitch │ Esc:back │ ?:help │ q:quit"
        }
        ActiveTab::Inspector => {
            "Tab/a-d:sub-tab │ j/k:scroll │ t:thinking │ Esc:waterfall │ S:raw/stitch │ ?:help │ q:quit"
        }
        ActiveTab::Summary => {
            "1-4:views │ j/k:scroll │ S:raw/stitch │ Space:pause │ ?:help │ q:quit"
        }
    };

    let right = format!(
        "Sort: {} │ Stitch: {}",
        state.sort.label(),
        if state.raw_mode { "RAW" } else { "ON" }
    );

    let line = Line::from(vec![
        Span::styled(format!(" {hints} "), Style::default().fg(FG_MUTED)),
        Span::styled(format!("  [{right}]"), Style::default().fg(ACCENT)),
    ]);
    let p = Paragraph::new(line).style(Style::default().bg(BG_HEADER));
    frame.render_widget(p, area);
}

fn render_help_modal(frame: &mut Frame<'_>, area: Rect) {
    let modal = centered_rect(72, 72, area);
    frame.render_widget(Clear, modal);

    let lines = vec![
        Line::from(Span::styled(
            "Global Keybindings",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from("  1 / 2 / 3 / 4     Switch view (Traces / Waterfall / Inspector / Summary)"),
        Line::from("  Space             Pause / resume live auto-refresh"),
        Line::from("  S                 Toggle stitched canonical vs. raw un-stitched view"),
        Line::from("  j/k or ↑/↓        Move selection or scroll line"),
        Line::from("  g/G or Home/End   Jump to top / bottom"),
        Line::from("  Ctrl-d/u, PgDn/Up Half-page scroll"),
        Line::from("  ?                 Toggle this help dialog"),
        Line::from("  q / Ctrl-C        Quit cleanly"),
        Line::from(""),
        Line::from(Span::styled(
            "Contextual Keybindings",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from("  /                 Traces: live substring search (Enter commit, Esc clear)"),
        Line::from(
            "  s                 Traces: cycle sort (Recent / Cost / Tokens / Duration / Errors)",
        ),
        Line::from("  Enter / Esc       Drill down (Traces → Waterfall → Inspector) / go back"),
        Line::from("  h/l or ←/→        Waterfall: collapse / expand tree node"),
        Line::from("  e                 Waterfall: jump to next error span"),
        Line::from("  Tab / a b c d     Inspector: switch sub-tab (Conversation/Tool/Cost/Raw)"),
        Line::from("  t                 Inspector: toggle thinking/reasoning blocks"),
    ];

    let block = Block::default()
        .title(" genai-top Help (press Esc or ? to close) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .style(Style::default().bg(Color::Rgb(18, 22, 30)).fg(FG_PRIMARY));

    let p = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false });
    frame.render_widget(p, modal);
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}
