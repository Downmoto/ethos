//! Request budgeting and model-specific option validation owned by the ARE.

use crate::limits::ModelLimits;
use context::{ByteEstimate, TokenEstimate};
use ethos_core::{Error, ErrorCode};
use ethos_domain::workspace::agent::AgentOptions;
use serde::Serialize;

pub const DEFAULT_OUTPUT_TOKENS: u64 = 1024;
/// Space for protocol details and estimation differences beyond message framing.
pub fn safety_margin_tokens(ceiling: u64) -> u64 {
    ceiling.div_ceil(10).max(256)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputSource {
    Agent,
    Default,
}

/// Request-time bounds and reserves, separate from provider-reported usage.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RequestBudget<E = ByteEstimate> {
    #[serde(skip)]
    estimator: E,
    pub limits: ModelLimits,
    pub estimator_name: String,
    pub estimator_version: u32,
    pub preferred_output_tokens: u64,
    pub output_tokens: u64,
    pub output_source: OutputSource,
    pub safety_margin_tokens: u64,
    pub required_input_estimate: u64,
    pub input_budget_tokens: u64,
}

fn overflow() -> Error {
    Error::new(
        ErrorCode::ContextOverflow,
        "required input and output reserves exceed the context budget",
    )
}

fn estimate<'a>(
    estimator: &dyn TokenEstimate,
    messages: impl IntoIterator<Item = &'a str>,
) -> Result<u64, Error> {
    messages.into_iter().try_fold(0_u64, |total, message| {
        total
            .checked_add(estimator.estimate_message(message))
            .ok_or_else(overflow)
    })
}

/// All mandatory messages must be supplied, including current system/security
/// instructions, agent instructions, and the latest effective user input.
/// Defaults can shrink to fit; an explicit output setting is never reduced.
pub fn resolve<'a>(
    limits: &ModelLimits,
    options: &AgentOptions,
    required_messages: impl IntoIterator<Item = &'a str>,
) -> Result<RequestBudget, Error> {
    resolve_with(ByteEstimate, limits, options, required_messages)
}

/// Retain the estimator for the final check and context selection.
pub fn resolve_with<'a, E: TokenEstimate>(
    estimator: E,
    limits: &ModelLimits,
    options: &AgentOptions,
    required_messages: impl IntoIterator<Item = &'a str>,
) -> Result<RequestBudget<E>, Error> {
    validate_options(limits, options)?;
    let required_input_estimate = estimate(&estimator, required_messages)?;
    let total_window = limits.context_window.as_ref().map(|window| window.tokens);
    let ceiling = total_window
        .or(limits.input_ceiling_tokens)
        .ok_or_else(|| {
            Error::new(
                ErrorCode::InvalidConfig,
                "model budget requires a resolved context or input bound",
            )
        })?;
    // A lone input ceiling also reserves output as a conservative margin.
    // With a total window, the input ceiling applies only to input.
    if limits
        .input_ceiling_tokens
        .is_some_and(|input| required_input_estimate > input)
    {
        return Err(overflow());
    }
    let safety_margin_tokens = safety_margin_tokens(ceiling);
    let usable = ceiling
        .checked_sub(safety_margin_tokens)
        .ok_or_else(overflow)?;
    let available_output = usable
        .checked_sub(required_input_estimate)
        .ok_or_else(overflow)?;
    let (preferred_output_tokens, output_source) = options
        .max_output_tokens
        .map(|value| (u64::from(value), OutputSource::Agent))
        .unwrap_or((DEFAULT_OUTPUT_TOKENS, OutputSource::Default));
    let output_tokens = if output_source == OutputSource::Agent {
        if preferred_output_tokens > available_output {
            return Err(overflow());
        }
        preferred_output_tokens
    } else {
        preferred_output_tokens
            .min(limits.output_ceiling_tokens.unwrap_or(u64::MAX))
            .min(available_output)
    };
    if output_tokens == 0 {
        return Err(overflow());
    }
    Ok(RequestBudget {
        limits: limits.clone(),
        estimator_name: estimator.name().to_owned(),
        estimator_version: estimator.version(),
        estimator,
        preferred_output_tokens,
        output_tokens,
        output_source,
        safety_margin_tokens,
        required_input_estimate,
        input_budget_tokens: (usable - output_tokens)
            .min(limits.input_ceiling_tokens.unwrap_or(u64::MAX)),
    })
}

impl<E: TokenEstimate> RequestBudget<E> {
    pub fn estimator(&self) -> &E {
        &self.estimator
    }

    /// Extra room for one indivisible history unit. Keep space for at least
    /// one non-empty summary message and respect any independent input cap.
    pub fn summary_input_slack(&self) -> u64 {
        if self.output_source == OutputSource::Agent {
            return 0;
        }
        self.output_tokens
            .saturating_sub(self.estimator.estimate_message("x"))
            .min(
                self.limits
                    .input_ceiling_tokens
                    .unwrap_or(u64::MAX)
                    .saturating_sub(self.input_budget_tokens),
            )
    }

    /// Recheck the complete outbound messages after history selection or later
    /// transformations. The caller retains all source text when this fails.
    pub fn check_input<'a>(
        &self,
        messages: impl IntoIterator<Item = &'a str>,
    ) -> Result<u64, Error> {
        let estimated = estimate(&self.estimator, messages)?;
        if estimated > self.input_budget_tokens {
            return Err(overflow());
        }
        Ok(estimated)
    }
}

pub fn validate_options(limits: &ModelLimits, options: &AgentOptions) -> Result<(), Error> {
    options.validate()?;
    if let Some(output) = options.max_output_tokens
        && limits
            .output_ceiling_tokens
            .is_some_and(|ceiling| u64::from(output) > ceiling)
    {
        return Err(Error::new(
            ErrorCode::InvalidRequest,
            "max_output_tokens exceeds the selected model's output ceiling",
        ));
    }
    if options.temperature.is_some()
        && limits
            .catalogue_entry
            .as_ref()
            .and_then(|entry| entry.capabilities.temperature)
            == Some(false)
    {
        return Err(Error::new(
            ErrorCode::InvalidRequest,
            "selected model does not support temperature",
        ));
    }
    Ok(())
}
