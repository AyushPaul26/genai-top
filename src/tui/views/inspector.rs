use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::model::{Message, MessagePart, NormalizedSpan};
use crate::tui::state::{AppState, InspectorSubTab};
use crate::tui::theme::{
    ACCENT, ERROR, FG_MUTED, FG_PRIMARY, LIVE, SAVINGS, STITCH, format_duration, format_pct,
    format_usd, span_kind_color,
};

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(area);

    render_subtab_bar(frame, chunks[0], state);

    let Some(ref span) = state.inspected_span else {
        let p = Paragraph::new("No span selected. Choose a span in [2] Waterfall and press Enter.")
            .style(Style::default().fg(FG_MUTED))
            .block(
                Block::default()
                    .title(" Inspector ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(FG_MUTED)),
            );
        frame.render_widget(p, chunks[1]);
        return;
    };

    // Amendment 6: Unified Vec<Line<'static>> scroll renderer across all 4 sub-tabs.
    let lines: Vec<Line<'static>> = match state.inspector_tab {
        InspectorSubTab::Conversation => build_conversation_lines(span, state.show_thinking),
        InspectorSubTab::ToolIo => build_tool_io_lines(span),
        InspectorSubTab::CostUsage => build_cost_lines(span),
        InspectorSubTab::RawAttrs => build_raw_attrs_lines(span),
    };

    let visible_height = chunks[1].height.saturating_sub(2) as usize;
    let max_scroll = lines.len().saturating_sub(visible_height);
    let scroll = state.inspector_scroll.min(max_scroll) as u16;

    let title = format!(
        " [{}] {} — {} (line {}/{}) ",
        span.span_kind.badge(),
        span.name,
        format_duration(span.duration_ms),
        (scroll as usize + 1).min(lines.len().max(1)),
        lines.len().max(1),
    );

    let p = Paragraph::new(lines)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(
                    Style::default().fg(span_kind_color(span.span_kind, span.is_error())),
                ),
        )
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0));

    frame.render_widget(p, chunks[1]);
}

fn render_subtab_bar(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let tab = |label: &'static str, st: InspectorSubTab| -> Span<'static> {
        if state.inspector_tab == st {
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

    let line = Line::from(vec![
        tab("[a] Conversation", InspectorSubTab::Conversation),
        Span::raw(" "),
        tab("[b] Tool I/O", InspectorSubTab::ToolIo),
        Span::raw(" "),
        tab("[c] Cost & Usage", InspectorSubTab::CostUsage),
        Span::raw(" "),
        tab("[d] Raw Attributes & Events", InspectorSubTab::RawAttrs),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn build_conversation_lines(span: &NormalizedSpan, show_thinking: bool) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let input_msgs = span.input_messages();
    let output_msgs = span.output_messages();

    if input_msgs.is_empty() && output_msgs.is_empty() {
        lines.push(Line::from(Span::styled(
            "No conversation messages recorded on this span.",
            Style::default().fg(FG_MUTED),
        )));
        if let Some(ref model) = span.effective_model {
            lines.push(Line::from(format!("Model: {model}")));
        }
        return lines;
    }

    if !input_msgs.is_empty() {
        lines.push(section_header("── Input Messages ──"));
        for msg in &input_msgs {
            push_message_lines(msg, show_thinking, &mut lines);
        }
    }

    if !output_msgs.is_empty() {
        lines.push(section_header("── Output Messages ──"));
        for msg in &output_msgs {
            push_message_lines(msg, show_thinking, &mut lines);
        }
    }

    lines
}

fn push_message_lines(msg: &Message, show_thinking: bool, out: &mut Vec<Line<'static>>) {
    let role_color = match msg.role.as_str() {
        "system" => Color::Magenta,
        "user" => Color::Cyan,
        "assistant" => Color::Green,
        "tool" => Color::Yellow,
        _ => FG_PRIMARY,
    };
    out.push(Line::from(Span::styled(
        format!("▌ {}", msg.role.to_ascii_uppercase()),
        Style::default().fg(role_color).add_modifier(Modifier::BOLD),
    )));

    for part in &msg.parts {
        match part {
            MessagePart::Text { text } => {
                for l in text.lines() {
                    out.push(Line::from(vec![
                        Span::styled("│ ", Style::default().fg(role_color)),
                        Span::styled(l.to_string(), Style::default().fg(FG_PRIMARY)),
                    ]));
                }
            }
            MessagePart::Thinking { text } => {
                if show_thinking {
                    out.push(Line::from(Span::styled(
                        "│ 💭 Thinking (press 't' to collapse):",
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    )));
                    for l in text.lines() {
                        out.push(Line::from(Span::styled(
                            format!("│   {l}"),
                            Style::default().fg(FG_MUTED).add_modifier(Modifier::ITALIC),
                        )));
                    }
                } else {
                    out.push(Line::from(Span::styled(
                        format!(
                            "│ 💭 [Thinking collapsed — {} chars; press 't' to expand]",
                            text.len()
                        ),
                        Style::default().fg(FG_MUTED),
                    )));
                }
            }
            MessagePart::ToolCall {
                id,
                name,
                arguments,
            } => {
                let id_tag = id.as_deref().map(|i| format!(" ({i})")).unwrap_or_default();
                out.push(Line::from(Span::styled(
                    format!("│ ⚙ Tool Call: {name}{id_tag}"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )));
                if let Some(args) = arguments {
                    for l in pretty_json_lines(args) {
                        out.push(Line::from(Span::styled(
                            format!("│   {l}"),
                            Style::default().fg(FG_MUTED),
                        )));
                    }
                }
            }
            MessagePart::ToolResult {
                id,
                name,
                content,
                is_error,
            } => {
                let color = if *is_error { ERROR } else { Color::Yellow };
                let label = format!(
                    "│ ↳ Tool Result{}{}",
                    name.as_deref().map(|n| format!(" {n}")).unwrap_or_default(),
                    id.as_deref().map(|i| format!(" ({i})")).unwrap_or_default(),
                );
                out.push(Line::from(Span::styled(
                    label,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                )));
                for l in content.lines() {
                    out.push(Line::from(Span::styled(
                        format!("│   {l}"),
                        Style::default().fg(FG_PRIMARY),
                    )));
                }
            }
        }
    }
    out.push(Line::from(""));
}

fn build_tool_io_lines(span: &NormalizedSpan) -> Vec<Line<'static>> {
    let mut lines = vec![
        kv_line("Tool Name", span.tool_name.as_deref().unwrap_or("-")),
        kv_line("Tool Call ID", span.tool_call_id.as_deref().unwrap_or("-")),
        kv_line("MCP Method", span.mcp_method.as_deref().unwrap_or("-")),
        kv_line("Status", if span.is_error() { "ERROR" } else { "OK" }),
    ];
    if !span.status_message.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("Status Message: {}", span.status_message),
            Style::default().fg(ERROR),
        )));
    }

    lines.push(Line::from(""));
    lines.push(section_header("── Arguments ──"));
    match span.tool_arguments_json.as_deref() {
        Some(raw) => {
            for l in pretty_json_lines(raw) {
                lines.push(Line::from(Span::styled(l, Style::default().fg(FG_PRIMARY))));
            }
        }
        None => lines.push(Line::from(Span::styled(
            "(none)",
            Style::default().fg(FG_MUTED),
        ))),
    }

    lines.push(Line::from(""));
    lines.push(section_header("── Result ──"));
    match span.tool_result_json.as_deref() {
        Some(raw) => {
            for l in pretty_json_lines(raw) {
                lines.push(Line::from(Span::styled(l, Style::default().fg(FG_PRIMARY))));
            }
        }
        None => lines.push(Line::from(Span::styled(
            "(none)",
            Style::default().fg(FG_MUTED),
        ))),
    }

    lines
}

fn build_cost_lines(span: &NormalizedSpan) -> Vec<Line<'static>> {
    let c = &span.cost;
    let mut lines = vec![
        section_header("── Token Usage & Cost Breakdown ──"),
        kv_line("Price Status", c.price_status.as_str()),
        kv_line(
            "Matched Provider / Model",
            &format!(
                "{} / {}",
                c.matched_price_provider
                    .as_deref()
                    .or(span.provider.as_deref())
                    .unwrap_or("-"),
                c.matched_price_model
                    .as_deref()
                    .or(span.effective_model.as_deref())
                    .unwrap_or("-"),
            ),
        ),
        Line::from(""),
        kv_line(
            "Base (Uncached) Input",
            &format!(
                "{} tokens  ({})",
                span.uncached_input_tokens,
                format_usd(c.base_input_cost_usd)
            ),
        ),
        kv_line(
            "Cache Read Input",
            &format!(
                "{} tokens  ({})",
                span.cache_read_tokens,
                format_usd(c.cache_read_cost_usd)
            ),
        ),
        kv_line(
            "Cache Write Input",
            &format!(
                "{} tokens  ({})",
                span.cache_write_tokens,
                format_usd(c.cache_write_cost_usd)
            ),
        ),
        kv_line("Total Input", &format!("{} tokens", span.input_tokens)),
        kv_line(
            "Output (incl. Reasoning)",
            &format!(
                "{} tokens (reasoning: {})  ({})",
                span.output_tokens,
                span.reasoning_tokens,
                format_usd(c.output_cost_usd)
            ),
        ),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                "Total USD:          ",
                Style::default().fg(FG_MUTED).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format_usd(c.total_cost_usd),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "Cache Savings USD:  ",
                Style::default().fg(FG_MUTED).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format_usd(c.cache_savings_usd),
                Style::default().fg(SAVINGS).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "Cache Hit Ratio:    ",
                Style::default().fg(FG_MUTED).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format_pct(span.cache_hit_ratio()),
                Style::default().fg(LIVE).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(""),
        section_header("── Stitch Provenance (Non-Destructive) ──"),
        kv_line("Raw trace_id", &span.trace_id),
        kv_line("Raw span_id", &span.span_id),
        kv_line(
            "Raw parent_span_id",
            if span.parent_span_id.is_empty() {
                "(empty root)"
            } else {
                &span.parent_span_id
            },
        ),
    ];

    if let Some(ref st_trace) = span.stitched_parent_trace_id {
        lines.push(Line::from(Span::styled(
            format!(
                "⚡ Stitched Parent:  trace={} span={}",
                st_trace,
                span.stitched_parent_span_id.as_deref().unwrap_or("-")
            ),
            Style::default().fg(STITCH).add_modifier(Modifier::BOLD),
        )));
        lines.push(kv_line(
            "Stitch Reason",
            span.stitch_reason.as_deref().unwrap_or("-"),
        ));
        lines.push(kv_line(
            "Stitch Confidence",
            &span
                .stitch_confidence
                .map(|v| format!("{:.2}", v))
                .unwrap_or_else(|| "-".to_string()),
        ));
    } else {
        lines.push(kv_line("Stitch Link", "(none — native span)"));
    }

    lines
}

fn build_raw_attrs_lines(span: &NormalizedSpan) -> Vec<Line<'static>> {
    let mut lines = Vec::new();

    for (scope_key, title) in [
        ("resource", "── Resource Attributes ──"),
        ("scope", "── Scope Attributes ──"),
        ("span", "── Span Attributes ──"),
    ] {
        let group: Vec<_> = span
            .attributes
            .iter()
            .filter(|a| a.scope == scope_key)
            .collect();
        lines.push(section_header(title));
        if group.is_empty() {
            lines.push(Line::from(Span::styled(
                "  (none)",
                Style::default().fg(FG_MUTED),
            )));
        } else {
            for a in group {
                lines.push(Line::from(vec![
                    Span::styled(format!("  {} ", a.key), Style::default().fg(ACCENT)),
                    Span::styled(
                        format!("[{}]: ", a.value_type),
                        Style::default().fg(FG_MUTED),
                    ),
                    Span::styled(a.value_text.clone(), Style::default().fg(FG_PRIMARY)),
                ]));
            }
        }
        lines.push(Line::from(""));
    }

    lines.push(section_header("── Span Events ──"));
    if span.events.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (none)",
            Style::default().fg(FG_MUTED),
        )));
    } else {
        for ev in &span.events {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  #{} {} ", ev.seq, ev.name),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("(t={}ns)", ev.time_ns),
                    Style::default().fg(FG_MUTED),
                ),
            ]));
            if ev.attributes_json != "{}" {
                lines.push(Line::from(Span::styled(
                    format!("     {}", ev.attributes_json),
                    Style::default().fg(FG_PRIMARY),
                )));
            }
        }
    }

    lines
}

fn section_header(title: &'static str) -> Line<'static> {
    Line::from(Span::styled(
        title,
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    ))
}

fn kv_line(k: &str, v: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{k:<24}"), Style::default().fg(FG_MUTED)),
        Span::styled(v.to_string(), Style::default().fg(FG_PRIMARY)),
    ])
}

fn pretty_json_lines(raw: &str) -> Vec<String> {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw)
        && let Ok(pretty) = serde_json::to_string_pretty(&val)
    {
        return pretty.lines().map(str::to_string).collect();
    }
    raw.lines().map(str::to_string).collect()
}
