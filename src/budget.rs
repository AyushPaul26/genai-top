use serde::Serialize;

use crate::error::{AppError, Result};
use crate::model::{SummaryStats, TraceSummary};
use crate::store::Store;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Human,
    Json,
    Markdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssertScope {
    Trace(String),
    Last,
    All,
}

#[derive(Debug, Clone, Default)]
pub struct BudgetRules {
    pub max_usd: Option<f64>,
    pub min_cache_hit: Option<f64>,
    pub max_tokens: Option<u64>,
    pub max_tool_calls: Option<u64>,
    pub max_duration_ms: Option<f64>,
    pub max_errors: Option<u64>,
    pub fail_on_unpriced: bool,
}

impl BudgetRules {
    pub fn has_any_rule(&self) -> bool {
        self.max_usd.is_some()
            || self.min_cache_hit.is_some()
            || self.max_tokens.is_some()
            || self.max_tool_calls.is_some()
            || self.max_duration_ms.is_some()
            || self.max_errors.is_some()
            || self.fail_on_unpriced
    }

    pub fn validate(&self) -> Result<()> {
        if !self.has_any_rule() {
            return Err(AppError::Usage(
                "at least one budget threshold flag must be provided (e.g. --max-usd, --min-cache-hit, --max-tokens)"
                    .into(),
            ));
        }
        if let Some(v) = self.max_usd
            && (!v.is_finite() || v < 0.0)
        {
            return Err(AppError::Usage(format!(
                "invalid --max-usd value '{v}': must be a finite non-negative number"
            )));
        }
        if let Some(v) = self.max_duration_ms
            && (!v.is_finite() || v < 0.0)
        {
            return Err(AppError::Usage(format!(
                "invalid --max-duration-ms value '{v}': must be a finite non-negative number"
            )));
        }
        if let Some(v) = self.min_cache_hit
            && (!v.is_finite() || !(0.0..=1.0).contains(&v))
        {
            return Err(AppError::Usage(format!(
                "invalid --min-cache-hit value '{v}': must be in 0.0..=1.0 (or 0%..=100%)"
            )));
        }
        Ok(())
    }
}

/// Parses a cache-hit ratio string: accepts either `0.0..=1.0` (e.g. `"0.5"`) or percentage `"0%..=100%"` (e.g. `"50%"`).
pub fn parse_cache_hit_ratio(raw: &str) -> Result<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::Usage("empty --min-cache-hit value".into()));
    }
    let ratio = if let Some(pct_str) = trimmed.strip_suffix('%') {
        let pct: f64 = pct_str.trim().parse().map_err(|_| {
            AppError::Usage(format!("invalid percentage '{raw}' for --min-cache-hit"))
        })?;
        if !pct.is_finite() || !(0.0..=100.0).contains(&pct) {
            return Err(AppError::Usage(format!(
                "invalid --min-cache-hit percentage '{raw}': must be within 0%..=100%"
            )));
        }
        pct / 100.0
    } else {
        let v: f64 = trimmed
            .parse()
            .map_err(|_| AppError::Usage(format!("invalid ratio '{raw}' for --min-cache-hit")))?;
        if !v.is_finite() || !(0.0..=1.0).contains(&v) {
            return Err(AppError::Usage(format!(
                "invalid --min-cache-hit ratio '{raw}': must be within 0.0..=1.0 (or append '%' for percentage)"
            )));
        }
        v
    };
    Ok(ratio)
}

#[derive(Debug, Clone, Serialize)]
pub struct BudgetMetrics {
    pub trace_count: u64,
    pub total_cost_usd: f64,
    pub cache_savings_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
    pub cache_hit_ratio: Option<f64>,
    pub tool_and_mcp_calls: u64,
    pub duration_ms: f64,
    pub error_count: u64,
    pub has_unpriced_models: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleEvaluation {
    pub rule: String,
    pub threshold: String,
    pub actual: String,
    pub passed: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BudgetReport {
    pub scope: String,
    pub passed: bool,
    pub metrics: BudgetMetrics,
    pub checks: Vec<RuleEvaluation>,
}

pub fn evaluate_store(
    store: &Store,
    scope: &AssertScope,
    rules: &BudgetRules,
    raw_mode: bool,
) -> Result<BudgetReport> {
    rules.validate()?;

    let (scope_label, metrics) = match scope {
        AssertScope::Trace(prefix) => {
            let tid = store.resolve_trace_id(prefix, raw_mode)?;
            let trace = store
                .get_trace_summary(&tid, raw_mode)?
                .ok_or_else(|| AppError::NotFound(format!("trace not found: {tid}")))?;
            (
                format!("trace:{}", &tid[..tid.len().min(12)]),
                metrics_from_trace(&trace),
            )
        }
        AssertScope::Last => {
            let trace = store
                .get_last_trace_summary(raw_mode)?
                .ok_or_else(|| AppError::NotFound("no traces found in database".into()))?;
            (
                format!("last:{}", &trace.trace_id[..trace.trace_id.len().min(12)]),
                metrics_from_trace(&trace),
            )
        }
        AssertScope::All => {
            let summary = store.get_summary_stats(raw_mode)?;
            if summary.trace_count == 0 {
                return Err(AppError::NotFound(
                    "no traces found in database for --all evaluation".into(),
                ));
            }
            (
                format!("all ({} traces)", summary.trace_count),
                metrics_from_summary(&summary),
            )
        }
    };

    Ok(evaluate_metrics(scope_label, metrics, rules))
}

fn metrics_from_trace(t: &TraceSummary) -> BudgetMetrics {
    BudgetMetrics {
        trace_count: 1,
        total_cost_usd: t.total_cost_usd,
        cache_savings_usd: t.cache_savings_usd,
        input_tokens: t.input_tokens,
        output_tokens: t.output_tokens,
        cache_read_tokens: t.cache_read_tokens,
        total_tokens: t.total_tokens,
        cache_hit_ratio: t.cache_hit_ratio,
        tool_and_mcp_calls: t.tool_calls.saturating_add(t.mcp_calls),
        duration_ms: t.duration_ms,
        error_count: t.error_count,
        has_unpriced_models: t.has_unpriced_models,
    }
}

fn metrics_from_summary(s: &SummaryStats) -> BudgetMetrics {
    BudgetMetrics {
        trace_count: s.trace_count,
        total_cost_usd: s.total_cost_usd,
        cache_savings_usd: s.cache_savings_usd,
        input_tokens: s.input_tokens,
        output_tokens: s.output_tokens,
        cache_read_tokens: s.cache_read_tokens,
        total_tokens: s.total_tokens,
        cache_hit_ratio: s.cache_hit_ratio,
        tool_and_mcp_calls: s.tool_calls.saturating_add(s.mcp_calls),
        // Amendment 6: --max-duration-ms on --all evaluates MAX(trace.duration_ms).
        duration_ms: s.max_trace_duration_ms,
        error_count: s.error_count,
        has_unpriced_models: s.has_unpriced_models,
    }
}

pub fn evaluate_metrics(
    scope: String,
    metrics: BudgetMetrics,
    rules: &BudgetRules,
) -> BudgetReport {
    let mut checks = Vec::new();

    if let Some(max_usd) = rules.max_usd {
        let passed = metrics.total_cost_usd <= max_usd;
        checks.push(RuleEvaluation {
            rule: "max_usd".into(),
            threshold: format!("<= ${max_usd:.4}"),
            actual: format!("${:.4}", metrics.total_cost_usd),
            passed,
            message: if passed {
                format!("cost ${:.4} within ${max_usd:.4}", metrics.total_cost_usd)
            } else {
                format!(
                    "cost ${:.4} exceeded --max-usd ${max_usd:.4}",
                    metrics.total_cost_usd
                )
            },
        });
    }

    if let Some(min_hit) = rules.min_cache_hit {
        // Amendment 6: --min-cache-hit on 0 input tokens MUST fail (exit 1).
        let (passed, actual_str, message) = match metrics.cache_hit_ratio {
            Some(ratio) => {
                let ok = ratio >= min_hit;
                let actual = format!("{:.1}%", ratio * 100.0);
                let msg = if ok {
                    format!("cache hit {actual} >= {:.1}%", min_hit * 100.0)
                } else {
                    format!(
                        "cache hit {actual} below --min-cache-hit {:.1}%",
                        min_hit * 100.0
                    )
                };
                (ok, actual, msg)
            }
            None => (
                false,
                "n/a (0 input tokens)".to_string(),
                format!(
                    "cache hit n/a (0 input tokens) failed --min-cache-hit {:.1}%",
                    min_hit * 100.0
                ),
            ),
        };
        checks.push(RuleEvaluation {
            rule: "min_cache_hit".into(),
            threshold: format!(">= {:.1}%", min_hit * 100.0),
            actual: actual_str,
            passed,
            message,
        });
    }

    if let Some(max_tokens) = rules.max_tokens {
        let passed = metrics.total_tokens <= max_tokens;
        checks.push(RuleEvaluation {
            rule: "max_tokens".into(),
            threshold: format!("<= {max_tokens}"),
            actual: metrics.total_tokens.to_string(),
            passed,
            message: if passed {
                format!("tokens {} within {max_tokens}", metrics.total_tokens)
            } else {
                format!(
                    "tokens {} exceeded --max-tokens {max_tokens}",
                    metrics.total_tokens
                )
            },
        });
    }

    if let Some(max_tools) = rules.max_tool_calls {
        let passed = metrics.tool_and_mcp_calls <= max_tools;
        checks.push(RuleEvaluation {
            rule: "max_tool_calls".into(),
            threshold: format!("<= {max_tools}"),
            actual: metrics.tool_and_mcp_calls.to_string(),
            passed,
            message: if passed {
                format!(
                    "tool+MCP calls {} within {max_tools}",
                    metrics.tool_and_mcp_calls
                )
            } else {
                format!(
                    "tool+MCP calls {} exceeded --max-tool-calls {max_tools}",
                    metrics.tool_and_mcp_calls
                )
            },
        });
    }

    if let Some(max_dur) = rules.max_duration_ms {
        let passed = metrics.duration_ms <= max_dur;
        checks.push(RuleEvaluation {
            rule: "max_duration_ms".into(),
            threshold: format!("<= {max_dur:.1}ms"),
            actual: format!("{:.1}ms", metrics.duration_ms),
            passed,
            message: if passed {
                format!(
                    "duration {:.1}ms within {max_dur:.1}ms",
                    metrics.duration_ms
                )
            } else {
                format!(
                    "duration {:.1}ms exceeded --max-duration-ms {max_dur:.1}ms",
                    metrics.duration_ms
                )
            },
        });
    }

    if let Some(max_err) = rules.max_errors {
        let passed = metrics.error_count <= max_err;
        checks.push(RuleEvaluation {
            rule: "max_errors".into(),
            threshold: format!("<= {max_err}"),
            actual: metrics.error_count.to_string(),
            passed,
            message: if passed {
                format!("errors {} within {max_err}", metrics.error_count)
            } else {
                format!(
                    "errors {} exceeded --max-errors {max_err}",
                    metrics.error_count
                )
            },
        });
    }

    if rules.fail_on_unpriced {
        let passed = !metrics.has_unpriced_models;
        checks.push(RuleEvaluation {
            rule: "fail_on_unpriced".into(),
            threshold: "0 unpriced models".into(),
            actual: if metrics.has_unpriced_models {
                "unpriced models present".into()
            } else {
                "all priced".into()
            },
            passed,
            message: if passed {
                "all LLM spans priced".into()
            } else {
                "unpriced LLM model detected (--fail-on-unpriced)".into()
            },
        });
    }

    let passed = checks.iter().all(|c| c.passed);
    BudgetReport {
        scope,
        passed,
        metrics,
        checks,
    }
}

pub fn format_report(report: &BudgetReport, format: OutputFormat) -> Result<String> {
    match format {
        OutputFormat::Json => Ok(serde_json::to_string_pretty(report)?),
        OutputFormat::Human => {
            let status = if report.passed { "PASS" } else { "FAIL" };
            let mut out = format!("genai-top assert [{status}] ({})\n", report.scope);
            for c in &report.checks {
                let mark = if c.passed { "✓" } else { "✗" };
                out.push_str(&format!(
                    "  {mark} {:<16} actual={:<22} threshold={:<14} ({})\n",
                    c.rule, c.actual, c.threshold, c.message
                ));
            }
            Ok(out)
        }
        OutputFormat::Markdown => {
            let badge = if report.passed { "PASS" } else { "FAIL" };
            let mut out = format!(
                "### `genai-top assert`: **{badge}** (`{}`)\n\n",
                report.scope
            );
            out.push_str("| Status | Rule | Actual | Threshold | Details |\n");
            out.push_str("| :---: | :--- | ---: | ---: | :--- |\n");
            for c in &report.checks {
                let icon = if c.passed { "PASS" } else { "FAIL" };
                out.push_str(&format!(
                    "| {icon} | `{}` | {} | {} | {} |\n",
                    c.rule, c.actual, c.threshold, c.message
                ));
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ratio_and_percentage_and_rejects_invalid() {
        assert!((parse_cache_hit_ratio("0.5").unwrap() - 0.5).abs() < 1e-12);
        assert!((parse_cache_hit_ratio("50%").unwrap() - 0.5).abs() < 1e-12);
        assert!((parse_cache_hit_ratio("100%").unwrap() - 1.0).abs() < 1e-12);
        assert!(parse_cache_hit_ratio("-0.1").is_err());
        assert!(parse_cache_hit_ratio("1.5").is_err());
        assert!(parse_cache_hit_ratio("120%").is_err());
        assert!(parse_cache_hit_ratio("NaN").is_err());
        assert!(parse_cache_hit_ratio("inf").is_err());
    }

    #[test]
    fn min_cache_hit_fails_on_zero_input_tokens() {
        let rules = BudgetRules {
            min_cache_hit: Some(0.1),
            ..Default::default()
        };
        let metrics = BudgetMetrics {
            trace_count: 1,
            total_cost_usd: 0.0,
            cache_savings_usd: 0.0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            total_tokens: 0,
            cache_hit_ratio: None,
            tool_and_mcp_calls: 0,
            duration_ms: 10.0,
            error_count: 0,
            has_unpriced_models: false,
        };
        let report = evaluate_metrics("trace:abc".into(), metrics, &rules);
        assert!(!report.passed);
        assert_eq!(report.checks[0].rule, "min_cache_hit");
        assert!(!report.checks[0].passed);
    }

    #[test]
    fn formats_json_and_markdown_cleanly() {
        let rules = BudgetRules {
            max_usd: Some(1.0),
            ..Default::default()
        };
        let metrics = BudgetMetrics {
            trace_count: 1,
            total_cost_usd: 0.25,
            cache_savings_usd: 0.1,
            input_tokens: 1000,
            output_tokens: 200,
            cache_read_tokens: 500,
            total_tokens: 1200,
            cache_hit_ratio: Some(0.5),
            tool_and_mcp_calls: 2,
            duration_ms: 350.0,
            error_count: 0,
            has_unpriced_models: false,
        };
        let report = evaluate_metrics("last:1234".into(), metrics, &rules);
        assert!(report.passed);

        let json_str = format_report(&report, OutputFormat::Json).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["passed"], true);

        let md = format_report(&report, OutputFormat::Markdown).unwrap();
        assert!(md.contains("| Status | Rule |"));
        assert!(md.contains("`max_usd`"));
    }
}
