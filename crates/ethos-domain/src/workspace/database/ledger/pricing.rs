//! Models.dev text prices are USD per million tokens. An unrecognised qualifier
//! must never silently turn into a base-rate quote.

use model_provider::{generation::Usage, provider::PricingQualifiers};
use serde_json::Value;

fn rate(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite() && *v >= 0.0)
}

fn applies(when: &Value, input: u64, context: &PricingQualifiers) -> Option<bool> {
    if when.as_object()?.is_empty() {
        return None;
    }
    let mut matches = true;
    for (key, predicate) in when.as_object()? {
        if key == "not" {
            matches &= !applies(predicate, input, context)?;
            continue;
        }
        if predicate.as_object()?.is_empty() {
            return None;
        }
        for (op, target) in predicate.as_object()? {
            matches &= match (key.as_str(), op.as_str()) {
                ("context", "gt") => input > target.as_u64()?,
                ("context", "gte") => input >= target.as_u64()?,
                ("context", "lt") => input < target.as_u64()?,
                ("context", "lte") => input <= target.as_u64()?,
                ("service_tier", "equals") => context.service_tier == target.as_str()?,
                ("region", "equals") => context.region.as_deref()? == target.as_str()?,
                ("batch", "equals") => context.batch == target.as_bool()?,
                _ => return None,
            };
        }
    }
    Some(matches)
}

fn multiplier(prices: &Value, input: u64, context: &PricingQualifiers) -> Option<f64> {
    let mut value = 1.0;
    if let Some(rules) = prices.get("multipliers") {
        for rule in rules.as_array()? {
            if applies(&rule["when"], input, context)? {
                let factor = &rule["factor"];
                value *= rate(factor.get("text").unwrap_or(factor))?;
            }
        }
    }
    Some(value)
}

fn select<'a>(base: &'a Value, input: u64, context: &PricingQualifiers) -> Option<&'a Value> {
    let mut selected = base;
    if let Some(rules) = base.get("overrides") {
        for rule in rules.as_array()? {
            if applies(&rule["when"], input, context)? {
                selected = rule;
            }
        }
    }
    Some(selected)
}

pub(super) fn cost(
    prices: Option<&Value>,
    context: &PricingQualifiers,
    input_estimate: u64,
    output_estimate: Option<u64>,
    usage: Option<&Usage>,
) -> (Option<f64>, &'static str) {
    let unknown = (None, "unknown");
    let Some(prices) = prices else { return unknown };
    let input = usage.map_or(input_estimate, |u| u.input_tokens);
    let output = usage.map(|u| u.output_tokens).or(output_estimate);
    let Some(factor) = multiplier(prices, input, context) else {
        return unknown;
    };
    let text = &prices["text"];
    let input_rates = select(&text["input"], input, context);
    let output_rates = select(&text["output"], input, context);
    let cached = usage.and_then(|u| u.cached_input_tokens).unwrap_or(0);
    let reasoning = usage.and_then(|u| u.reasoning_output_tokens).unwrap_or(0);
    let parts = [
        (input - cached, input_rates.and_then(|r| rate(&r["price"]))),
        (cached, input_rates.and_then(|r| rate(&r["cache"]["read"]))),
        (
            output.unwrap_or(0) - reasoning,
            output_rates.and_then(|r| rate(&r["price"])),
        ),
        (reasoning, output_rates.and_then(|r| rate(&r["reasoning"]))),
    ];
    let mut partial = output.is_none();
    let mut total =
        (input == 0 && output == Some(0) && parts.iter().any(|(_, price)| price.is_some()))
            .then_some(0.0);
    for (tokens, price) in parts {
        if tokens == 0 {
            continue;
        }
        if let Some(price) = price {
            *total.get_or_insert(0.0) += price * tokens as f64;
        } else {
            partial = true;
        }
    }
    let Some(cost) = total
        .map(|sum| sum * factor / 1_000_000.0)
        .filter(|v| v.is_finite())
    else {
        return unknown;
    };
    let basis = if partial {
        "partial"
    } else if usage.is_some() {
        "provider_usage"
    } else {
        "estimated_usage"
    };
    (Some(cost), basis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn standard() -> PricingQualifiers {
        PricingQualifiers {
            service_tier: "default".into(),
            region: None,
            batch: false,
        }
    }

    #[test]
    fn tier_boundaries_and_service_multipliers_use_the_request_context() {
        let prices = json!({
            "text":{"input":{"price":1,"overrides":[{"when":{"context":{"gt":10}},"price":2}]}},
            "multipliers":[{"when":{"service_tier":{"equals":"priority"}},"factor":{"text":3}}]
        });
        assert_eq!(
            cost(Some(&prices), &standard(), 10, Some(0), None),
            (Some(10e-6), "estimated_usage")
        );
        assert_eq!(
            cost(
                Some(&prices),
                &PricingQualifiers {
                    service_tier: "priority".into(),
                    ..standard()
                },
                11,
                Some(0),
                None
            ),
            (Some(66e-6), "estimated_usage")
        );
        assert_eq!(
            cost(Some(&prices), &standard(), 0, Some(0), None),
            (Some(0.0), "estimated_usage")
        );
    }

    #[test]
    fn negation_preserves_unknown_regions_and_unsupported_predicates() {
        let rule = json!({"not":{"region":{"equals":"global"}}});
        assert_eq!(applies(&rule, 30, &standard()), None);
        let global = PricingQualifiers {
            region: Some("global".into()),
            ..standard()
        };
        assert_eq!(applies(&rule, 30, &global), Some(false));
        assert_eq!(
            applies(
                &rule,
                30,
                &PricingQualifiers {
                    region: Some("eu".into()),
                    ..standard()
                }
            ),
            Some(true)
        );
        assert_eq!(
            applies(&json!({"not":{"unsupported":{"equals":true}}}), 30, &global),
            None
        );
    }

    #[test]
    fn unknown_rates_never_double_charge_breakdowns_or_silently_use_base_prices() {
        let usage = Usage {
            input_tokens: 10,
            output_tokens: 6,
            cached_input_tokens: Some(2),
            reasoning_output_tokens: Some(4),
        };
        let mut prices = json!({"text":{"input":{"price":1},"output":{"price":2}}});
        assert_eq!(
            cost(Some(&prices), &standard(), 1, None, Some(&usage)),
            (Some(12e-6), "partial")
        );
        assert_eq!(
            cost(Some(&prices), &standard(), 8, None, None),
            (Some(8e-6), "partial")
        );
        prices["multipliers"] = json!([{"when":{"region":{"equals":"local"}},"factor":2}]);
        assert_eq!(
            cost(Some(&prices), &standard(), 8, Some(1), None),
            (None, "unknown")
        );
    }
}
