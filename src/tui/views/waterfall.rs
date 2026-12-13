use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState};

use crate::tui::state::AppState;
use crate::tui::theme::{
    ACCENT, FG_MUTED, FG_PRIMARY, STITCH, format_duration, format_pct, format_tokens, format_usd,
    header_cell_style, selected_style, span_kind_color, truncate_str,
};

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    if state.waterfall_rows.is_empty() {
        let p =
            Paragraph::new("Select a trace from [1] Traces and press Enter to view its waterfall.")
                .style(Style::default().fg(FG_MUTED))
                .block(
                    Block::default()
                        .title(" Waterfall ")
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(FG_MUTED)),
                );
        frame.render_widget(p, area);
        return;
    }

    let inner_w = area.width.saturating_sub(4) as usize;
    let bar_w = ((inner_w * 30) / 100).clamp(10, 48);
    let tree_w = ((inner_w * 46) / 100).max(16);

    let total_span_ns = state
        .trace_end_ns
        .saturating_sub(state.trace_start_ns)
        .max(1);

    let header = Row::new(vec![
        Cell::from("Span Tree"),
        Cell::from("Timeline"),
        Cell::from("Tokens │ Cache │ Cost │ Dur"),
    ])
    .style(header_cell_style())
    .height(1);

    let rows: Vec<Row<'_>> = state
        .waterfall_rows
        .iter()
        .map(|row| {
            let s = &row.span;
            let color = span_kind_color(s.span_kind, s.is_error());
            let indent = "  ".repeat(row.depth.min(8));
            let fold = if row.has_children {
                if row.is_collapsed { "▸ " } else { "▾ " }
            } else {
                "  "
            };
            let stitch_mark = if row.is_stitched_root { "⚡ " } else { "" };
            let badge = s.span_kind.badge();
            let display_name = if let Some(ref model) = s.effective_model {
                if s.name.contains(model) {
                    s.name.clone()
                } else {
                    format!("{} ({model})", s.name)
                }
            } else {
                s.name.clone()
            };

            let prefix_len =
                indent.len() + 2 + badge.len() + 3 + if row.is_stitched_root { 2 } else { 0 };
            let avail = tree_w.saturating_sub(prefix_len).max(4);
            let name_trunc = truncate_str(&display_name, avail);

            let mut tree_spans = vec![
                Span::raw(indent),
                Span::styled(fold, Style::default().fg(FG_MUTED)),
                Span::styled(
                    format!("[{badge}]"),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
            ];
            if row.is_stitched_root {
                tree_spans.push(Span::styled(
                    stitch_mark,
                    Style::default().fg(STITCH).add_modifier(Modifier::BOLD),
                ));
            }
            tree_spans.push(Span::styled(name_trunc, Style::default().fg(FG_PRIMARY)));

            // Timing bar mapped onto [trace_start_ns .. trace_end_ns].
            let rel_start = s.start_time_ns.saturating_sub(state.trace_start_ns).max(0);
            let rel_end = s
                .end_time_ns
                .saturating_sub(state.trace_start_ns)
                .max(rel_start);
            let start_col =
                ((rel_start as f64 / total_span_ns as f64) * bar_w as f64).floor() as usize;
            let end_col = ((rel_end as f64 / total_span_ns as f64) * bar_w as f64).ceil() as usize;
            let start_col = start_col.min(bar_w.saturating_sub(1));
            let bar_len = end_col
                .saturating_sub(start_col)
                .max(1)
                .min(bar_w - start_col);
            let pad_right = bar_w.saturating_sub(start_col + bar_len);
            let bar_line = Line::from(vec![
                Span::styled("·".repeat(start_col), Style::default().fg(Color::DarkGray)),
                Span::styled("█".repeat(bar_len), Style::default().fg(color)),
                Span::styled("·".repeat(pad_right), Style::default().fg(Color::DarkGray)),
            ]);

            let tok_str = if s.total_tokens() > 0 {
                format_tokens(s.total_tokens())
            } else {
                "-".to_string()
            };
            let cost_str = if s.cost.total_cost_usd > 0.0 {
                format_usd(s.cost.total_cost_usd)
            } else {
                "-".to_string()
            };
            let metrics = format!(
                "{:>6} │ {:>4} │ {:>8} │ {:>6}",
                tok_str,
                format_pct(s.cache_hit_ratio()),
                cost_str,
                format_duration(s.duration_ms),
            );

            Row::new(vec![
                Cell::from(Line::from(tree_spans)),
                Cell::from(bar_line),
                Cell::from(metrics).style(Style::default().fg(FG_PRIMARY)),
            ])
        })
        .collect();

    let trace_label = state
        .selected_trace_id
        .as_deref()
        .map(|s| &s[..s.len().min(12)])
        .unwrap_or("-");
    let title = format!(
        " Waterfall — trace {trace_label} ({} spans) ",
        state.waterfall_rows.len()
    );

    let widths = [
        Constraint::Percentage(46),
        Constraint::Percentage(30),
        Constraint::Percentage(24),
    ];

    let table = Table::new(rows, widths)
        .header(header)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT)),
        )
        .row_highlight_style(selected_style());

    let mut ts = TableState::default();
    ts.select(Some(state.selected_span_idx));
    frame.render_stateful_widget(table, area, &mut ts);
}
