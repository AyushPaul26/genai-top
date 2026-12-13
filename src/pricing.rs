use std::time::{Duration, SystemTime, UNIX_EPOCH};

use genai_prices::{Calculator, ErrorKind, PriceCalculation, PriceRequest, Usage, UsageKey};

use crate::model::{CostBreakdown, NormalizedSpan, PriceStatus};

/// 2020-01-01T00:00:00Z in seconds since UNIX_EPOCH.
const MIN_TIMESTAMP_SECS: u64 = 1_577_836_800;
/// 2100-01-01T00:00:00Z in seconds since UNIX_EPOCH.
const MAX_TIMESTAMP_SECS: u64 = 4_102_444_800;

#[derive(Debug, Clone)]
pub struct PricingEngine {
    calc: &'static Calculator,
}

impl Default for PricingEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl PricingEngine {
    /// Decodes the bundled `genai-prices` catalog once so pricing stays off the hot path.
    pub fn new() -> Self {
        Self {
            calc: Calculator::bundled(),
        }
    }

    /// Map OTel `gen_ai.provider.name` / `gen_ai.system` to a `genai-prices` provider ID.
    pub fn map_provider_id(raw: &str) -> Option<&'static str> {
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "anthropic" | "claude" => Some("anthropic"),
            "openai" | "chatgpt" => Some("openai"),
            "google" | "gemini" | "gcp.gemini" | "google_genai" | "google.genai"
            | "gcp.vertex_ai" | "vertex_ai" | "vertexai" => Some("google"),
            "aws.bedrock" | "bedrock" | "aws" => Some("aws"),
            "azure.ai.openai" | "azure.openai" | "azure" => Some("azure"),
            "x_ai" | "xai" | "x-ai" => Some("x-ai"),
            "deepseek" => Some("deepseek"),
            "mistral_ai" | "mistral" => Some("mistral"),
            "groq" => Some("groq"),
            "cohere" => Some("cohere"),
            "openrouter" => Some("openrouter"),
            "perplexity" => Some("perplexity"),
            "together" | "together_ai" => Some("together"),
            "fireworks" | "fireworks_ai" => Some("fireworks"),
            "litellm" => Some("litellm"),
            _ => None,
        }
    }

    pub fn price_span(&self, span: &NormalizedSpan) -> CostBreakdown {
        if !span.span_kind.is_llm_billable() {
            return CostBreakdown {
                price_status: PriceStatus::NotApplicable,
                ..Default::default()
            };
        }

        let total_input = span.input_tokens;
        let total_output = span.output_tokens;
        if total_input == 0 && total_output == 0 {
            return CostBreakdown {
                price_status: PriceStatus::NotApplicable,
                ..Default::default()
            };
        }

        // Amendment 4: LlmChat/Embedding spans with tokens > 0 and no model -> Unpriced.
        if span.effective_model.is_none()
            && span.response_model.is_none()
            && span.request_model.is_none()
        {
            return CostBreakdown {
                price_status: PriceStatus::Unpriced,
                ..Default::default()
            };
        }

        let cr = span.cache_read_tokens.min(total_input);
        let cw = span.cache_write_tokens.min(total_input.saturating_sub(cr));
        let cw_1h = span.cache_write_1h_tokens.min(cw);
        let uncached = total_input.saturating_sub(cr).saturating_sub(cw);
        let reasoning = span.reasoning_tokens.min(total_output);

        let full_usage = build_usage(total_input, cr, cw, cw_1h, total_output, reasoning);
        let timestamp = clamp_timestamp(span.start_time_ns);
        let context = build_price_context(span);

        let mapped_provider = span
            .provider
            .as_deref()
            .and_then(|p| Self::map_provider_id(p).or(Some(p)));

        let Some((matched_model, matched_provider, full)) = self.calculate_with_fallback(
            span.response_model.as_deref(),
            span.request_model.as_deref(),
            span.effective_model.as_deref(),
            mapped_provider,
            &full_usage,
            timestamp,
            &context,
        ) else {
            return CostBreakdown {
                price_status: PriceStatus::Unpriced,
                ..Default::default()
            };
        };

        // Constant-total_input marginal-difference breakdown (exact for >200k tiered pricing).
        let (base_input_cost_usd, cache_read_cost_usd, cache_write_cost_usd, cache_savings_usd) =
            if total_input == 0 {
                (0.0, 0.0, 0.0, 0.0)
            } else if cr == 0 && cw == 0 {
                (full.input_price, 0.0, 0.0, 0.0)
            } else {
                let all_uncached_usage = build_usage(total_input, 0, 0, 0, 0, 0);
                let all_uncached = self.calculate_exact(
                    &matched_model,
                    Some(&matched_provider),
                    &all_uncached_usage,
                    timestamp,
                    &context,
                );

                match all_uncached {
                    Some(all_uncached) => {
                        let r_base = all_uncached.input_price / (total_input as f64);
                        let base_cost = (r_base * (uncached as f64)).max(0.0);

                        if cr > 0 && cw == 0 {
                            let cr_cost = (full.input_price - base_cost).max(0.0);
                            let savings = (all_uncached.input_price - full.input_price).max(0.0);
                            (base_cost, cr_cost, 0.0, savings)
                        } else if cw > 0 && cr == 0 {
                            let cw_cost = (full.input_price - base_cost).max(0.0);
                            (base_cost, 0.0, cw_cost, 0.0)
                        } else {
                            // Both cr > 0 and cw > 0: one counterfactual call with cr uncached, keeping total_input constant.
                            let no_cr_usage = build_usage(total_input, 0, cw, cw_1h, 0, 0);
                            if let Some(no_cr) = self.calculate_exact(
                                &matched_model,
                                Some(&matched_provider),
                                &no_cr_usage,
                                timestamp,
                                &context,
                            ) {
                                let savings = (no_cr.input_price - full.input_price).max(0.0);
                                let cw_cost = (no_cr.input_price
                                    - r_base * ((uncached + cr) as f64))
                                    .max(0.0);
                                let cr_cost = (full.input_price - base_cost - cw_cost).max(0.0);
                                (base_cost, cr_cost, cw_cost, savings)
                            } else {
                                let remaining = (full.input_price - base_cost).max(0.0);
                                (base_cost, remaining, 0.0, 0.0)
                            }
                        }
                    }
                    None => (full.input_price, 0.0, 0.0, 0.0),
                }
            };

        CostBreakdown {
            base_input_cost_usd,
            cache_read_cost_usd,
            cache_write_cost_usd,
            output_cost_usd: full.output_price,
            total_cost_usd: full.total_price,
            cache_savings_usd,
            price_status: PriceStatus::Priced,
            matched_price_provider: Some(full.provider_id),
            matched_price_model: Some(full.model_id),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn calculate_with_fallback(
        &self,
        response_model: Option<&str>,
        request_model: Option<&str>,
        effective_model: Option<&str>,
        provider_id: Option<&str>,
        usage: &Usage,
        timestamp: SystemTime,
        context: &[(&str, &str)],
    ) -> Option<(String, String, PriceCalculation)> {
        let mut models: Vec<&str> = Vec::with_capacity(3);
        for candidate in [response_model, request_model, effective_model]
            .into_iter()
            .flatten()
        {
            let trimmed = candidate.trim();
            if !trimmed.is_empty() && !models.contains(&trimmed) {
                models.push(trimmed);
            }
        }

        // 1. Try each candidate model with the explicit provider_id (if present).
        if let Some(prov) = provider_id {
            for &model in &models {
                if let Some(calc) =
                    self.calculate_exact(model, Some(prov), usage, timestamp, context)
                {
                    return Some((model.to_string(), calc.provider_id.clone(), calc));
                }
            }
        }

        // 2. Fallback: global match without provider_id (handles prefix stripping and cross-provider aliases).
        for &model in &models {
            if let Some(calc) = self.calculate_exact(model, None, usage, timestamp, context) {
                return Some((model.to_string(), calc.provider_id.clone(), calc));
            }
            // Also try stripping `provider/model` prefix when provider wasn't litellm.
            if let Some((prefix, stripped)) = model.split_once('/') {
                let mapped = Self::map_provider_id(prefix);
                if let Some(calc) =
                    self.calculate_exact(stripped, mapped, usage, timestamp, context)
                {
                    return Some((stripped.to_string(), calc.provider_id.clone(), calc));
                }
                if let Some(calc) = self.calculate_exact(stripped, None, usage, timestamp, context)
                {
                    return Some((stripped.to_string(), calc.provider_id.clone(), calc));
                }
            }
        }

        None
    }

    fn calculate_exact(
        &self,
        model: &str,
        provider_id: Option<&str>,
        usage: &Usage,
        timestamp: SystemTime,
        context: &[(&str, &str)],
    ) -> Option<PriceCalculation> {
        let mut req = PriceRequest::new(model, usage).with_timestamp(timestamp);
        if let Some(prov) = provider_id {
            req = req.with_provider_id(prov);
        }
        for &(k, v) in context {
            req = req.with_price_context(k, v);
        }
        match self.calc.calculate(&req) {
            Ok(calc) => Some(calc),
            Err(err) => {
                // Retry without price_context if an unknown context caused InvalidData,
                // while treating ModelNotFound/ProviderNotFound as unpriced.
                if !context.is_empty()
                    && !matches!(
                        err.kind(),
                        ErrorKind::ModelNotFound | ErrorKind::ProviderNotFound
                    )
                {
                    let mut plain = PriceRequest::new(model, usage).with_timestamp(timestamp);
                    if let Some(prov) = provider_id {
                        plain = plain.with_provider_id(prov);
                    }
                    self.calc.calculate(&plain).ok()
                } else {
                    None
                }
            }
        }
    }
}

fn build_usage(
    total_input: u64,
    cache_read: u64,
    cache_write: u64,
    cache_write_1h: u64,
    total_output: u64,
    reasoning: u64,
) -> Usage {
    let mut usage = Usage::new();
    if total_input > 0 {
        usage.insert(UsageKey::INPUT_TOKENS, total_input as f64);
    }
    if cache_read > 0 {
        usage.insert(UsageKey::CACHE_READ_TOKENS, cache_read as f64);
    }
    if cache_write > 0 {
        usage.insert(UsageKey::CACHE_WRITE_TOKENS, cache_write as f64);
        if cache_write_1h > 0 && cache_write_1h <= cache_write {
            usage.insert(UsageKey::CACHE_WRITE_1H_TOKENS, cache_write_1h as f64);
        }
    }
    if total_output > 0 {
        usage.insert(UsageKey::OUTPUT_TOKENS, total_output as f64);
    }
    if reasoning > 0 {
        usage.insert(UsageKey::OUTPUT_REASONING_TOKENS, reasoning as f64);
    }
    usage
}

fn clamp_timestamp(start_time_ns: i64) -> SystemTime {
    if start_time_ns <= 0 {
        return SystemTime::now();
    }
    let secs = (start_time_ns as u64) / 1_000_000_000;
    let clamped_secs = secs.clamp(MIN_TIMESTAMP_SECS, MAX_TIMESTAMP_SECS);
    UNIX_EPOCH + Duration::from_secs(clamped_secs)
}

fn build_price_context(span: &NormalizedSpan) -> Vec<(&str, &str)> {
    let mut ctx = Vec::new();
    if let Some(tier) = span.service_tier.as_deref()
        && !tier.is_empty()
    {
        ctx.push(("service_tier", tier));
    }
    if let Some(mode) = span.processing_mode.as_deref()
        && !mode.is_empty()
    {
        ctx.push(("processing", mode));
    }
    if let Some(speed) = span.speed_mode.as_deref()
        && !speed.is_empty()
    {
        ctx.push(("speed", speed));
    }
    ctx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SpanKind;

    fn make_llm_span(
        provider: Option<&str>,
        model: Option<&str>,
        total_input: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
    ) -> NormalizedSpan {
        NormalizedSpan {
            span_kind: SpanKind::LlmChat,
            provider: provider.map(str::to_string),
            request_model: model.map(str::to_string),
            effective_model: model.map(str::to_string),
            input_tokens: total_input,
            uncached_input_tokens: total_input.saturating_sub(cache_read + cache_write),
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            output_tokens: output,
            start_time_ns: 1_770_000_000_000_000_000,
            ..Default::default()
        }
    }

    #[test]
    fn prices_known_openai_and_anthropic_models() {
        let engine = PricingEngine::new();

        let openai = make_llm_span(Some("openai"), Some("gpt-4o"), 10_000, 4_000, 0, 1_500);
        let c1 = engine.price_span(&openai);
        assert_eq!(c1.price_status, PriceStatus::Priced);
        assert!(c1.total_cost_usd > 0.0);
        assert!(c1.cache_savings_usd > 0.0);
        assert!(
            ((c1.base_input_cost_usd + c1.cache_read_cost_usd + c1.cache_write_cost_usd)
                - (c1.total_cost_usd - c1.output_cost_usd))
                .abs()
                < 1e-12
        );

        let anthropic = make_llm_span(
            Some("anthropic"),
            Some("claude-sonnet-4-5"),
            20_000,
            12_000,
            5_000,
            2_000,
        );
        let c2 = engine.price_span(&anthropic);
        assert_eq!(c2.price_status, PriceStatus::Priced);
        assert!(c2.total_cost_usd > 0.0);
        assert!(c2.cache_read_cost_usd > 0.0);
        assert!(c2.cache_write_cost_usd > 0.0);
        assert!(c2.cache_savings_usd > 0.0);
        let input_sum = c2.base_input_cost_usd + c2.cache_read_cost_usd + c2.cache_write_cost_usd;
        assert!((input_sum + c2.output_cost_usd - c2.total_cost_usd).abs() < 1e-12);
    }

    #[test]
    fn tiered_over_200k_anthropic_breakdown_is_exact() {
        let engine = PricingEngine::new();
        // >200k total input tokens triggers the higher long-context tier on Claude Sonnet 4.5.
        let small = make_llm_span(
            Some("anthropic"),
            Some("claude-sonnet-4-5"),
            100_000,
            60_000,
            20_000,
            1_000,
        );
        let large = make_llm_span(
            Some("anthropic"),
            Some("claude-sonnet-4-5"),
            250_000,
            150_000,
            50_000,
            1_000,
        );

        let c_small = engine.price_span(&small);
        let c_large = engine.price_span(&large);
        assert_eq!(c_small.price_status, PriceStatus::Priced);
        assert_eq!(c_large.price_status, PriceStatus::Priced);

        let large_input = c_large.base_input_cost_usd
            + c_large.cache_read_cost_usd
            + c_large.cache_write_cost_usd;
        assert!(
            (large_input + c_large.output_cost_usd - c_large.total_cost_usd).abs() < 1e-10,
            "component sum {large_input} + {} != {}",
            c_large.output_cost_usd,
            c_large.total_cost_usd
        );
        // Unit rate above 200k is strictly higher than below 200k.
        let small_unit = c_small.base_input_cost_usd / 20_000.0;
        let large_unit = c_large.base_input_cost_usd / 50_000.0;
        assert!(
            large_unit > small_unit,
            "expected >200k tier rate ({large_unit}) > <=200k rate ({small_unit})"
        );
        // Cache savings must reflect the >200k tier rate, not the <=200k rate.
        let expected_savings = 150_000.0 * large_unit - c_large.cache_read_cost_usd;
        assert!(
            (c_large.cache_savings_usd - expected_savings).abs() < 1e-10,
            "cache_savings {} != expected {expected_savings}",
            c_large.cache_savings_usd
        );
    }

    #[test]
    fn unknown_model_and_missing_model_mark_unpriced() {
        let engine = PricingEngine::new();

        let unknown = make_llm_span(
            Some("custom"),
            Some("my-nonexistent-model-xyz-999"),
            1_000,
            0,
            0,
            500,
        );
        let c = engine.price_span(&unknown);
        assert_eq!(c.price_status, PriceStatus::Unpriced);
        assert_eq!(c.total_cost_usd, 0.0);

        let missing = make_llm_span(None, None, 1_000, 0, 0, 500);
        let c2 = engine.price_span(&missing);
        assert_eq!(c2.price_status, PriceStatus::Unpriced);
    }

    #[test]
    fn service_tier_and_batch_context_passthrough() {
        let engine = PricingEngine::new();
        let mut standard = make_llm_span(Some("openai"), Some("gpt-4o"), 100_000, 0, 0, 10_000);
        let c_std = engine.price_span(&standard);
        standard.processing_mode = Some("batch".to_string());
        let c_batch = engine.price_span(&standard);
        assert_eq!(c_std.price_status, PriceStatus::Priced);
        assert_eq!(c_batch.price_status, PriceStatus::Priced);
        assert!(c_batch.total_cost_usd <= c_std.total_cost_usd);
    }
}
