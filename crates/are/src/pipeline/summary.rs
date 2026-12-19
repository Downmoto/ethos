//! One bounded history replacement. The caller rereads the workspace after commit.

use super::{Attempt, Generation, Middleware, PreparedCall, PreparingTurn, assembly::message};
use crate::budget;
use context::{Content, ContextRequest, PlanError, SummaryReply, TokenEstimate};
use ethos_core::{Error, ErrorCode};
use ethos_domain::workspace::request::{Purpose, valid_usage};
use model_provider::generation::{GenerationEvent, ModelRequest};

// End with an explicit task. A trailing assistant message can be treated as a
// response prefix, particularly by native Ollama chat templates.
pub(super) const SUMMARY_TASK: &str = "Write the concise history summary now.";

fn failed() -> Error {
    Error::new(
        ErrorCode::SummaryFailed,
        "could not summarise conversation history",
    )
}

impl PreparingTurn {
    pub(super) async fn summarise(
        &self,
        request: &ContextRequest<'_>,
        stages: &dyn Middleware,
        authorise: &mut impl FnMut(&ModelRequest) -> Result<(), Error>,
        pending: &mut Option<Attempt>,
    ) -> Result<(), Error> {
        let agent = self.agent();
        let estimator = agent.limits.estimator();
        let (prefix, task) = request.summary_instructions(&estimator, SUMMARY_TASK);
        let required = prefix.iter().chain([&task]).map(|source| {
            let Content::Text(text) = source.content() else {
                unreachable!()
            };
            text
        });
        let mut budget = budget::resolve_with(
            estimator,
            &agent.limits,
            &agent.definition.spec.options,
            required,
        )?;
        let allowance = budget.input_budget_tokens - budget.required_input_estimate;
        let summary = request
            .compact_once(
                &estimator,
                allowance,
                budget.output_tokens,
                budget.summary_input_slack(),
                async |job| {
                    let borrowed = job.input_tokens.saturating_sub(allowance);
                    budget.input_budget_tokens += borrowed;
                    budget.output_tokens -= borrowed;
                    let mut messages = Vec::new();
                    let mut sources = Vec::new();
                    for source in prefix
                        .iter()
                        .chain(job.sources.iter().copied())
                        .chain([&task])
                    {
                        messages.push(message(source).map_err(|_| PlanError::InvalidHistory)?);
                        sources.push(
                            serde_json::to_value(source.trace())
                                .map_err(|_| PlanError::InvalidHistory)?,
                        );
                    }
                    let output_limit = if budget.output_source == budget::OutputSource::Agent {
                        budget.output_tokens
                    } else {
                        job.output_limit
                    };
                    let plan = Generation {
                        request: ModelRequest {
                            model: agent.model_name.clone(),
                            messages,
                            temperature: agent.definition.spec.options.temperature,
                            max_output_tokens: Some(output_limit),
                            tools: vec![],
                        },
                        input_tokens: budget.required_input_estimate + job.input_tokens,
                        budget,
                        sources,
                    };
                    let call = self
                        .record_call(Purpose::Summary, plan, stages, authorise)
                        .await
                        .map_err(|error| match error.code {
                            ErrorCode::ContextOverflow => PlanError::ContextOverflow,
                            _ => PlanError::SummaryFailed,
                        })?;
                    let attempt = pending.insert(Attempt {
                        id: call.request_id.clone(),
                        ..Default::default()
                    });
                    call.collect_summary(job.input_tokens, job.output_limit, attempt)
                        .await
                },
            )
            .await
            .map_err(|error| match error {
                PlanError::ContextOverflow => Error::new(
                    ErrorCode::ContextOverflow,
                    "history cannot be reduced within the context budget",
                ),
                _ => failed(),
            })?
            .ok_or_else(failed)?;

        let observed = pending.as_ref().ok_or_else(failed)?.output_tokens;
        let session = self.turn.session;
        let turn = self.id();
        self.turn
            .workspace
            .run_admitted(move |owner| {
                let mut completion = summary.completion();
                completion.output_tokens_estimate = Some(observed);
                owner.complete_summary(session, turn, completion, &summary.draft)
            })
            .await
            .map_err(|_| failed())?;
        *pending = None;
        Ok(())
    }

    /// A cancelled future cannot flush its local counters. Save the estimate
    /// before processing each private fragment, without publishing a turn event.
    async fn checkpoint(&self, tokens: u64) -> Result<(), PlanError> {
        self.turn
            .persist(String::new(), true, tokens)
            .await
            .map_err(|_| PlanError::SummaryFailed)
    }
}

impl PreparedCall<'_> {
    /// Never publish intermediate summary output as an assistant reply.
    async fn collect_summary(
        self,
        input_tokens: u64,
        limit: u64,
        attempt: &mut Attempt,
    ) -> Result<SummaryReply, PlanError> {
        let credential = self
            .turn
            .agent()
            .credential
            .as_ref()
            .map(|key| key.as_bytes());
        let mut stream = self
            .generation
            .send(credential)
            .await
            .map_err(|_| PlanError::SummaryFailed)?;
        let mut text = String::new();
        let mut usage = None;
        let mut finish = None;
        // Stop collecting rejected content but read through Done for the usage trailer.
        let mut rejected = false;
        let limits = &self.turn.agent().limits;
        let estimator = limits.estimator();
        let mut observed = model_provider::tokens::OutputEstimate::new(limits.tokenizer);
        // A token can span deltas. Count the final text once, bounding storage
        // even if middleware expands a fragment or the provider ignores its cap.
        let max_bytes = estimator.max_text_bytes(input_tokens);
        let mut oversized = false;
        use GenerationEvent::*;
        while let Some(event) = stream
            .next_event()
            .await
            .map_err(|_| PlanError::SummaryFailed)?
        {
            match event {
                Text(delta) => {
                    observed.push_text(&delta);
                    attempt.output_tokens = observed.tokens();
                    self.turn.checkpoint(attempt.output_tokens).await?;
                    if !rejected && !oversized {
                        match self.stages.output(delta) {
                            Ok(delta)
                                if text.len().saturating_add(delta.len()) as u64 <= max_bytes =>
                            {
                                text.push_str(&delta);
                            }
                            Ok(_) => oversized = true,
                            Err(_) => rejected = true,
                        }
                    }
                }
                Usage(counts) if valid_usage(&counts) => usage = Some(counts),
                Usage(_) => rejected = true,
                Finish(reason) => finish = Some(reason),
                Done => {
                    let reason = finish.ok_or(PlanError::SummaryFailed)?.as_str().to_owned();
                    attempt.finish = Some(reason.clone());
                    attempt.usage = usage.clone();
                    if rejected {
                        return Err(PlanError::SummaryFailed);
                    }
                    let tokens = if oversized {
                        u64::MAX
                    } else {
                        estimator.estimate_message(&text)
                    };
                    if tokens >= input_tokens && reason == "stop" {
                        return Err(PlanError::ContextOverflow);
                    }
                    if tokens > limit {
                        return Err(PlanError::SummaryFailed);
                    }
                    return Ok(SummaryReply {
                        request_id: self.request_id,
                        text,
                        usage,
                        finish_reason: reason,
                    });
                }
                Reasoning(text) => {
                    observed.push_reasoning(&text);
                    attempt.output_tokens = observed.tokens();
                    self.turn
                        .turn
                        .persist(text, true, attempt.output_tokens)
                        .await
                        .map_err(|_| PlanError::SummaryFailed)?;
                }
                Refusal(text) => {
                    observed.push_text(&text);
                    attempt.output_tokens = observed.tokens();
                    self.turn.checkpoint(attempt.output_tokens).await?;
                    rejected = true;
                }
                ToolCall(_) => rejected = true,
            }
        }
        Err(PlanError::SummaryFailed)
    }
}
