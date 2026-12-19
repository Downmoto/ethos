//! Deterministic selection. Only a complete plan is eligible for dispatch.

use crate::{SummaryRange, TokenEstimate, source::*};
use ethos_domain::workspace::turn::TurnId;
use serde::Serialize;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Included,
    OriginalInput,
    RejectedOverflow,
    CancelledInput,
    PartialOutput,
    Duplicate,
    HistoricalInstruction,
    Reasoning,
    Stale,
    Disabled,
    Superseded,
    Summarised,
    AgedReceipt,
    BudgetReceipt,
    OptionalOverflow,
}

#[derive(Debug, Serialize)]
#[non_exhaustive]
pub struct Trace<'a> {
    pub scope: Scope,
    pub id: &'a str,
    pub revision: &'a str,
    #[serde(serialize_with = "optional_turn")]
    pub origin_turn: Option<TurnId>,
    pub events: &'a [u64],
    pub kind: Kind,
    pub authority: Authority,
    pub retention: Retention,
    pub current: bool,
    pub tokens: u64,
    pub decision: Decision,
    pub selected_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consuming_request: Option<&'a str>,
}

/// One source and its decision. Only selected content is exposed to adapters.
pub struct ContextSource<'a> {
    trace: Trace<'a>,
    content: Content<'a>,
    aged: bool,
}

// Omitted records may contain raw input or provider reasoning.
impl std::fmt::Debug for ContextSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.trace.fmt(f)
    }
}

#[derive(Debug)]
pub struct ContextPlan<'a> {
    provider: &'a str,
    model: &'a str,
    items: Vec<ContextSource<'a>>,
    input_tokens: u64,
}

impl<'a> ContextPlan<'a> {
    pub fn provider(&self) -> &'a str {
        self.provider
    }
    pub fn model(&self) -> &'a str {
        self.model
    }
    pub fn input_tokens(&self) -> u64 {
        self.input_tokens
    }
    pub fn sources(&self) -> impl Iterator<Item = &ContextSource<'a>> {
        self.items.iter().filter(|s| {
            matches!(
                s.trace.decision,
                Decision::Included | Decision::AgedReceipt | Decision::BudgetReceipt
            )
        })
    }
    pub fn trace(&self) -> impl ExactSizeIterator<Item = &Trace<'a>> {
        self.items.iter().map(|s| &s.trace)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PlanError {
    ScopeMismatch,
    InvalidHistory,
    InvalidChain,
    SummaryFailed,
    ContextOverflow,
    /// Rebuild from the durable history after compacting older complete turns.
    NeedsSummary {
        excess_tokens: u64,
        eligible_ranges: Vec<SummaryRange>,
    },
}

impl<'a, T> Record<'a, T> {
    fn item(
        &self,
        kind: Kind,
        turn: Option<TurnId>,
        retention: Retention,
        content: Content<'a>,
        decision: Decision,
    ) -> ContextSource<'a> {
        let authority = match kind {
            Kind::System | Kind::Security | Kind::SummaryTask => Authority::System,
            Kind::Agent | Kind::Capability => Authority::Agent,
            Kind::Effective | Kind::Original => Authority::User,
            Kind::Final | Kind::Delta => Authority::Assistant,
            Kind::ActiveChain | Kind::Reasoning => Authority::Provider,
            _ => Authority::Data,
        };
        ContextSource {
            trace: Trace {
                scope: self.scope,
                id: self.id,
                revision: self.revision,
                events: self.events,
                origin_turn: turn,
                kind,
                authority,
                retention,
                current: !matches!(
                    decision,
                    Decision::HistoricalInstruction | Decision::Stale | Decision::Superseded
                ),
                tokens: 0,
                selected_tokens: 0,
                consuming_request: match content {
                    Content::Exchange(tool) => match tool.state() {
                        ToolState::Consumed { request_id } => Some(request_id),
                        _ => None,
                    },
                    _ => None,
                },
                decision,
            },
            content,
            aged: false,
        }
    }
}

impl<'a> ContextSource<'a> {
    pub fn trace(&self) -> &Trace<'a> {
        &self.trace
    }
    pub fn content(&self) -> Content<'a> {
        self.content
    }
    pub fn kind(&self) -> Kind {
        if matches!(self.content, Content::Receipt(_)) {
            Kind::Receipt
        } else {
            self.trace.kind
        }
    }
    pub fn authority(&self) -> Authority {
        self.trace.authority
    }

    fn receipt(&self) -> Option<ToolReceipt<'a>> {
        let Content::Exchange(exchange) = self.content else {
            return None;
        };
        let receipt = exchange.receipt?;
        (self.trace.kind == Kind::CompletedTool
            && self.trace.decision == Decision::Included
            && receipt.events == self.trace.events)
            .then_some(receipt)
    }

    fn reduce(&mut self, reason: Decision, estimator: &dyn TokenEstimate) {
        let Some(receipt) = self.receipt() else {
            return;
        };
        let tokens = estimator.estimate_receipt(&receipt);
        if reason == Decision::BudgetReceipt && tokens >= self.trace.tokens {
            return;
        }
        self.content = Content::Receipt(receipt);
        self.trace.decision = reason;
        self.trace.selected_tokens = tokens;
    }
}

impl<'a> ContextRequest<'a> {
    fn instruction(&self, kind: Kind, i: Instruction<'a>) -> ContextSource<'a> {
        Record {
            scope: self.scope,
            id: i.id,
            revision: i.revision,
            events: &[],
            value: i.text,
        }
        .item(
            kind,
            Some(self.turn),
            Retention::Required,
            Content::Text(i.text),
            Decision::Included,
        )
    }

    fn instructions(&self) -> Vec<ContextSource<'a>> {
        let agent = self.agent.instructions.map(|text| Instruction {
            id: self.agent.id,
            revision: self.agent.revision,
            text,
        });
        [
            (Kind::System, self.system),
            (Kind::Security, Some(self.security)),
            (Kind::Agent, agent),
        ]
        .into_iter()
        .filter_map(|(kind, i)| i.map(|i| self.instruction(kind, i)))
        .collect()
    }

    /// The summary prompt and trailing task surround the selected history.
    pub fn summary_instructions(
        &self,
        estimator: &dyn TokenEstimate,
        task: &'a str,
    ) -> (Vec<ContextSource<'a>>, ContextSource<'a>) {
        let mut prefix = self.instructions();
        let instruction = |id, text| Instruction {
            id,
            text,
            revision: crate::SUMMARY_PROMPT_REVISION,
        };
        prefix.push(self.instruction(
            Kind::System,
            instruction("summary-prompt", crate::SUMMARY_PROMPT),
        ));
        let mut suffix = self.instruction(Kind::SummaryTask, instruction("summary-task", task));
        for source in prefix.iter_mut().chain([&mut suffix]) {
            let Content::Text(text) = source.content else {
                unreachable!()
            };
            let tokens = estimator.estimate_message(text);
            source.trace.tokens = tokens;
            source.trace.selected_tokens = tokens;
        }
        (prefix, suffix)
    }

    /// Build from a fresh read-only snapshot. A budget shortfall never yields a partial plan.
    pub fn build(&self, estimator: &dyn TokenEstimate) -> Result<ContextPlan<'a>, PlanError> {
        let (plan, excess) = self.evaluate(estimator)?;
        if excess > 0 {
            return Err(PlanError::NeedsSummary {
                excess_tokens: excess,
                eligible_ranges: self.eligible_ranges()?,
            });
        }
        Ok(plan)
    }

    pub(crate) fn evaluate(
        &self,
        estimator: &dyn TokenEstimate,
    ) -> Result<(ContextPlan<'a>, u64), PlanError> {
        let mut items = self.instructions();
        for (kind, candidates) in [
            (Kind::Capability, self.capabilities),
            (Kind::Project, self.project),
            (Kind::Memory, self.memory),
        ] {
            for candidate in candidates {
                let record = &candidate.source;
                let retention = if kind == Kind::Capability {
                    Retention::Required
                } else {
                    Retention::Optional
                };
                let decision = if candidate.current_revision != Some(record.revision) {
                    Decision::Stale
                } else if kind == Kind::Capability && !self.agent.capabilities.contains(&record.id)
                {
                    Decision::Disabled
                } else {
                    Decision::Included
                };
                items.push(record.item(
                    kind,
                    None,
                    retention,
                    Content::Text(record.value),
                    decision,
                ));
            }
        }
        self.history(&mut items)?;
        if items.iter().any(|s| s.trace.scope != self.scope) {
            return Err(PlanError::ScopeMismatch);
        }
        fit(items, self, estimator)
    }

    fn history(&self, items: &mut Vec<ContextSource<'a>>) -> Result<(), PlanError> {
        let Some((current, prior)) = self.turns.split_last() else {
            return Err(PlanError::InvalidHistory);
        };
        if current.id != self.turn
            || current.state != State::Active
            || prior.iter().any(|t| t.state == State::Active)
        {
            return Err(PlanError::InvalidHistory);
        }
        let covered = self.select_summaries(items)?;
        let mut remaining = prior.iter().filter(|t| t.state == State::Completed).count();
        let mut latest = None;
        for (turn, summarised) in self.turns.iter().zip(covered) {
            if turn.state == State::Completed {
                remaining -= 1;
            }
            turn.normalise(items, &mut latest, summarised, remaining)?;
        }
        self.append_chain(items)?;
        items.push(latest.ok_or(PlanError::InvalidHistory)?);
        Ok(())
    }

    fn select_summaries(&self, items: &mut Vec<ContextSource<'a>>) -> Result<Vec<bool>, PlanError> {
        let indices: HashMap<_, _> = self
            .turns
            .iter()
            .enumerate()
            .map(|(i, t)| (t.id, i))
            .collect();
        if indices.len() != self.turns.len() {
            return Err(PlanError::InvalidHistory);
        }
        let mut covered = vec![false; self.turns.len()];
        let mut summaries = Vec::new();
        let mut summary_ids = HashSet::new();
        for summary in self.summaries {
            if summary.source.id.trim().is_empty() || !summary_ids.insert(summary.source.id) {
                return Err(PlanError::InvalidHistory);
            }
            let record = &summary.source;
            let item = record.item(
                Kind::Summary,
                None,
                Retention::History,
                Content::Text(record.value),
                if summary.superseded {
                    Decision::Superseded
                } else {
                    Decision::Included
                },
            );
            if summary.superseded {
                items.push(item);
                continue;
            }
            let first = *indices
                .get(&summary.first_turn)
                .ok_or(PlanError::InvalidHistory)?;
            let last = *indices
                .get(&summary.last_turn)
                .ok_or(PlanError::InvalidHistory)?;
            if record.value.trim().is_empty()
                || first > last
                || last >= self.turns.len()
                || covered[first..=last].contains(&true)
                || self.turns[first..=last].iter().any(|t| !t.eligible())
            {
                return Err(PlanError::InvalidHistory);
            }
            covered[first..=last].fill(true);
            summaries.push((first, item));
        }
        summaries.sort_by_key(|(index, _)| *index);
        items.extend(summaries.into_iter().map(|(_, s)| s));

        Ok(covered)
    }

    fn append_chain(&self, items: &mut Vec<ContextSource<'a>>) -> Result<(), PlanError> {
        if let Some(chain) = &self.chain {
            if chain.provider != self.provider
                || chain.model != self.model
                || chain.turn != self.turn
            {
                return Err(PlanError::InvalidChain);
            }
            let mut item = chain.source.item(
                Kind::ActiveChain,
                Some(self.turn),
                Retention::Required,
                Content::Opaque(chain.source.value),
                Decision::Included,
            );
            item.trace.tokens = chain.tokens;
            items.push(item);
        }
        Ok(())
    }
}

impl<'a> Turn<'a> {
    fn normalise(
        &self,
        items: &mut Vec<ContextSource<'a>>,
        latest: &mut Option<ContextSource<'a>>,
        summarised: bool,
        remaining: usize,
    ) -> Result<(), PlanError> {
        let active = self.state == State::Active;
        let completed = self.state == State::Completed;

        let mut input = false;
        let mut output = false;
        let mut interrupted = false;
        for record in self.events {
            if record.events.is_empty() {
                return Err(PlanError::InvalidHistory);
            }
            use Decision::*;
            use Event::*;
            use Retention::*;
            let (kind, retention, content, mut reason) = match record.value {
                Omitted(kind, tokens) => {
                    let (kind, retention, decision) = match kind {
                        HistoryKind::Original => (Kind::Original, Audit, OriginalInput),
                        HistoryKind::Delta => (Kind::Delta, Audit, PartialOutput),
                        HistoryKind::Reasoning => (Kind::Reasoning, Audit, Decision::Reasoning),
                        HistoryKind::Effective if self.state == State::Cancelled => {
                            (Kind::Effective, Audit, CancelledInput)
                        }
                        HistoryKind::Effective if self.state == State::Overflow => {
                            (Kind::Effective, History, RejectedOverflow)
                        }
                        HistoryKind::Effective if summarised => {
                            input = true;
                            (Kind::Effective, History, Summarised)
                        }
                        HistoryKind::Final if summarised => {
                            output = true;
                            (Kind::Final, History, Summarised)
                        }
                        _ => return Err(PlanError::InvalidHistory),
                    };
                    (kind, retention, Content::Estimate(tokens), decision)
                }
                Original(s) => (Kind::Original, Audit, Content::Text(s), OriginalInput),
                Delta(s) => (Kind::Delta, Audit, Content::Text(s), PartialOutput),
                Event::Reasoning(s) => (
                    Kind::Reasoning,
                    Audit,
                    Content::Text(s),
                    Decision::Reasoning,
                ),
                Instruction(s) => (
                    Kind::PriorInstruction,
                    Audit,
                    Content::Text(s),
                    HistoricalInstruction,
                ),
                Effective(s) if self.state == State::Cancelled => {
                    (Kind::Effective, Audit, Content::Text(s), CancelledInput)
                }
                Effective(s) => (
                    Kind::Effective,
                    if active { Required } else { History },
                    Content::Text(s),
                    if self.state == State::Overflow {
                        RejectedOverflow
                    } else if std::mem::replace(&mut input, true) {
                        Duplicate
                    } else {
                        Included
                    },
                ),
                Final(s) => (
                    Kind::Final,
                    History,
                    Content::Text(s),
                    if !completed {
                        PartialOutput
                    } else if std::mem::replace(&mut output, true) {
                        Duplicate
                    } else {
                        Included
                    },
                ),
                Interrupted => {
                    if self.state != State::Interrupted || interrupted {
                        return Err(PlanError::InvalidHistory);
                    }
                    interrupted = true;
                    (
                        Kind::Interrupted,
                        History,
                        Content::Text("[Turn interrupted]"),
                        Included,
                    )
                }
                Tool(exchange) => {
                    if active || !matches!(exchange.state(), ToolState::Consumed { .. }) {
                        (
                            Kind::ActiveTool,
                            Required,
                            Content::Exchange(exchange),
                            Included,
                        )
                    } else {
                        (
                            Kind::CompletedTool,
                            History,
                            Content::Exchange(exchange),
                            Included,
                        )
                    }
                }
            };
            if summarised && reason == Included {
                reason = Summarised;
            }
            let mut selection = record.item(kind, Some(self.id), retention, content, reason);
            if active && kind == Kind::Effective && reason == Included {
                *latest = Some(selection);
                continue;
            }
            // The current request follows the next two completed turns once both are durable.
            if completed && remaining >= 2 {
                selection.aged = kind == Kind::CompletedTool;
            }
            items.push(selection);
        }
        if completed && (!input || !output) || self.state == State::Interrupted && !interrupted {
            return Err(PlanError::InvalidHistory);
        }

        Ok(())
    }
}

fn fit<'a>(
    mut items: Vec<ContextSource<'a>>,
    request: &ContextRequest<'a>,
    estimator: &dyn TokenEstimate,
) -> Result<(ContextPlan<'a>, u64), PlanError> {
    let budget = request.input_budget_tokens;
    let mut required = estimator.request_overhead();
    let mut history = 0u64;
    for selection in &mut items {
        let trace = &mut selection.trace;
        trace.tokens = match selection.content {
            Content::Estimate(tokens) => tokens,
            Content::Text(text) => estimator.estimate_message(text),
            Content::Exchange(exchange) => estimator.estimate_exchange(&exchange),
            Content::Receipt(receipt) => estimator.estimate_receipt(&receipt),
            Content::Opaque(_) => trace.tokens,
        };
        if trace.decision == Decision::Included {
            trace.selected_tokens = trace.tokens;
        }
        if selection.aged {
            selection.reduce(Decision::AgedReceipt, estimator);
        }
        let total = match selection.trace.retention {
            Retention::Required => &mut required,
            Retention::History => &mut history,
            _ => continue,
        };
        *total = total
            .checked_add(selection.trace.selected_tokens)
            .ok_or(PlanError::ContextOverflow)?;
    }
    let available = budget
        .checked_sub(required)
        .ok_or(PlanError::ContextOverflow)?;
    for selection in &mut items {
        if history <= available {
            break;
        }
        let before = selection.trace.selected_tokens;
        selection.reduce(Decision::BudgetReceipt, estimator);
        history -= before - selection.trace.selected_tokens;
    }
    let excess = history.saturating_sub(available);
    let mut input_tokens = required
        .checked_add(history)
        .ok_or(PlanError::ContextOverflow)?;
    for selection in &mut items {
        if selection.trace.retention == Retention::Optional
            && selection.trace.decision == Decision::Included
        {
            if excess == 0 && selection.trace.selected_tokens <= budget - input_tokens {
                input_tokens += selection.trace.selected_tokens;
            } else {
                selection.trace.decision = Decision::OptionalOverflow;
                selection.trace.selected_tokens = 0;
            }
        }
    }
    Ok((
        ContextPlan {
            provider: request.provider,
            model: request.model,
            items,
            input_tokens,
        },
        excess,
    ))
}
