use ratatui::style::{Color, Modifier, Style};

use crate::model::SpanKind;

pub const BG_HEADER: Color = Color::Rgb(24, 28, 38);
pub const BG_SELECTED: Color = Color::Rgb(42, 54, 78);
pub const FG_PRIMARY: Color = Color::Rgb(230, 235, 245);
pub const FG_MUTED: Color = Color::Rgb(135, 145, 165);
pub const ACCENT: Color = Color::Cyan;
pub const LIVE: Color = Color::Green;
pub const PAUSED: Color = Color::Yellow;
pub const READONLY: Color = Color::Blue;
pub const ERROR: Color = Color::Red;
pub const STITCH: Color = Color::Magenta;
pub const SAVINGS: Color = Color::LightGreen;

pub fn span_kind_color(kind: SpanKind, is_error: bool) -> Color {
    if is_error {
        return ERROR;
    }
    match kind {
        SpanKind::Agent => Color::Cyan,
        SpanKind::LlmChat => Color::LightBlue,
        SpanKind::Embedding => Color::LightCyan,
        SpanKind::ToolCall => Color::Yellow,
        SpanKind::McpCall => Color::LightMagenta,
        SpanKind::Other => Color::Gray,
    }
}

pub fn selected_style() -> Style {
    Style::default()
        .bg(BG_SELECTED)
        .fg(FG_PRIMARY)
        .add_modifier(Modifier::BOLD)
}

pub fn header_cell_style() -> Style {
    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
}

pub fn format_usd(usd: f64) -> String {
    if usd == 0.0 {
        "$0.0000".to_string()
    } else if usd < 0.01 {
        format!("${usd:.5}")
    } else if usd < 1.0 {
        format!("${usd:.4}")
    } else {
        format!("${usd:.2}")
    }
}

pub fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn format_duration(ms: f64) -> String {
    if ms >= 60_000.0 {
        format!("{:.1}m", ms / 60_000.0)
    } else if ms >= 1_000.0 {
        format!("{:.2}s", ms / 1_000.0)
    } else {
        format!("{:.0}ms", ms)
    }
}

pub fn format_pct(ratio: Option<f64>) -> String {
    match ratio {
        Some(r) => format!("{:.0}%", (r * 100.0).clamp(0.0, 100.0)),
        None => "-".to_string(),
    }
}

pub fn truncate_str(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else if max_chars == 1 {
        "…".to_string()
    } else {
        let prefix: String = s.chars().take(max_chars - 1).collect();
        format!("{prefix}…")
    }
}
