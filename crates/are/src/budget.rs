//! Request budgeting and model-specific option validation owned by the ARE.

use crate::limits::ModelLimits;
use context::{ByteEstimate, Exchange, TokenEstimate, ToolReceipt};
use ethos_core::{Error, ErrorCode};
use ethos_domain::workspace::agent::AgentOptions;
use model_provider::tokens::ChatTokenizer;
use serde::Serialize;

pub const DEFAULT_OUTPUT_TOKENS: u64 = 1024;
/// Space for protocol details and estimation differences beyond message framing.
pub const SAFETY_MARGIN_TOKENS: u64 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputSource {
    Agent,
    Default,
}

/// The zero-capability pipeline only dispatches text messages. Tool records
/// retain the conservative estimator until their wire format is supported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Estimator(Option<ChatTokenizer>);

impl ModelLimits {
    pub(crate) fn estimator(&self) -> Estimator {
        Estimator(self.tokenizer)
    }
}

impl Estimator {
    pub(crate) fn max_text_bytes(self, tokens: u64) -> u64 {
        tokens.saturating_mul(self.0.map_or(1, ChatTokenizer::max_bytes_per_token))
    }
}

impl TokenEstimate for Estimator {
    fn request_overhead(&self) -> u64 {
        self.0.map_or(0, ChatTokenizer::request_overhead)
    }

    fn estimate_message(&self, text: &str) -> u64 {
        match self.0 {
            Some(tokenizer) => tokenizer.estimate_message(text),
            None => ByteEstimate.estimate_message(text),
        }
    }

    fn estimate_exchange(&self, exchange: &Exchange<'_>) -> u64 {
        ByteEstimate.estimate_exchange(exchange)
    }

    fn estimate_receipt(&self, receipt: &ToolReceipt<'_>) -> u64 {
        ByteEstimate.estimate_receipt(receipt)
    }

    fn name(&self) -> &'static str {
        self.0.map_or(ByteEstimate.name(), ChatTokenizer::name)
    }

    fn version(&self) -> u32 {
        self.0
            .map_or(ByteEstimate.version(), ChatTokenizer::version)
    }
}

/// Request-time bounds and reserves, separate from provider-reported usage.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RequestBudget<E = Estimator> {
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
    messages
        .into_iter()
        .try_fold(estimator.request_overhead(), |total, message| {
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
    resolve_with(limits.estimator(), limits, options, required_messages)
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
    let usable = ceiling
        .checked_sub(SAFETY_MARGIN_TOKENS)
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
        safety_margin_tokens: SAFETY_MARGIN_TOKENS,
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
