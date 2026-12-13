use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState};

use crate::tui::state::AppState;
use crate::tui::theme::{
    ACCENT, ERROR, FG_MUTED, FG_PRIMARY, LIVE, STITCH, format_duration, format_pct, format_tokens,
    format_usd, header_cell_style, selected_style, truncate_str,
};

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let show_search = state.filter_mode || !state.filter_text.is_empty();
    let (search_area, table_area) = if show_search && area.height >= 4 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(1)])
            .split(area);
        (Some(chunks[0]), chunks[1])
    } else {
        (None, area)
    };

    if let Some(sa) = search_area {
        let title = if state.filter_mode {
            " Filter (typing...) "
        } else {
            " Active Filter (press / to edit) "
        };
        let border_color = if state.filter_mode { ACCENT } else { FG_MUTED };
        let input = Paragraph::new(format!("/{}", state.filter_text))
            .style(Style::default().fg(FG_PRIMARY))
            .block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(border_color)),
            );
        frame.render_widget(input, sa);
    }

    if state.traces.is_empty() {
        let empty = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                "No traces recorded yet.",
                Style::default().fg(FG_MUTED).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "Send OTLP spans to :4318/v1/traces (HTTP) or :4317 (gRPC), or run `genai-top demo`.",
                Style::default().fg(FG_MUTED),
            )),
        ])
        .block(
            Block::default()
                .title(" Traces ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(FG_MUTED)),
        );
        frame.render_widget(empty, table_area);
        return;
    }

    let header = Row::new(vec![
        Cell::from("Trace ID"),
        Cell::from("Agent / Service"),
        Cell::from("Model(s)"),
        Cell::from("Turns"),
        Cell::from("Tools"),
        Cell::from("Tokens"),
        Cell::from("Cache%"),
        Cell::from("Cost ($)"),
        Cell::from("Duration"),
        Cell::from("Status"),
    ])
    .style(header_cell_style())
    .height(1);

    let rows: Vec<Row<'_>> = state
        .traces
        .iter()
        .map(|t| {
            let short_id = truncate_str(&t.trace_id, 8);
            let base_label = if !t.root_name.is_empty() && !t.service_name.is_empty() {
                format!("{} / {}", t.service_name, t.root_name)
            } else if !t.root_name.is_empty() {
                t.root_name.clone()
            } else {
                t.service_name.clone()
            };
            let label = if !state.raw_mode && t.stitched_child_count > 0 {
                format!("⚡+{} {base_label}", t.stitched_child_count)
            } else {
                base_label
            };
            let models = if t.models.is_empty() {
                "-".to_string()
            } else {
                t.models.join(",")
            };
            let tools_total = t.tool_calls.saturating_add(t.mcp_calls);
            let cost_str = if t.has_unpriced_models {
                format!("~{}", format_usd(t.total_cost_usd))
            } else {
                format_usd(t.total_cost_usd)
            };
            let status_cell = if t.error_count > 0 {
                Cell::from(format!("ERR({})", t.error_count))
                    .style(Style::default().fg(ERROR).add_modifier(Modifier::BOLD))
            } else {
                Cell::from("OK").style(Style::default().fg(LIVE))
            };

            let agent_style = if !state.raw_mode && t.stitched_child_count > 0 {
                Style::default().fg(STITCH)
            } else {
                Style::default().fg(FG_PRIMARY)
            };

            Row::new(vec![
                Cell::from(short_id).style(Style::default().fg(ACCENT)),
                Cell::from(label).style(agent_style),
                Cell::from(models).style(Style::default().fg(FG_PRIMARY)),
                Cell::from(t.llm_turns.to_string()),
                Cell::from(tools_total.to_string()),
                Cell::from(format_tokens(t.total_tokens)),
                Cell::from(format_pct(t.cache_hit_ratio)),
                Cell::from(cost_str).style(Style::default().fg(Color::Yellow)),
                Cell::from(format_duration(t.duration_ms)),
                status_cell,
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(8),
        Constraint::Fill(3),
        Constraint::Fill(2),
        Constraint::Length(5),
        Constraint::Length(5),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(8),
        Constraint::Length(6),
        Constraint::Length(6),
    ];

    let title = format!(" Traces ({}) — {} ", state.traces.len(), state.sort.label());
    let table = Table::new(rows, widths)
        .header(header)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(FG_MUTED)),
        )
        .row_highlight_style(selected_style());

    let mut table_state = TableState::default();
    table_state.select(Some(state.selected_trace_idx));
    frame.render_stateful_widget(table, table_area, &mut table_state);
}
