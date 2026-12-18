//! One bounded history replacement. The caller rereads the workspace after commit.

use super::{Generation, Middleware, PreparedCall, PreparingTurn, assembly::message};
use crate::budget;
use context::{ContextRequest, PlanError, SUMMARY_PROMPT, SummaryReply, TokenEstimate};
use ethos_core::{Error, ErrorCode};
use ethos_domain::workspace::request::Purpose;
use model_provider::generation::{FinishReason, GenerationEvent, Message, ModelRequest};

// End with an explicit task. A trailing assistant message can be treated as a
// response prefix, particularly by native Ollama chat templates.
const SUMMARY_TASK: &str = "Write the concise history summary now.";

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
        pending: &mut Option<String>,
    ) -> Result<(), Error> {
        let agent = self.agent();
        let instructions = [
            request.system.map(|i| i.text),
            Some(request.security.text),
            request.agent.instructions,
            Some(SUMMARY_PROMPT),
        ]
        .into_iter()
        .flatten();
        let budget = budget::resolve(
            &agent.limits,
            &agent.definition.spec.options,
            instructions.clone().chain([SUMMARY_TASK]),
        )?;
        let allowance = budget.input_budget_tokens - budget.required_input_estimate;
        let estimator = *budget.estimator();
        let summary = request
            .compact_once(&estimator, allowance, budget.output_tokens, async |job| {
                let mut messages: Vec<_> = instructions
                    .map(|text| Message::System(text.to_owned()))
                    .collect();
                let mut sources = Vec::new();
                for source in &job.sources {
                    messages.push(message(source).map_err(|_| PlanError::InvalidHistory)?);
                    sources.push(
                        serde_json::to_value(source.trace())
                            .map_err(|_| PlanError::InvalidHistory)?,
                    );
                }
                messages.push(Message::User(SUMMARY_TASK.into()));
                let plan = Generation {
                    request: ModelRequest {
                        model: agent.model_name.clone(),
                        messages,
                        temperature: agent.definition.spec.options.temperature,
                        max_output_tokens: Some(job.output_limit),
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
                *pending = Some(call.request_id.clone());
                call.collect_summary(&estimator, job.output_limit).await
            })
            .await
            .map_err(|error| match error {
                PlanError::ContextOverflow => Error::new(
                    ErrorCode::ContextOverflow,
                    "history cannot be reduced within the context budget",
                ),
                _ => failed(),
            })?
            .ok_or_else(failed)?;

        let session = self.turn.session;
        let turn = self.id();
        self.turn
            .workspace
            .run(move |owner| {
                owner.complete_summary(session, turn, summary.completion(), &summary.draft)
            })
            .await
            .map_err(|_| failed())?;
        *pending = None;
        Ok(())
    }
}

impl PreparedCall<'_> {
    /// Never publish intermediate summary output as an assistant reply.
    async fn collect_summary(
        self,
        estimator: &(dyn TokenEstimate + Sync),
        limit: u64,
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
        let mut stopped = false;
        use GenerationEvent::*;
        while let Some(event) = stream
            .next_event()
            .await
            .map_err(|_| PlanError::SummaryFailed)?
        {
            match event {
                Text(delta) => {
                    let delta = self
                        .stages
                        .output(delta)
                        .map_err(|_| PlanError::SummaryFailed)?;
                    text.push_str(&delta);
                    if estimator.estimate_message(&text) > limit {
                        return Err(PlanError::SummaryFailed);
                    }
                }
                Usage(counts) => usage = Some(counts),
                Finish(FinishReason::Stop) => stopped = true,
                Done if stopped => {
                    return Ok(SummaryReply {
                        request_id: self.request_id,
                        text,
                        usage,
                        finish_reason: "stop".into(),
                    });
                }
                Reasoning(text) => self
                    .turn
                    .turn
                    .persist(text, true)
                    .await
                    .map_err(|_| PlanError::SummaryFailed)?,
                _ => return Err(PlanError::SummaryFailed),
            }
        }
        Err(PlanError::SummaryFailed)
    }
}
