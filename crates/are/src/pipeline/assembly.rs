//! Assemble a generation request from the admitted definition and fresh session history.

use super::PreparingTurn;
use crate::budget::{self, RequestBudget};
use context::{
    AgentSnapshot, Content, ContextRequest, Event, Instruction, Kind, PlanError, Record, Scope,
    Summary, SummaryRange, Turn,
};
use ethos_core::{Error, ErrorCode};
use ethos_domain::workspace::turn::{HistoryContent, TurnUpdate};
use model_provider::generation::{Message, ModelRequest};
use serde_json::Value;

/// A shortfall requires compaction and a fresh build before dispatch.
pub enum Assembly {
    Ready(Box<Generation>),
    NeedsSummary {
        excess_tokens: u64,
        eligible_ranges: Vec<SummaryRange>,
    },
}

/// The original assembly, before outbound middleware and final validation.
pub struct Generation {
    pub request: ModelRequest,
    pub budget: RequestBudget,
    pub sources: Vec<Value>,
    pub input_tokens: u64,
}

impl PreparingTurn {
    /// Supply current policy on each build, including rebuilds after compaction.
    pub async fn assemble(
        &self,
        system: Option<Instruction<'_>>,
        security: Instruction<'_>,
    ) -> Result<Assembly, Error> {
        let result = self.build(system, security, async |_| Ok(())).await;
        self.fail_on_error(result, None).await
    }

    pub(super) async fn fail_on_error<T>(
        &self,
        result: Result<T, Error>,
        pending: Option<String>,
    ) -> Result<T, Error> {
        if let Err(error) = &result {
            let code = error.code.as_str();
            let session = self.turn.session;
            let id = self.id();
            self.turn
                .workspace
                .run(move |owner| {
                    owner.update_turn(
                        session,
                        id,
                        TurnUpdate::FailPreparation {
                            code,
                            request_id: pending.as_deref(),
                        },
                    )
                })
                .await?;
        }
        result
    }

    pub(super) async fn build(
        &self,
        system: Option<Instruction<'_>>,
        security: Instruction<'_>,
        on_shortfall: impl AsyncFnOnce(&ContextRequest<'_>) -> Result<(), Error>,
    ) -> Result<Assembly, Error> {
        let agent = self.agent();
        let options = &agent.definition.spec.options;
        let required = [
            system.map(|i| i.text),
            Some(security.text),
            options.instructions.as_deref(),
            Some(self.effective_input()),
        ];
        let budget = budget::resolve(&agent.limits, options, required.into_iter().flatten())?;

        let session = self.turn.session;
        let id = self.id();
        let (session, history, summaries) = self
            .turn
            .workspace
            .run(move |owner| {
                Ok((
                    owner.session(session)?,
                    owner.turn_history(session, id)?,
                    owner.summaries(session)?,
                ))
            })
            .await?;
        let scope = Scope {
            workspace: session.workspace_id,
            project: session.project_id,
            session: session.id,
        };
        let ids: Vec<_> = history
            .iter()
            .map(|event| format!("event:{}", event.sequence))
            .collect();
        let records: Vec<_> = history
            .iter()
            .zip(&ids)
            .map(|(event, id)| Record {
                scope,
                id: id.as_str(),
                revision: id.as_str(),
                events: std::slice::from_ref(&event.sequence),
                value: match &event.content {
                    HistoryContent::Original(text) => Event::Original(text),
                    HistoryContent::Effective(text) => Event::Effective(text),
                    HistoryContent::Delta(text) => Event::Delta(text),
                    HistoryContent::Reasoning(text) => Event::Reasoning(text),
                    HistoryContent::Final(text) => Event::Final(text),
                    HistoryContent::Interrupted => Event::Interrupted,
                },
            })
            .collect();
        let mut remaining = records.as_slice();
        let turns: Vec<_> = history
            .chunk_by(|a, b| a.turn == b.turn)
            .map(|group| {
                let (events, rest) = remaining.split_at(group.len());
                remaining = rest;
                Turn {
                    id: group[0].turn,
                    state: group[0].state,
                    events,
                }
            })
            .collect();
        let ranges: Vec<_> = summaries
            .iter()
            .map(|s| [s.first_sequence, s.last_sequence])
            .collect();
        let summaries: Vec<_> = summaries
            .iter()
            .zip(&ranges)
            .map(|(s, events)| Summary {
                source: Record {
                    scope,
                    id: &s.id,
                    revision: &s.draft.prompt_revision,
                    events,
                    value: &s.draft.text,
                },
                first_turn: s.draft.first,
                last_turn: s.draft.last,
                superseded: s.superseded_by.is_some(),
            })
            .collect();
        let request = ContextRequest {
            scope,
            turn: id,
            provider: agent.provider.id().as_str(),
            model: &agent.model_name,
            input_budget_tokens: budget.input_budget_tokens,
            system,
            security,
            agent: AgentSnapshot {
                id: &agent.definition.id.to_string(),
                revision: &agent.definition.revision.to_string(),
                instructions: options.instructions.as_deref(),
                capabilities: &[],
            },
            capabilities: &[],
            project: &[],
            memory: &[],
            summaries: &summaries,
            turns: &turns,
            chain: None,
        };
        let plan = match request.build(budget.estimator()) {
            Ok(plan) => plan,
            Err(PlanError::NeedsSummary {
                excess_tokens,
                eligible_ranges,
            }) => {
                on_shortfall(&request).await?;
                return Ok(Assembly::NeedsSummary {
                    excess_tokens,
                    eligible_ranges,
                });
            }
            Err(PlanError::ContextOverflow) => {
                return Err(Error::new(
                    ErrorCode::ContextOverflow,
                    "conversation exceeds the available input budget",
                ));
            }
            Err(_) => {
                return Err(Error::new(
                    ErrorCode::InvalidConfig,
                    "invalid conversation snapshot",
                ));
            }
        };
        let generation = Generation::from_plan(&plan, budget, options.temperature)?;
        Ok(Assembly::Ready(Box::new(generation)))
    }
}

impl Generation {
    fn from_plan(
        plan: &context::ContextPlan<'_>,
        budget: RequestBudget,
        temperature: Option<f64>,
    ) -> Result<Self, Error> {
        let messages = plan.sources().map(message).collect::<Result<_, Error>>()?;
        let sources = plan
            .trace()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|_| Error::new(ErrorCode::InvalidConfig, "cannot encode context trace"))?;
        Ok(Self {
            request: ModelRequest {
                model: plan.model().to_owned(),
                messages,
                temperature,
                max_output_tokens: Some(budget.output_tokens),
                tools: Vec::new(),
            },
            budget,
            sources,
            input_tokens: plan.input_tokens(),
        })
    }
}

fn unsupported() -> Error {
    Error::new(
        ErrorCode::InvalidRequest,
        "unsupported context source for text generation",
    )
}

pub(super) fn message(source: &context::ContextSource<'_>) -> Result<Message, Error> {
    let Content::Text(text) = source.content() else {
        return Err(unsupported());
    };
    Ok(match source.kind() {
        Kind::System | Kind::Security | Kind::Agent => Message::System(text.into()),
        Kind::Effective => Message::User(text.into()),
        Kind::Final | Kind::Summary | Kind::Interrupted => Message::Assistant {
            content: Some(text.into()),
            tool_calls: Vec::new(),
        },
        _ => return Err(unsupported()),
    })
}
