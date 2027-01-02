use ag2::*;
use ag2_testing::TestConfig;
use async_trait::async_trait;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

fn answer(text: &str, cost: u64) -> ModelResponse {
    ModelResponse::text(text).with_usage(
        Usage {
            input_tokens: cost,
            output_tokens: 0,
        }
        .into(),
    )
}

#[tokio::test]
async fn thresholds_are_strict_and_ignore_usage_and_transient_events() -> Result<(), Error> {
    let events = [
        Event::request("abcd"),
        UsageRecord::new(
            "model_call",
            Usage {
                input_tokens: 9000,
                output_tokens: 0,
            }
            .into(),
        )
        .event(),
        Event::response(&ModelResponse::text("12345678")),
        Event::TextDelta("hidden".into()),
    ];
    assert!(!CompactTrigger::events(2).exceeded(&events)?);
    assert!(!CompactTrigger::tokens(3).exceeded(&events)?);
    assert!(CompactTrigger::events(1).exceeded(&events)?);
    assert!(CompactTrigger::tokens(2).exceeded(&events)?);
    assert!(!CompactTrigger::default().exceeded(&events)?);
    let agent = Agent::new(
        "desk",
        TestConfig::new([answer("12345678", 2), ModelResponse::text("ok")]),
    )
    .compact(CompactTrigger::tokens(3), CompactStrategy::tail_window(2));
    let chat = agent.conversation()?;
    assert_eq!(chat.ask("abcd").await?.compaction, None);
    chat.ask("more").await?;
    let view = chat.compacted_history().await?;
    assert_eq!(
        Event::messages(&view)?,
        [
            Message::new(Role::User, "more"),
            Message::new(Role::Assistant, "ok")
        ]
    );
    assert_eq!(UsageReport::from_events(&view)?.total.basic().total(), 2);
    Ok(())
}

#[tokio::test]
async fn repeated_summaries_keep_all_spend_and_hide_telemetry_and_media() -> Result<(), Error> {
    let llm = TestConfig::new([answer("one", 1), answer("two", 2), answer("three", 3)]);
    let summaries = TestConfig::new([answer("first summary", 4), answer("second summary", 5)]);
    let chat = Agent::new("desk", llm.clone())
        .prompt("private instruction")
        .compact(
            CompactTrigger::events(3),
            CompactStrategy::summarize(2, summaries.clone()),
        )
        .policy(ConversationPolicy)
        .conversation()?;
    let mut lifecycle = chat.subscribe(32, OverflowPolicy::Wait).await?;
    let url = "https://example.test/hidden-token";
    chat.ask([Input::text("scan"), Input::url(BinaryType::Image, url)])
        .await?;
    assert!(summaries.requests().is_empty());
    let second = chat.ask("next").await?;
    let Some(CompactionOutcome::Completed(boundary)) = second.compaction else {
        panic!()
    };
    assert_eq!((boundary.dropped, boundary.through), (2, 4));
    assert_eq!(second.usage.total(), 6);
    let third = chat.ask("last").await?;
    assert_eq!(third.usage.total(), 8);
    assert_eq!(third.usage_report.by_kind["compaction"].basic().total(), 5);
    assert_eq!(chat.usage_report().await?.total.basic().total(), 15);
    let raw = chat.history().await?;
    assert!(
        raw.iter()
            .all(|e| !matches!(e, Event::CompactionSummary(_)))
    );
    assert_eq!(Event::messages(&raw)?.len(), 6);
    assert!(serde_json::to_string(&raw)?.contains(url));
    let active = chat.compacted_history().await?;
    assert_eq!(UsageReport::from_events(&active)?.total.basic().total(), 15);
    assert_eq!(UsageReport::from_events(&active)?.records.len(), 5);
    let Event::CompactionSummary(summary) = &active[0] else {
        panic!()
    };
    assert_eq!(summary.summary, "second summary");
    assert_eq!(chat.compaction_boundary().await?.unwrap().dropped, 4);
    let sent = &llm.requests()[2].messages;
    assert_eq!(sent[0].role, Role::System);
    assert_eq!(
        sent[1],
        Message::new(
            Role::User,
            "[Summary of earlier conversation]\nfirst summary"
        )
    );
    assert_eq!(sent.len(), 5);
    let prompts = summaries.requests();
    assert!(
        prompts
            .iter()
            .all(|p| p.tools.is_empty() && p.response_schema.is_none())
    );
    let first = &prompts[0].messages[0].content;
    assert!(first.contains("scan [image]") && first.contains("one"));
    for secret in [url, "private instruction", "UsageEvent", "next"] {
        assert!(!first.contains(secret));
    }
    assert!(prompts[1].messages[0].content.contains("first summary"));
    let mut sequence = vec![];
    while sequence.len() < 4 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), lifecycle.recv())
            .await
            .unwrap()
            .unwrap();
        if let Event::Observation(o) = event {
            match *o {
                Observation::CompactionStarted(_) => sequence.push("start"),
                Observation::CompactionCompleted(c) => {
                    assert_eq!(c.fields["llm_calls"], 1);
                    assert!(!c.fields.contains_key("ag2_rs_boundary"));
                    sequence.push("end");
                }
                _ => panic!(),
            }
        }
    }
    assert_eq!(sequence, ["start", "end", "start", "end"]);
    Ok(())
}

#[tokio::test]
async fn compaction_cannot_bypass_the_parent_budget_or_dispatch_tools() -> Result<(), Error> {
    let summary = TestConfig::new(["should be refused"]);
    let chat = Agent::new("desk", TestConfig::new(["a", "b"]))
        .compact(
            CompactTrigger::events(2),
            CompactStrategy::summarize(2, summary.clone()),
        )
        .limits(Limits {
            model_calls: Some(1),
            ..Default::default()
        })
        .conversation()?;
    chat.ask("first").await?;
    let reply = chat.ask("second").await?;
    assert_eq!(reply.body, "b");
    assert_eq!(reply.compaction, Some(CompactionOutcome::Failed));
    assert!(summary.requests().is_empty());
    assert_eq!(chat.compacted_history().await?, chat.history().await?);

    let hostile = TestConfig::new([ToolCall::new("unexpected", json!({}))]);
    let chat = Agent::new("desk", TestConfig::new(["a", "b"]))
        .tool(unexpected)
        .compact(
            CompactTrigger::events(2),
            CompactStrategy::summarize(2, hostile),
        )
        .conversation()?;
    chat.ask("first").await?;
    assert_eq!(
        chat.ask("second").await?.compaction,
        Some(CompactionOutcome::Failed)
    );
    assert!(chat.compaction_boundary().await?.is_none());
    assert!(!UNEXPECTED.load(Ordering::SeqCst));
    Ok(())
}

static UNEXPECTED: AtomicBool = AtomicBool::new(false);
#[tool]
fn unexpected() -> String {
    UNEXPECTED.store(true, Ordering::SeqCst);
    "unexpected".into()
}

static CALLS: AtomicUsize = AtomicUsize::new(0);
#[tool]
fn side_effect() -> String {
    CALLS.fetch_add(1, Ordering::SeqCst);
    "stored".into()
}

#[tokio::test]
async fn mixed_client_handoff_and_approval_wait_for_a_complete_turn() -> Result<(), Error> {
    let local = ToolCall::new("side_effect", json!({}));
    let remote = ToolCall::new("remote", json!({}));
    let model = TestConfig::new([
        ModelResponse::calls(vec![local.clone(), remote.clone()]),
        ModelResponse::text("done"),
    ]);
    let compact = CompactStrategy::tail_window(2);
    let chat = Agent::new("desk", model.clone())
        .tool(RegisteredTool::new(side_effect).approval_required())
        .client_tools([ToolSchema {
            name: "remote".into(),
            parameters: json!({"type":"object"}),
            ..Default::default()
        }])?
        .compact(CompactTrigger::events(1), compact.clone())
        .conversation()?;
    let Err(Error::ApprovalRequired(pending)) = chat.ask("go").await else {
        panic!()
    };
    let raw = chat.history().await?;
    assert_eq!(compact.compact(&raw).await?.events, raw);
    assert!(chat.compaction_boundary().await?.is_none());
    assert!(matches!(
        chat.approve(*pending, true).await,
        Err(Error::ClientToolsRequired(_))
    ));
    let raw = chat.history().await?;
    assert_eq!(compact.compact(&raw).await?.events, raw);
    assert_eq!(Replay::inspect(&raw)?.actions()?.len(), 1);
    assert!(chat.compaction_boundary().await?.is_none());
    chat.client_results(vec![(remote.id.clone(), ToolResult::new("remote value"))])
        .await?;
    let active = chat.compacted_history().await?;
    assert_eq!(active.len(), 1);
    assert!(matches!(active[0], Event::ModelResponse(_)));
    let replay = Replay::try_from(chat.history().await?)?;
    assert_eq!(replay.resumable_cuts().collect::<Vec<_>>(), [8]);
    let actions = replay.actions()?;
    assert_eq!(actions[0].call, local);
    assert_eq!(actions[1].call, remote);
    assert_eq!(actions[1].output, ToolResult::new("remote value"));
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(model.requests().len(), 2);
    Ok(())
}

#[derive(Default)]
struct StorageFault {
    inner: MemoryHistory,
    refuse: AtomicBool,
}
#[async_trait]
impl History for StorageFault {
    async fn load(&self, id: &str) -> Result<Vec<Event>, Error> {
        self.inner.load(id).await
    }
    async fn append(&self, id: &str, batch: &[Event]) -> Result<(), Error> {
        self.inner.append(id, batch).await
    }
    async fn replace(&self, id: &str, batch: &[Event]) -> Result<(), Error> {
        if self.refuse.load(Ordering::SeqCst) {
            return Err(Error::Storage("restricted path".into()));
        }
        self.inner.replace(id, batch).await
    }
}

#[tokio::test]
async fn failed_checkpoint_write_leaves_previous_cursor_and_all_new_records_readable()
-> Result<(), Error> {
    let store = Arc::new(StorageFault::default());
    let open = |model| {
        Agent::new("desk", model)
            .history(store.clone())
            .compact(CompactTrigger::events(3), CompactStrategy::tail_window(2))
            .conversation_with_id("thread")
    };
    let chat = open(TestConfig::new(["a", "b", "c"]))?;
    chat.ask("first").await?;
    chat.ask("second").await?;
    let previous = chat.compaction_boundary().await?.unwrap();
    let mut events = chat.subscribe(16, OverflowPolicy::Wait).await?;
    store.refuse.store(true, Ordering::SeqCst);
    let response = chat.ask("third").await?;
    assert_eq!(response.body, "c");
    assert_eq!(response.compaction, Some(CompactionOutcome::Failed));
    let mut signalled = false;
    for _ in 0..4 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap();
        if let Event::Observation(o) = event
            && let Observation::CompactionFailed(e) = *o
        {
            assert_eq!(e.fields["error_type"], "storage");
            assert!(!serde_json::to_string(&e)?.contains("restricted path"));
            signalled = true;
            break;
        }
    }
    assert!(signalled);
    chat.close().await;
    let model = TestConfig::new(["d"]);
    let reopened = open(model.clone())?;
    assert_eq!(reopened.compaction_boundary().await?, Some(previous));
    assert_eq!(reopened.history().await?.len(), 6);
    assert_eq!(reopened.compacted_history().await?.len(), 4);
    store.refuse.store(false, Ordering::SeqCst);
    reopened.ask("fourth").await?;
    let requests = model.requests();
    assert_eq!(
        requests[0]
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        ["second", "b", "third", "c", "fourth"]
    );
    assert_eq!(reopened.history().await?.len(), 8);
    assert_eq!(reopened.compaction_boundary().await?.unwrap().dropped, 6);
    Ok(())
}

#[tokio::test]
async fn a_new_transcript_cannot_inherit_a_summary_from_the_same_id() -> Result<(), Error> {
    let store = Arc::new(MemoryHistory::default());
    let model = TestConfig::new(["a", "b", "c"]);
    let agent = Agent::new("desk", model.clone())
        .history(store.clone())
        .compact(
            CompactTrigger::events(3),
            CompactStrategy::summarize(2, TestConfig::new(["first transcript"])),
        );
    assert!(
        agent
            .conversation_with_id("ag2-rs.compaction.thread")
            .is_err()
    );
    let chat = agent.conversation_with_id("thread")?;
    chat.ask("one").await?;
    chat.ask("two").await?;
    let mut replaced = chat.history().await?;
    replaced[0] = Event::request("different");
    store.replace(chat.id(), &replaced).await?;
    assert_eq!(chat.compaction_boundary().await?, None);
    chat.ask("three").await?;
    assert_eq!(model.requests()[2].messages[0].content, "different");
    assert_eq!(model.requests()[2].messages.len(), 5);
    Ok(())
}

#[cfg(feature = "fs")]
#[tokio::test]
async fn reopen_with_a_new_agent_and_continue_from_the_file_boundary() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let open = |model| {
        Agent::new("desk", model)
            .history(Arc::new(ag2::storage::FsHistory::new(dir.path())))
            .compact(
                CompactTrigger::events(3),
                CompactStrategy::summarize(2, TestConfig::new(["summary"])),
            )
            .conversation_with_id("room")
    };
    let original = {
        let chat = open(TestConfig::new(["a", "b"]))?;
        chat.ask("first").await?;
        chat.ask("second").await?;
        let active = chat.compacted_history().await?;
        assert_eq!(active.len(), 3);
        chat.close().await;
        active
    };
    let model = TestConfig::new(["c"]);
    let reopened = open(model.clone())?;
    assert_eq!(reopened.compacted_history().await?, original);
    assert_eq!(reopened.history().await?.len(), 4);
    reopened.ask("third").await?;
    assert_eq!(
        model.requests()[0].messages[0].content,
        "[Summary of earlier conversation]\nsummary"
    );
    assert_eq!(model.requests()[0].messages.len(), 4);
    assert_eq!(reopened.history().await?.len(), 6);
    Ok(())
}
#[tool]
fn failed_lookup() -> Result<String, std::io::Error> {
    Err(std::io::Error::other("private backend error"))
}

#[tokio::test]
async fn recorded_actions_preserve_failures_without_dispatch() -> Result<(), Error> {
    let call = ToolCall::new("missing", json!({"z":1,"a":2}));
    let failed = ToolCall::new("failed_lookup", json!({}));
    let model = TestConfig::new([
        ModelResponse::calls(vec![call.clone(), failed.clone()]),
        ModelResponse::text("answer"),
    ]);
    let reply = Agent::new("desk", model)
        .tool(failed_lookup)
        .ask("go")
        .await?;
    let events = reply.history().await?;
    let replay = Replay::inspect(&events)?;
    let actions = replay.actions()?;
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].call, call);
    assert_eq!(actions[0].failure, Some(ToolFailureKind::NotFound));
    assert_eq!(actions[1].call, failed);
    assert_eq!(actions[1].failure, Some(ToolFailureKind::Execution));
    assert_eq!(actions[1].output, ToolResult::new("Tool execution failed"));
    assert_eq!(actions[0].signature(), "missing({\"a\":2,\"z\":1})");
    assert_eq!(actions[0].output, ToolResult::new("Tool execution failed"));
    let post = CompactStrategy::tail_window(2).compact(&events).await?;
    assert_eq!(post.cut, events.len() - 1);
    assert_eq!(post.events, events[events.len() - 1..]);
    Ok(())
}
#[tokio::test]
async fn total_only_charge_blocks_auxiliary_model_without_losing_the_reply() -> Result<(), Error> {
    let summary = TestConfig::new(["should not run"]).with_token_bound(1);
    let response = ModelResponse::text("answer").with_usage(UsageDetails {
        total_tokens: Some(10),
        ..Default::default()
    });
    let chat = Agent::new(
        "desk",
        TestConfig::new([response.clone(), response]).with_token_bound(10),
    )
    .compact(
        CompactTrigger::events(2),
        CompactStrategy::summarize(2, summary.clone()),
    )
    .limits(Limits {
        tokens: Some(10),
        policy: TokenPolicy::Strict,
        ..Default::default()
    })
    .conversation()?;
    chat.ask("first").await?;
    let reply = chat.ask("second").await?;
    assert_eq!(reply.body, "answer");
    assert_eq!(reply.usage_report.total.total_tokens, Some(10));
    assert_eq!(chat.usage_report().await?.total.total_tokens, Some(20));
    assert_eq!(reply.compaction, Some(CompactionOutcome::Failed));
    assert!(summary.requests().is_empty());
    Ok(())
}
