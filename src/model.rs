use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SpanKind {
    Agent,
    LlmChat,
    Embedding,
    ToolCall,
    McpCall,
    #[default]
    Other,
}

impl SpanKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SpanKind::Agent => "agent",
            SpanKind::LlmChat => "llm_chat",
            SpanKind::Embedding => "embedding",
            SpanKind::ToolCall => "tool_call",
            SpanKind::McpCall => "mcp_call",
            SpanKind::Other => "other",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "agent" => SpanKind::Agent,
            "llm_chat" => SpanKind::LlmChat,
            "embedding" => SpanKind::Embedding,
            "tool_call" => SpanKind::ToolCall,
            "mcp_call" => SpanKind::McpCall,
            _ => SpanKind::Other,
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            SpanKind::Agent => "AGT",
            SpanKind::LlmChat => "LLM",
            SpanKind::Embedding => "EMB",
            SpanKind::ToolCall => "TOL",
            SpanKind::McpCall => "MCP",
            SpanKind::Other => "OTH",
        }
    }

    pub fn is_llm_billable(self) -> bool {
        matches!(self, SpanKind::LlmChat | SpanKind::Embedding)
    }

    pub fn is_stitch_parent_candidate(self) -> bool {
        matches!(
            self,
            SpanKind::ToolCall | SpanKind::McpCall | SpanKind::Agent
        )
    }

    pub fn stitch_parent_priority(self) -> u8 {
        match self {
            SpanKind::ToolCall => 3,
            SpanKind::McpCall => 2,
            SpanKind::Agent => 1,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PriceStatus {
    Priced,
    Unpriced,
    #[default]
    NotApplicable,
}

impl PriceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PriceStatus::Priced => "priced",
            PriceStatus::Unpriced => "unpriced",
            PriceStatus::NotApplicable => "not_applicable",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "priced" => PriceStatus::Priced,
            "unpriced" => PriceStatus::Unpriced,
            _ => PriceStatus::NotApplicable,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessagePart {
    Text {
        text: String,
    },
    Thinking {
        text: String,
    },
    ToolCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments: Option<String>,
    },
    ToolResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        content: String,
        #[serde(default)]
        is_error: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub parts: Vec<MessagePart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanEvent {
    pub seq: i64,
    pub time_ns: i64,
    pub name: String,
    pub attributes_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanAttribute {
    /// `'resource' | 'scope' | 'span'`
    pub scope: String,
    pub key: String,
    /// `'string' | 'int' | 'double' | 'bool' | 'json' | 'bytes'`
    pub value_type: String,
    pub value_text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CostBreakdown {
    pub base_input_cost_usd: f64,
    pub cache_read_cost_usd: f64,
    pub cache_write_cost_usd: f64,
    pub output_cost_usd: f64,
    pub total_cost_usd: f64,
    pub cache_savings_usd: f64,
    pub price_status: PriceStatus,
    pub matched_price_provider: Option<String>,
    pub matched_price_model: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NormalizedSpan {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: String,
    pub name: String,
    pub otel_kind: i32,
    pub status_code: i32,
    pub status_message: String,
    pub start_time_ns: i64,
    pub end_time_ns: i64,
    pub duration_ms: f64,
    pub service_name: String,
    pub scope_name: String,
    pub scope_version: String,

    // Normalized GenAI / OpenInference classification
    pub span_kind: SpanKind,
    pub operation_name: Option<String>,
    pub provider: Option<String>,
    pub request_model: Option<String>,
    pub response_model: Option<String>,
    pub effective_model: Option<String>,
    pub agent_name: Option<String>,
    pub tool_name: Option<String>,
    pub tool_call_id: Option<String>,
    pub mcp_method: Option<String>,
    pub conversation_id: Option<String>,
    pub session_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub process_pid: Option<String>,
    pub process_parent_pid: Option<String>,
    pub finish_reasons: Vec<String>,
    pub service_tier: Option<String>,
    pub processing_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_mode: Option<String>,

    // Normalized token usage (input_tokens = uncached_input_tokens + cache_read_tokens + cache_write_tokens)
    pub input_tokens: u64,
    pub uncached_input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cache_write_1h_tokens: u64,
    pub reasoning_tokens: u64,

    // Pricing (USD)
    pub cost: CostBreakdown,

    // Normalized Inspector payloads (JSON-encoded strings for persistence)
    pub input_messages_json: Option<String>,
    pub output_messages_json: Option<String>,
    pub tool_arguments_json: Option<String>,
    pub tool_result_json: Option<String>,

    // Non-destructive virtual stitching
    pub stitched_parent_trace_id: Option<String>,
    pub stitched_parent_span_id: Option<String>,
    pub stitch_reason: Option<String>,
    pub stitch_confidence: Option<f64>,

    pub ingested_at_ns: i64,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<SpanEvent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<SpanAttribute>,
}

impl NormalizedSpan {
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        compute_cache_hit_ratio(self.cache_read_tokens, self.input_tokens)
    }

    pub fn is_error(&self) -> bool {
        self.status_code == 2
    }

    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn input_messages(&self) -> Vec<Message> {
        self.input_messages_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default()
    }

    pub fn output_messages(&self) -> Vec<Message> {
        self.output_messages_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default()
    }
}

pub fn compute_cache_hit_ratio(cache_read_tokens: u64, input_tokens: u64) -> Option<f64> {
    if input_tokens > 0 {
        Some((cache_read_tokens as f64 / input_tokens as f64).clamp(0.0, 1.0))
    } else {
        None
    }
}

pub fn clamp_u64_to_i64(ns: u64) -> i64 {
    i64::try_from(ns).unwrap_or(i64::MAX)
}

pub fn compute_duration_ms(start_ns: i64, end_ns: i64) -> f64 {
    if start_ns > 0 && end_ns >= start_ns {
        (end_ns.saturating_sub(start_ns)) as f64 / 1_000_000.0
    } else {
        0.0
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TraceSummary {
    pub trace_id: String,
    pub root_span_id: Option<String>,
    pub service_name: String,
    pub root_name: String,
    pub root_kind: SpanKind,
    pub conversation_id: Option<String>,
    pub session_id: Option<String>,
    pub models: Vec<String>,
    pub start_time_ns: i64,
    pub end_time_ns: i64,
    pub duration_ms: f64,
    pub span_count: u64,
    pub llm_turns: u64,
    pub tool_calls: u64,
    pub mcp_calls: u64,
    pub error_count: u64,
    pub input_tokens: u64,
    pub uncached_input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub cache_hit_ratio: Option<f64>,
    pub total_cost_usd: f64,
    pub cache_savings_usd: f64,
    pub has_unpriced_models: bool,
    pub stitched_child_count: u64,
    pub stitched_into_trace_id: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TraceSort {
    #[default]
    Recent,
    Cost,
    Tokens,
    Duration,
    Errors,
}

impl TraceSort {
    pub fn next(self) -> Self {
        match self {
            TraceSort::Recent => TraceSort::Cost,
            TraceSort::Cost => TraceSort::Tokens,
            TraceSort::Tokens => TraceSort::Duration,
            TraceSort::Duration => TraceSort::Errors,
            TraceSort::Errors => TraceSort::Recent,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TraceSort::Recent => "Recent ↓",
            TraceSort::Cost => "Cost ↓",
            TraceSort::Tokens => "Tokens ↓",
            TraceSort::Duration => "Duration ↓",
            TraceSort::Errors => "Errors ↓",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TraceQuery {
    pub filter: String,
    pub sort: TraceSort,
    pub raw_mode: bool,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelStats {
    pub model: String,
    pub provider: String,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
    pub cache_hit_ratio: Option<f64>,
    pub total_cost_usd: f64,
    pub cache_savings_usd: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub error_count: u64,
}

impl ModelStats {
    pub fn error_rate(&self) -> f64 {
        if self.calls > 0 {
            self.error_count as f64 / self.calls as f64
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolStats {
    pub name: String,
    pub kind: SpanKind,
    pub calls: u64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub error_count: u64,
}

impl ToolStats {
    pub fn error_rate(&self) -> f64 {
        if self.calls > 0 {
            self.error_count as f64 / self.calls as f64
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SummaryStats {
    pub trace_count: u64,
    pub span_count: u64,
    pub llm_turns: u64,
    pub tool_calls: u64,
    pub mcp_calls: u64,
    pub error_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub cache_hit_ratio: Option<f64>,
    pub total_cost_usd: f64,
    pub cache_savings_usd: f64,
    pub max_trace_duration_ms: f64,
    pub has_unpriced_models: bool,
    pub models: Vec<ModelStats>,
    pub tools: Vec<ToolStats>,
}

/// Compute percentile (e.g. 0.50 or 0.95) on a sorted ascending slice of durations.
pub fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let idx = ((p.clamp(0.0, 1.0)) * (sorted.len() - 1) as f64).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}
