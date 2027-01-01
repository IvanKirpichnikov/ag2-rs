use ag2::{
    Agent, Event, History, MemoryHistory, ModelResponse, OverflowPolicy, Replay, ToolCall, Usage,
    UsageDetails, UsageRecord, UsageReport,
};
use ag2_testing::TestConfig;
use serde_json::json;
use std::sync::Arc;

fn charge(mut response: ModelResponse, model: &str, cost: u64) -> ModelResponse {
    response.metadata = json!({"provider":"test","model":model,"finish_reason":"stop"});
    response.with_usage(UsageDetails {
        prompt_tokens: Some(cost),
        completion_tokens: Some(1),
        total_tokens: Some(cost + 1),
        cache_read_input_tokens: Some(0),
        ..Default::default()
    })
}
fn delegate(name: &str, id: &str) -> ModelResponse {
    ModelResponse::calls(vec![ToolCall {
        id: id.into(),
        name: format!("task_{name}"),
        arguments: json!({"objective":"question"}),
    }])
}

#[tokio::test]
async fn three_levels_keep_the_same_charge_id_and_delegation_path() {
    let store = Arc::new(MemoryHistory::default());
    let leaf = Agent::new(
        "leaf",
        TestConfig::new([charge(ModelResponse::text("notes"), "small", 3)]),
    )
    .history(store.clone());
    let writer = Agent::new(
        "writer",
        TestConfig::new([
            charge(delegate("leaf", "inner"), "small", 2),
            charge(ModelResponse::text("draft"), "small", 4),
        ]),
    )
    .history(store.clone())
    .tool(leaf.as_tool("read"));
    let boss = Agent::new(
        "boss",
        TestConfig::new([
            charge(delegate("writer", "outer"), "big", 1),
            charge(ModelResponse::text("done"), "big", 5),
        ]),
    )
    .history(store.clone())
    .tool(writer.as_tool("write"));
    let run = boss.conversation_with_id("root").unwrap().run("report");
    let mut rx = run.subscribe(32, OverflowPolicy::Wait).await.unwrap();
    let reply = run.result().await.unwrap();
    let report = &reply.usage_report;
    assert_eq!(report.records.len(), 5);
    assert_eq!(report.by_model["small"].prompt_tokens, Some(9));
    assert_eq!(report.by_model["big"].prompt_tokens, Some(6));
    assert_eq!(report.by_provider["test"], report.total);
    assert_eq!(report.by_kind["model_call"], report.total);
    assert_eq!(report.by_agent["leaf"].total_tokens, Some(4));
    assert_eq!(report.by_agent["writer"].total_tokens, Some(8));
    assert_eq!(report.by_conversation["root"].total_tokens, Some(8));
    assert_eq!(report.total.cache_read_input_tokens, Some(0));
    assert_eq!(report.total.thinking_tokens, None);
    assert_eq!(report.total.total_tokens, Some(20));
    assert_eq!(report.total.basic(), reply.usage);
    let inherited = &report.records[2];
    assert_eq!(inherited.task_id.as_deref(), Some("inner"));
    assert_eq!(inherited.path, ["outer", "inner"]);
    let local = store
        .load(inherited.conversation_id.as_deref().unwrap())
        .await
        .unwrap();
    let own = UsageReport::from_events(&local).unwrap();
    assert_eq!(own.records[0].event_id, inherited.event_id);
    assert!(own.records[0].path.is_empty());
    let archived = reply.history().await.unwrap();
    assert_eq!(
        &UsageReport::from_events(archived.iter().chain(&local)).unwrap(),
        report
    );
    let mut live = vec![];
    while let Some(event) = rx.recv().await {
        live.push(event);
    }
    assert_eq!(&UsageReport::from_events(&live).unwrap(), report);
    assert_eq!(Event::messages(&archived).unwrap().len(), 4);
    Replay::inspect(&archived).unwrap();
}

#[tokio::test]
async fn abandoned_turn_keeps_its_charge_and_the_next_reply_reports_only_new_work() {
    let store = Arc::new(MemoryHistory::default());
    let first = Agent::new(
        "app",
        TestConfig::new([charge(ModelResponse::text("bad-json"), "a", 2)]),
    )
    .history(store.clone());
    let chat = first.conversation_with_id("same").unwrap();
    assert!(chat.ask_as::<u32>("a").await.is_err());
    chat.close().await;
    let other = Agent::new(
        "app",
        TestConfig::new([charge(ModelResponse::text("ok"), "b", 4)]),
    )
    .history(store);
    let reopened = other.conversation_with_id("same").unwrap();
    let reply = reopened.ask("b").await.unwrap();
    assert_eq!(reply.usage_report.total.total_tokens, Some(5));
    let full = reopened.usage_report().await.unwrap();
    assert_eq!(full.total.total_tokens, Some(8));
    assert_eq!(full.records.len(), 2);
    assert_eq!(full.by_model["a"].prompt_tokens, Some(2));
}

#[test]
fn archived_sources_ignore_response_copies_and_rollup_details() {
    let mut first = UsageRecord::new(
        "compaction",
        UsageDetails {
            prompt_tokens: Some(3),
            cache_read_input_tokens: Some(0),
            ..Default::default()
        },
    );
    first.label = Some("checkpoint".into());
    let mut raw = serde_json::to_value(first.event()).unwrap();
    raw["usage"]["data"]["prompt_tokens"] = json!(3.0);
    raw["future"] = json!({"keep":"this"});
    let nested: Event =
        serde_json::from_value(json!({"__event__":"ag2.events.delegation.ChildEvent",
        "agent_name":"worker","task_id":"task","path":["task"],"inner":raw}))
        .unwrap();
    let mut rollup = UsageRecord::new(
        "subtask",
        UsageDetails {
            completion_tokens: Some(2),
            ..Default::default()
        },
    );
    rollup.label = Some("worker".into());
    let Event::Usage(mut envelope) = rollup.event() else {
        panic!()
    };
    envelope["parts"] = json!([UsageRecord::new(
        "model_call",
        Usage {
            input_tokens: 100,
            output_tokens: 55
        }
        .into()
    )
    .event()]);
    let events = vec![
        nested,
        Event::Usage(raw.clone()),
        first.event(),
        Event::Usage(envelope),
        Event::TextDelta("delta".into()),
        Event::response(&charge(ModelResponse::text("copy"), "unused", 999)),
        UsageRecord::new("empty", UsageDetails::default()).event(),
    ];
    let report = UsageReport::from_events(&events).unwrap();
    assert_eq!(report.records, [first, rollup]);
    assert!(report.by_model.is_empty());
    assert_eq!(
        report.total.basic(),
        Usage {
            input_tokens: 3,
            output_tokens: 2
        }
    );
    assert_eq!(report.total.total_tokens, None);
    assert_eq!(report.total.cache_read_input_tokens, Some(0));
    assert_eq!(serde_json::to_value(&events[1]).unwrap(), raw);
    for bad in [json!(-1), json!(1.5), json!("4")] {
        raw["usage"]["data"]["prompt_tokens"] = bad;
        assert!(UsageReport::from_events(&[Event::Usage(raw.clone())]).is_err());
    }
}

#[test]
fn explicit_zero_and_missing_counters_are_distinct_and_sums_saturate() {
    let mut sum = UsageDetails::default();
    sum += UsageDetails {
        cache_read_input_tokens: Some(0),
        prompt_tokens: Some(u64::MAX),
        ..Default::default()
    };
    sum += UsageDetails {
        prompt_tokens: Some(1),
        ..Default::default()
    };
    assert_eq!(sum.prompt_tokens, Some(u64::MAX));
    assert_eq!(sum.cache_read_input_tokens, Some(0));
    assert_eq!(sum.cache_creation_input_tokens, None);
    let zero = UsageDetails {
        completion_tokens: Some(0),
        ..Default::default()
    };
    assert_eq!(
        UsageReport::from_events(&[UsageRecord::new("check", zero).event()])
            .unwrap()
            .total,
        zero
    );
}

#[cfg(all(unix, feature = "fs"))]
#[tokio::test]
async fn file_history_reopens_with_legacy_provider_counters() {
    use ag2::storage::FsHistory;
    let dir = tempfile::tempdir().unwrap();
    let new_agent = || {
        Agent::new(
            "meter",
            TestConfig::new([ModelResponse {
                usage: Usage {
                    input_tokens: 4,
                    output_tokens: 1,
                },
                ..ModelResponse::text("ok")
            }]),
        )
        .history(Arc::new(FsHistory::new(dir.path())))
    };
    let reply = new_agent()
        .conversation_with_id("disk")
        .unwrap()
        .ask("a")
        .await
        .unwrap();
    let report = reply.usage_report.clone();
    reply.conversation.close().await;
    let reopened = new_agent().conversation_with_id("disk").unwrap();
    assert_eq!(report, reopened.usage_report().await.unwrap());
    assert_eq!(report.total.prompt_tokens, Some(4));
    assert_eq!(report.total.cache_read_input_tokens, None);
}
