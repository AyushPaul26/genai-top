use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};

use crate::tui::state::AppState;
use crate::tui::theme::{
    ACCENT, ERROR, FG_MUTED, FG_PRIMARY, LIVE, SAVINGS, format_duration, format_pct, format_tokens,
    format_usd, header_cell_style,
};

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(5), Constraint::Min(1)])
        .split(area);

    render_kpi_cards(frame, vert[0], state);

    let tables = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(vert[1]);

    render_models_table(frame, tables[0], state);
    render_tools_table(frame, tables[1], state);
}

fn render_kpi_cards(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let s = &state.summary;
    let cards = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(25),
            Constraint::Percentage(25),
            Constraint::Percentage(25),
            Constraint::Percentage(25),
        ])
        .split(area);

    let spend_sub = if s.has_unpriced_models {
        "incl. unpriced spans (~)".to_string()
    } else {
        format!("{} traces", s.trace_count)
    };
    render_card(
        frame,
        cards[0],
        "Total Spend",
        &format_usd(s.total_cost_usd),
        &spend_sub,
        Color::Yellow,
    );

    render_card(
        frame,
        cards[1],
        "Cache Savings",
        &format_usd(s.cache_savings_usd),
        &format!("Hit ratio: {}", format_pct(s.cache_hit_ratio)),
        SAVINGS,
    );

    render_card(
        frame,
        cards[2],
        "Tokens / Turns",
        &format_tokens(s.total_tokens),
        &format!(
            "{} turns │ {} in / {} out",
            s.llm_turns,
            format_tokens(s.input_tokens),
            format_tokens(s.output_tokens)
        ),
        ACCENT,
    );

    let err_color = if s.error_count > 0 { ERROR } else { LIVE };
    let err_rate = if s.span_count > 0 {
        (s.error_count as f64 / s.span_count as f64) * 100.0
    } else {
        0.0
    };
    render_card(
        frame,
        cards[3],
        "Errors & Spans",
        &format!("{} ({:.1}%)", s.error_count, err_rate),
        &format!(
            "{} spans │ {} tools/MCP",
            s.span_count,
            s.tool_calls + s.mcp_calls
        ),
        err_color,
    );
}

fn render_card(frame: &mut Frame<'_>, area: Rect, title: &str, big: &str, sub: &str, color: Color) {
    let p = Paragraph::new(vec![
        Line::from(Span::styled(
            big.to_string(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(sub.to_string(), Style::default().fg(FG_MUTED))),
    ])
    .block(
        Block::default()
            .title(format!(" {title} "))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(FG_MUTED)),
    );
    frame.render_widget(p, area);
}

fn render_models_table(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let header = Row::new(vec![
        Cell::from("Model"),
        Cell::from("Provider"),
        Cell::from("Calls"),
        Cell::from("Tokens"),
        Cell::from("Cache%"),
        Cell::from("Spend"),
        Cell::from("p50"),
        Cell::from("p95"),
        Cell::from("Err%"),
    ])
    .style(header_cell_style());

    let rows: Vec<Row<'_>> = state
        .summary
        .models
        .iter()
        .skip(state.summary_scroll)
        .map(|m| {
            let err_str = format!("{:.0}%", m.error_rate() * 100.0);
            Row::new(vec![
                Cell::from(m.model.clone()).style(Style::default().fg(FG_PRIMARY)),
                Cell::from(m.provider.clone()).style(Style::default().fg(FG_MUTED)),
                Cell::from(m.calls.to_string()),
                Cell::from(format_tokens(m.total_tokens)),
                Cell::from(format_pct(m.cache_hit_ratio)),
                Cell::from(format_usd(m.total_cost_usd)).style(Style::default().fg(Color::Yellow)),
                Cell::from(format_duration(m.p50_ms)),
                Cell::from(format_duration(m.p95_ms)),
                Cell::from(err_str).style(if m.error_count > 0 {
                    Style::default().fg(ERROR)
                } else {
                    Style::default().fg(FG_MUTED)
                }),
            ])
        })
        .collect();

    let widths = [
        Constraint::Percentage(26),
        Constraint::Percentage(14),
        Constraint::Length(6),
        Constraint::Length(8),
        Constraint::Length(7),
        Constraint::Length(9),
        Constraint::Length(7),
        Constraint::Length(7),
        Constraint::Length(5),
    ];

    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .title(format!(" By Model ({}) ", state.summary.models.len()))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(FG_MUTED)),
    );
    frame.render_widget(table, area);
}

fn render_tools_table(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let header = Row::new(vec![
        Cell::from("Tool / Method"),
        Cell::from("Kind"),
        Cell::from("Calls"),
        Cell::from("p50"),
        Cell::from("p95"),
        Cell::from("Err%"),
    ])
    .style(header_cell_style());

    let rows: Vec<Row<'_>> = state
        .summary
        .tools
        .iter()
        .skip(state.summary_scroll)
        .map(|t| {
            let err_str = format!("{:.0}%", t.error_rate() * 100.0);
            Row::new(vec![
                Cell::from(t.name.clone()).style(Style::default().fg(FG_PRIMARY)),
                Cell::from(t.kind.badge()).style(Style::default().fg(ACCENT)),
                Cell::from(t.calls.to_string()),
                Cell::from(format_duration(t.p50_ms)),
                Cell::from(format_duration(t.p95_ms)),
                Cell::from(err_str).style(if t.error_count > 0 {
                    Style::default().fg(ERROR)
                } else {
                    Style::default().fg(FG_MUTED)
                }),
            ])
        })
        .collect();

    let widths = [
        Constraint::Percentage(44),
        Constraint::Length(5),
        Constraint::Length(6),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(5),
    ];

    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .title(format!(" By Tool / MCP ({}) ", state.summary.tools.len()))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(FG_MUTED)),
    );
    frame.render_widget(table, area);
}
