use context::*;

use ethos_domain::workspace::{project::ProjectId, turn::TurnId};

fn scope() -> Scope {
    Scope {
        workspace: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
        project: ProjectId::Default,
        session: "00000000-0000-0000-0000-000000000002".parse().unwrap(),
    }
}

fn turn(n: usize) -> TurnId {
    format!("00000000-0000-0000-0000-{n:012}").parse().unwrap()
}

fn record<T>(id: &'static str, value: T) -> Record<'static, T> {
    Record {
        scope: scope(),
        id,
        revision: "v1",
        events: &[1, 2],
        value,
    }
}

fn active<'a>(events: &'a [Record<'a, Event<'a>>]) -> Turn<'a> {
    Turn {
        id: turn(0),
        state: State::Active,
        events,
    }
}

fn request<'a>(turns: &'a [Turn<'a>]) -> ContextRequest<'a> {
    ContextRequest {
        scope: scope(),
        turn: turn(0),
        provider: "first",
        model: "m",
        input_budget_tokens: 4096,
        system: None,
        security: Instruction {
            id: "policy",
            revision: "r1",
            text: "rules",
        },
        agent: AgentSnapshot {
            id: "agent",
            revision: "admitted",
            instructions: Some("guide"),
            capabilities: &["files"],
        },
        capabilities: &[],
        project: &[],
        memory: &[],
        summaries: &[],
        turns,
        chain: None,
    }
}

fn kinds(plan: &ContextPlan<'_>) -> Vec<Kind> {
    plan.sources().map(|s| s.kind()).collect()
}

#[test]
fn rebuilds_current_instructions_and_excludes_stale_or_private_history() {
    let old = [
        record("raw", Event::Original("private raw input")),
        record("input", Event::Effective("visible")),
        record("duplicate", Event::Effective("visible")),
        record("stale", Event::Instruction("deleted rule")),
        record("thought", Event::Reasoning("secret reasoning")),
        record("delta", Event::Delta("partial")),
        record("final", Event::Final("answer")),
        record("repeat", Event::Final("answer")),
    ];
    let interrupted = [
        record("input2", Event::Effective("stopped")),
        record("partial", Event::Delta("unfinished")),
        record("stop", Event::Interrupted),
    ];
    let failed = [record("failed", Event::Original("preprocessing failed"))];
    let now = [record("latest", Event::Effective("latest request"))];
    let turns = [
        Turn {
            id: turn(1),
            state: State::Completed,
            events: &old,
        },
        Turn {
            id: turn(2),
            state: State::Interrupted,
            events: &interrupted,
        },
        Turn {
            id: turn(3),
            state: State::Failed,
            events: &failed,
        },
        active(&now),
    ];
    let caps = [
        Candidate {
            source: record("files", "old files"),
            current_revision: Some("v2"),
        },
        Candidate {
            source: record("shell", "disabled"),
            current_revision: Some("v1"),
        },
    ];
    let project = [Candidate {
        source: record("file", "deleted"),
        current_revision: None,
    }];
    let memory = [Candidate {
        source: record("note", "memory"),
        current_revision: Some("v1"),
    }];
    let mut req = request(&turns);
    req.capabilities = &caps;
    req.project = &project;
    req.memory = &memory;
    req.system = Some(Instruction {
        id: "system",
        revision: "first",
        text: "old",
    });
    let initial = req.build(&ByteEstimate).unwrap();
    assert_eq!(
        kinds(&initial),
        [
            Kind::System,
            Kind::Security,
            Kind::Agent,
            Kind::Memory,
            Kind::Effective,
            Kind::Final,
            Kind::Effective,
            Kind::Interrupted,
            Kind::Effective
        ]
    );
    req.system = None;
    req.security = Instruction {
        id: "policy",
        revision: "r2",
        text: "changed",
    };
    let plan = req.build(&ByteEstimate).unwrap();
    assert_eq!(plan.sources().next().unwrap().trace().revision, "r2");
    assert_eq!(plan.sources().nth(1).unwrap().trace().revision, "admitted");
    assert_eq!(
        plan.trace().len(),
        2 + caps.len()
            + project.len()
            + memory.len()
            + old.len()
            + interrupted.len()
            + failed.len()
            + now.len()
    );
    assert_eq!(
        plan.trace()
            .filter(|t| t.decision == Decision::Stale)
            .count(),
        2
    );
    let trace = serde_json::to_string(&plan.trace().collect::<Vec<_>>()).unwrap();
    for secret in [
        "private raw input",
        "secret reasoning",
        "deleted rule",
        "latest request",
        "preprocessing failed",
    ] {
        assert!(!trace.contains(secret));
    }
    req.system = Some(Instruction {
        id: "system",
        revision: "third",
        text: "new",
    });
    assert_eq!(
        req.build(&ByteEstimate)
            .unwrap()
            .sources()
            .next()
            .unwrap()
            .trace()
            .revision,
        "third"
    );
}

fn exchange<'a>(result: Option<&'a str>) -> Event<'a> {
    let tool = Exchange::new("patch", "c", "{}", result).unwrap();
    let tool = if result.is_some() {
        tool.consumed_by("request").unwrap()
    } else {
        tool
    };
    Event::Tool(tool.with_receipt(receipt("c")))
}

fn receipt(id: &str) -> ToolReceipt<'_> {
    ToolReceipt {
        tool: "patch",
        call_id: id,
        success: true,
        outcome: "ok",
        effect: "edit",
        references: &["file"],
        events: &[1, 2],
    }
}

#[test]
fn keeps_exchanges_for_two_following_turns_and_reduces_early_only_under_pressure() {
    let result = "x".repeat(500);
    let tool = [
        record("ask", Event::Effective("edit")),
        record("call", exchange(Some(&result))),
        record("done", Event::Final("ok")),
    ];
    let later = [
        record("q", Event::Effective("?")),
        record("a", Event::Final("!")),
    ];
    let now = [record("current", Event::Effective("next"))];
    for count in 0..=2 {
        let mut turns = vec![Turn {
            id: turn(5),
            state: State::Completed,
            events: &tool,
        }];
        for id in [turn(6), turn(7)].into_iter().take(count) {
            turns.push(Turn {
                id,
                state: State::Completed,
                events: &later,
            });
        }
        turns.push(active(&now));
        let mut req = request(&turns);
        let plan = req.build(&ByteEstimate).unwrap();
        assert_eq!(kinds(&plan).contains(&Kind::Receipt), count == 2);
        assert_eq!(kinds(&plan).contains(&Kind::CompletedTool), count < 2);
        req.input_budget_tokens = 256;
        let small = req.build(&ByteEstimate).unwrap();
        let receipt = small.sources().find(|s| s.kind() == Kind::Receipt).unwrap();
        assert_eq!(receipt.authority(), Authority::Data);
        let trace = small.trace().find(|t| t.id == "call").unwrap();
        assert_eq!(trace.events, &[1, 2]);
        assert_eq!(
            trace.decision,
            if count == 2 {
                Decision::AgedReceipt
            } else {
                Decision::BudgetReceipt
            }
        );
        assert!(small.input_tokens() <= 256);
    }
}

#[test]
fn active_exchange_and_opaque_chain_are_mandatory_and_provider_bound() {
    let events = [
        record("ask", Event::Effective("go")),
        record("pending", exchange(None)),
    ];
    let turns = [active(&events)];
    let mut req = request(&turns);
    req.chain =
        Some(ActiveChain::new("first", "m", turn(0), record("opaque", &[1, 2, 3]), 5).unwrap());
    let plan = req.build(&ByteEstimate).unwrap();
    assert_eq!(
        kinds(&plan),
        [
            Kind::Security,
            Kind::Agent,
            Kind::ActiveTool,
            Kind::ActiveChain,
            Kind::Effective
        ]
    );
    req.input_budget_tokens = plan.input_tokens() - 1;
    assert_eq!(
        req.build(&ByteEstimate).unwrap_err(),
        PlanError::ContextOverflow
    );
    req.provider = "other";
    assert_eq!(
        req.build(&ByteEstimate).unwrap_err(),
        PlanError::InvalidChain
    );
}

#[test]
fn optional_sources_yield_to_history_and_history_requires_compaction() {
    let old = [
        record("ask", Event::Effective("question")),
        record("reply", Event::Final("answer")),
    ];
    let now = [record("latest", Event::Effective("🦫"))];
    let turns = [
        Turn {
            id: turn(4),
            state: State::Completed,
            events: &old,
        },
        active(&now),
    ];
    let mut req = request(&turns);
    req.input_budget_tokens = req.build(&ByteEstimate).unwrap().input_tokens();
    let project = [Candidate {
        source: record("file", "file data"),
        current_revision: Some("v1"),
    }];
    req.project = &project;
    let plan = req.build(&ByteEstimate).unwrap();
    assert!(
        plan.trace()
            .any(|t| t.decision == Decision::OptionalOverflow)
    );
    assert_eq!(plan.sources().last().unwrap().trace().selected_tokens, 12);
    req.input_budget_tokens -= 1;
    assert_eq!(
        req.build(&ByteEstimate).unwrap_err(),
        PlanError::NeedsSummary {
            excess_tokens: 1,
            eligible_ranges: vec![SummaryRange {
                first: turn(4),
                last: turn(4)
            }]
        }
    );
    req.input_budget_tokens = 10;
    assert_eq!(
        req.build(&ByteEstimate).unwrap_err(),
        PlanError::ContextOverflow
    );
}

#[test]
fn active_summary_excludes_raw_turns_and_rejects_overlap() {
    let old = [
        record("ask", Event::Effective("q")),
        record("reply", Event::Final("a")),
    ];
    let now = [record("latest", Event::Effective("new"))];
    let turns = [
        Turn {
            id: turn(4),
            state: State::Completed,
            events: &old,
        },
        active(&now),
    ];
    let summary = |id, superseded| Summary {
        source: record(id, "gist"),
        first_turn: turn(4),
        last_turn: turn(4),
        superseded,
    };
    let summaries = [summary("first", true), summary("second", false)];
    let mut req = request(&turns);
    req.summaries = &summaries;
    let plan = req.build(&ByteEstimate).unwrap();
    assert_eq!(
        kinds(&plan),
        [Kind::Security, Kind::Agent, Kind::Summary, Kind::Effective]
    );
    assert_eq!(
        plan.trace()
            .filter(|t| t.decision == Decision::Summarised)
            .count(),
        2
    );
    let overlap = [summary("first", false), summary("second", false)];
    req.summaries = &overlap;
    assert_eq!(
        req.build(&ByteEstimate).unwrap_err(),
        PlanError::InvalidHistory
    );
}

#[test]
fn rejects_cross_project_data_and_missing_effective_input() {
    let mut foreign = record("other", Event::Effective("secret"));
    foreign.scope.project = "00000000-0000-0000-0000-000000000003".parse().unwrap();
    let events = [foreign];
    let turns = [active(&events)];
    assert_eq!(
        request(&turns).build(&ByteEstimate).unwrap_err(),
        PlanError::ScopeMismatch
    );
    let raw = [record("raw", Event::Original("raw"))];
    assert_eq!(
        request(&[active(&raw)]).build(&ByteEstimate).unwrap_err(),
        PlanError::InvalidHistory
    );
}

#[test]
fn two_adapters_render_the_same_ordered_plan() {
    let events = [record("input", Event::Effective("hello"))];
    let turns = [active(&events)];
    let plan = request(&turns).build(&ByteEstimate).unwrap();
    fn messages(plan: &ContextPlan<'_>) -> Vec<(Authority, String)> {
        plan.sources()
            .map(|s| {
                let Content::Text(text) = s.content() else {
                    panic!("text only")
                };
                (s.authority(), text.to_owned())
            })
            .collect()
    }
    fn prompt(plan: &ContextPlan<'_>) -> String {
        plan.sources()
            .map(|s| match s.content() {
                Content::Text(text) => format!("[{:?}] {text}", s.authority()),
                _ => panic!("text only"),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    assert_eq!(
        messages(&plan),
        [
            (Authority::System, "rules".into()),
            (Authority::Agent, "guide".into()),
            (Authority::User, "hello".into())
        ]
    );
    assert_eq!(prompt(&plan), "[System] rules\n[Agent] guide\n[User] hello");
}

#[test]
fn missing_or_mismatched_receipts_never_replace_tool_output() {
    let text = "x".repeat(512);
    let tool = Exchange::new("patch", "c", "{}", Some(&text))
        .unwrap()
        .consumed_by("request")
        .unwrap();
    for tool in [tool, tool.with_receipt(receipt("different"))] {
        let old = [
            record("ask", Event::Effective("go")),
            record("tool", Event::Tool(tool)),
            record("reply", Event::Final("done")),
        ];
        let now = [record("latest", Event::Effective("more"))];
        let turns = [
            Turn {
                id: turn(4),
                state: State::Completed,
                events: &old,
            },
            active(&now),
        ];
        let mut req = request(&turns);
        assert!(kinds(&req.build(&ByteEstimate).unwrap()).contains(&Kind::CompletedTool));
        req.input_budget_tokens = 128;
        assert!(matches!(
            req.build(&ByteEstimate),
            Err(PlanError::NeedsSummary { .. })
        ));
    }
}

#[test]
fn long_history_is_retained_until_a_lower_limit_requires_a_summary() {
    let old = [
        record("ask", Event::Effective("q")),
        record("reply", Event::Final("a")),
    ];
    let now = [record("latest", Event::Effective("finish"))];
    let mut turns: Vec<_> = (1..=1000)
        .map(turn)
        .map(|id| Turn {
            id,
            state: State::Completed,
            events: &old,
        })
        .collect();
    turns.push(active(&now));
    let mut req = request(&turns);
    req.input_budget_tokens = 100_000;
    let plan = req.build(&ByteEstimate).unwrap();
    assert_eq!(plan.sources().count(), 2003);
    req.input_budget_tokens = plan.input_tokens() - 500;
    assert_eq!(
        req.build(&ByteEstimate).unwrap_err(),
        PlanError::NeedsSummary {
            excess_tokens: 500,
            eligible_ranges: vec![SummaryRange {
                first: turn(1),
                last: turn(1000)
            }]
        }
    );
    req.input_budget_tokens = plan.input_tokens();
    assert_eq!(
        req.build(&ByteEstimate).unwrap().input_tokens(),
        plan.input_tokens()
    );
}

#[test]
fn invalid_exchanges_and_chains_are_rejected_at_construction() {
    assert!(Exchange::new("", "call", "{}", None).is_err());
    assert!(Exchange::new("read", " ", "{}", Some("done")).is_err());
    let empty = record("state", &[] as &[u8]);
    assert!(ActiveChain::new("provider", "model", turn(0), empty, 1).is_err());
    assert!(ActiveChain::new("provider", "model", turn(0), record("state", &[1]), 0).is_err());
}

#[test]
fn injected_estimator_controls_history_receipts_and_zero_cost_mandatory_sources() {
    struct Fixed;
    impl TokenEstimate for Fixed {
        fn request_overhead(&self) -> u64 {
            5
        }
        fn estimate_message(&self, text: &str) -> u64 {
            if text == "latest" { 0 } else { 1 }
        }
        fn estimate_exchange(&self, _: &Exchange<'_>) -> u64 {
            10
        }
        fn estimate_receipt(&self, _: &ToolReceipt<'_>) -> u64 {
            2
        }
        fn name(&self) -> &'static str {
            "fixed"
        }
        fn version(&self) -> u32 {
            2
        }
    }
    let old = [
        record("ask", Event::Effective("edit")),
        record("tool", exchange(Some("ok"))),
        record("reply", Event::Final("done")),
    ];
    let now = [record("latest", Event::Effective("latest"))];
    let turns = [
        Turn {
            id: turn(1),
            state: State::Completed,
            events: &old,
        },
        active(&now),
    ];
    let mut req = request(&turns);
    req.input_budget_tokens = 11;
    let plan = req.build(&Fixed).unwrap();
    assert_eq!(plan.input_tokens(), 11);
    let trace = plan.trace().find(|t| t.id == "tool").unwrap();
    assert_eq!((trace.tokens, trace.selected_tokens), (10, 2));
    assert_eq!(trace.decision, Decision::BudgetReceipt);
    assert_eq!(plan.sources().last().unwrap().kind(), Kind::Effective);
    let json = serde_json::to_value(trace).unwrap();
    assert_eq!(json["origin_turn"], turn(1).to_string());
    assert_eq!(json["scope"]["project"], "default");
    assert_eq!(json["scope"]["session"], scope().session.to_string());
}

#[test]
fn executed_tools_remain_required_until_a_successful_request_consumes_them() {
    let pending = Exchange::new("patch", "c", "{}", None).unwrap();
    assert_eq!(pending.state(), ToolState::Requested);
    assert!(pending.consumed_by("response").is_err());
    let text = "x".repeat(500);
    let executed = Exchange::new("patch", "c", "{}", Some(&text))
        .unwrap()
        .with_receipt(receipt("c"));
    assert_eq!(executed.state(), ToolState::Executed);
    assert!(executed.consumed_by(" ").is_err());
    let consumed = executed.consumed_by("response").unwrap();
    assert_eq!(
        consumed.state(),
        ToolState::Consumed {
            request_id: "response"
        }
    );
    assert!(consumed.consumed_by("other").is_err());
    for (tool, protected) in [(executed, true), (consumed, false)] {
        let events = [
            record("q", Event::Effective("edit")),
            record("tool", Event::Tool(tool)),
            record("a", Event::Final("ok")),
        ];
        let now = [record("latest", Event::Effective("go"))];
        let turns = [
            Turn {
                id: turn(1),
                state: State::Completed,
                events: &events,
            },
            active(&now),
        ];
        let mut req = request(&turns);
        req.input_budget_tokens = 160;
        if protected {
            assert_eq!(
                req.build(&ByteEstimate).unwrap_err(),
                PlanError::ContextOverflow
            );
        } else {
            assert!(kinds(&req.build(&ByteEstimate).unwrap()).contains(&Kind::Receipt));
        }
    }
}

#[test]
fn only_completed_ranges_are_candidates_and_interruption_only_history_overflows() {
    let interrupted = [
        record("q", Event::Effective("stopped")),
        record("interrupt", Event::Interrupted),
    ];
    let old = [
        record("q", Event::Effective("question")),
        record("a", Event::Final("answer")),
    ];
    let now = [record("latest", Event::Effective("go"))];
    let turns = [
        Turn {
            id: turn(1),
            state: State::Completed,
            events: &old,
        },
        Turn {
            id: turn(2),
            state: State::Interrupted,
            events: &interrupted,
        },
        Turn {
            id: turn(3),
            state: State::Completed,
            events: &old,
        },
        active(&now),
    ];
    let mut req = request(&turns);
    req.input_budget_tokens = 75;
    let PlanError::NeedsSummary {
        eligible_ranges, ..
    } = req.build(&ByteEstimate).unwrap_err()
    else {
        panic!()
    };
    assert_eq!(
        eligible_ranges,
        [
            SummaryRange {
                first: turn(1),
                last: turn(1)
            },
            SummaryRange {
                first: turn(3),
                last: turn(3)
            }
        ]
    );
    let only = [
        Turn {
            id: turn(2),
            state: State::Interrupted,
            events: &interrupted,
        },
        active(&now),
    ];
    req.turns = &only;
    assert_eq!(
        req.build(&ByteEstimate).unwrap_err(),
        PlanError::ContextOverflow
    );
}

fn reply(n: usize, text: &str) -> SummaryReply {
    SummaryReply {
        request_id: format!("summary-{n}"),
        text: text.into(),
        finish_reason: "stop".into(),
        usage: None,
    }
}

#[tokio::test]
async fn compaction_merges_adjacent_chunks_after_rechecking_each_commit() {
    let old = [
        record("raw", Event::Original("private")),
        record("q", Event::Effective("abcdef")),
        record("reasoning", Event::Reasoning("private")),
        record("a", Event::Final("abcdef")),
    ];
    let now = [record("latest", Event::Effective("go"))];
    let turns = [
        Turn {
            id: turn(1),
            state: State::Completed,
            events: &old,
        },
        Turn {
            id: turn(2),
            state: State::Completed,
            events: &old,
        },
        active(&now),
    ];
    let mut req = request(&turns);
    req.input_budget_tokens = 48; // 36 mandatory plus one short summary
    let calls = std::cell::Cell::new(0);
    let commits = std::cell::Cell::new(0);
    let summaries = req
        .compact(
            &ByteEstimate,
            28,
            12,
            async |job| {
                assert_eq!(calls.get(), commits.get());
                calls.set(calls.get() + 1);
                assert!(job.input_tokens <= 28);
                assert!(
                    job.sources
                        .iter()
                        .all(|s| matches!(s.kind(), Kind::Effective | Kind::Final | Kind::Summary))
                );
                Ok(reply(calls.get(), "gist"))
            },
            async |summary| {
                assert!(summary.draft.after_tokens < summary.draft.before_tokens);
                commits.set(commits.get() + 1);
                Ok(())
            },
        )
        .await
        .unwrap();
    assert_eq!(calls.get(), 3);
    assert_eq!(summaries[0].draft.last, turn(1));
    assert_eq!(summaries[1].draft.first, turn(2));
    assert_eq!(summaries[2].draft.parents, ["summary-1", "summary-2"]);
    assert_eq!(summaries[2].draft.first, turn(1));
    assert_eq!(summaries[2].draft.last, turn(2));
    assert_eq!(turns[0].events.len(), 4);
}

#[tokio::test]
async fn failed_incomplete_and_non_reducing_summaries_never_commit_or_retry() {
    let old = [
        record("q", Event::Effective("abcdef")),
        record("a", Event::Final("abcdef")),
    ];
    let now = [record("latest", Event::Effective("go"))];
    let turns = [
        Turn {
            id: turn(1),
            state: State::Completed,
            events: &old,
        },
        active(&now),
    ];
    let mut req = request(&turns);
    req.input_budget_tokens = 48;
    for (text, expected) in [
        ("failure", PlanError::SummaryFailed),
        ("truncated", PlanError::SummaryFailed),
        ("", PlanError::SummaryFailed),
        ("oversized", PlanError::SummaryFailed),
        ("12345678901234567890", PlanError::ContextOverflow),
    ] {
        let mut calls = 0;
        let err = req
            .compact(
                &ByteEstimate,
                28,
                12,
                async |_| {
                    calls += 1;
                    if text == "failure" {
                        return Err(PlanError::SummaryFailed);
                    }
                    let mut result = reply(1, text);
                    if text == "truncated" {
                        result.finish_reason = "length".into();
                    }
                    Ok(result)
                },
                async |_| panic!("unexpected commit"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, expected);
        assert_eq!(calls, 1);
    }
    req.input_budget_tokens = 64;
    let result = req
        .compact(
            &ByteEstimate,
            28,
            12,
            async |_| panic!("already fits"),
            async |_| panic!(),
        )
        .await
        .unwrap();
    assert!(result.is_empty());
}

#[tokio::test]
async fn automatic_compaction_stops_after_eight_calls() {
    let old = [
        record("q", Event::Effective("abcdef")),
        record("a", Event::Final("abcdef")),
    ];
    let now = [record("latest", Event::Effective("go"))];
    let mut turns: Vec<_> = (1..=12)
        .map(|n| Turn {
            id: turn(n),
            state: State::Completed,
            events: &old,
        })
        .collect();
    turns.push(active(&now));
    let mut req = request(&turns);
    req.input_budget_tokens = 48;
    let mut calls = 0;
    let result = req
        .compact(
            &ByteEstimate,
            28,
            12,
            async |_| {
                calls += 1;
                Ok(reply(calls, "gist"))
            },
            async |_| Ok(()),
        )
        .await;
    assert_eq!(result.unwrap_err(), PlanError::ContextOverflow);
    assert_eq!(calls, 8);
}

#[tokio::test]
async fn compaction_stops_on_commit_failure_and_does_not_discard_the_latest_request() {
    let old = [
        record("q", Event::Effective("abcdef")),
        record("a", Event::Final("abcdef")),
    ];
    let now = [record("latest", Event::Effective("go"))];
    let turns = [
        Turn {
            id: turn(1),
            state: State::Completed,
            events: &old,
        },
        active(&now),
    ];
    let mut req = request(&turns);
    req.input_budget_tokens = 48;
    let mut calls = 0;
    let result = req
        .compact(
            &ByteEstimate,
            28,
            12,
            async |job| {
                calls += 1;
                assert!(
                    job.sources
                        .iter()
                        .all(|s| s.trace().origin_turn == Some(turn(1)))
                );
                Ok(reply(calls, "gist"))
            },
            async |_| Err(PlanError::SummaryFailed),
        )
        .await;
    assert_eq!(result.unwrap_err(), PlanError::SummaryFailed);
    assert_eq!(calls, 1);
    assert!(matches!(
        req.build(&ByteEstimate),
        Err(PlanError::NeedsSummary { .. })
    ));
    req.input_budget_tokens = 35;
    assert_eq!(
        req.compact(
            &ByteEstimate,
            28,
            12,
            async |_| panic!("mandatory overflow"),
            async |_| panic!()
        )
        .await
        .unwrap_err(),
        PlanError::ContextOverflow
    );
}

#[test]
fn projected_conversation_requires_a_covering_summary_and_retains_trace_costs() {
    let past = [
        record("old", Event::Omitted(HistoryKind::Effective, 25)),
        record("answer", Event::Omitted(HistoryKind::Final, 40)),
        record("private", Event::Omitted(HistoryKind::Reasoning, 100)),
    ];
    let latest = [record("next", Event::Effective("hi"))];
    let turns = [
        Turn {
            id: turn(1),
            state: State::Completed,
            events: &past,
        },
        active(&latest),
    ];
    let mut req = request(&turns);
    assert_eq!(
        req.build(&ByteEstimate).unwrap_err(),
        PlanError::InvalidHistory
    );
    let summaries = [Summary {
        source: record("replacement", "gist"),
        first_turn: turn(1),
        last_turn: turn(1),
        superseded: false,
    }];
    req.summaries = &summaries;
    let plan = req.build(&ByteEstimate).unwrap();
    for (id, cost, decision) in [
        ("old", 25, Decision::Summarised),
        ("answer", 40, Decision::Summarised),
        ("private", 100, Decision::Reasoning),
    ] {
        let item = plan.trace().find(|item| item.id == id).unwrap();
        assert_eq!(
            (item.tokens, item.selected_tokens, item.decision),
            (cost, 0, decision)
        );
    }
    assert!(
        plan.sources()
            .all(|s| !matches!(s.content(), Content::Estimate(_)))
    );
}
