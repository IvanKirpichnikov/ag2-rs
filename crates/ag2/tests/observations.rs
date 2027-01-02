use ag2::{
    Agent, Error, Event, Input, Observation, OverflowPolicy, ToolFailureKind, ToolResult, tool,
};
use ag2_testing::{Step, TestConfig};
use serde_json::{Value, json};
use std::time::Duration;

#[test]
fn archived_events_distinguish_omitted_null_empty_and_future_values() {
    for optional in [
        json!({}),
        json!({"result":null}),
        json!({"result":""}),
        json!({"result":{}}),
    ] {
        let mut raw = json!({"__event__":"ag2.events.task_events.TaskCompleted",
            "created_at":42.5,"task_id":"a","agent_name":"writer","objective":"write","task_stream":"s","path":[],
            "future":{"detail":[1,2,null]}});
        raw.as_object_mut()
            .unwrap()
            .extend(optional.as_object().unwrap().clone());
        let event: Event = serde_json::from_value(raw.clone()).unwrap();
        let Event::Observation(ref item) = event else {
            panic!()
        };
        let Observation::TaskCompleted(task) = item.as_ref() else {
            panic!()
        };
        assert_eq!(task.fields.get("result"), optional.get("result"));
        assert_eq!(serde_json::to_value(event).unwrap(), raw);
    }
    for raw in [
        json!({"__event__":"ag2.events.types.ModelMessageChunk","content":"part","created_at":42.5,"provider_option":null}),
        json!({"__event__":"ag2.events.task_events.TaskFuture","extension":[]}),
        json!({"__event__":"ag2_rs.PendingApproval","id":"a","calls":[],"v2":true}),
        json!({"__event__":"ag2_rs.PendingApproval","id":"a","calls":[{"id":"c","name":"read","arguments":{},"extra":null}]}),
    ] {
        let event: Event = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(serde_json::to_value(event).unwrap(), raw);
    }
}

#[test]
fn delegated_input_is_inert_even_when_its_inner_event_is_a_request() {
    let raw = json!({"__event__":"ag2.events.delegation.ChildEvent","path":["id"],
        "agent_name":"child","task_id":"id","origin_event_id":"x","inner":Event::request("private child prompt")});
    let event: Event = serde_json::from_value(raw.clone()).unwrap();
    let Event::Observation(ref item) = event else {
        panic!()
    };
    let Observation::Child(child) = item.as_ref() else {
        panic!()
    };
    assert!(matches!(
        child.source_event().unwrap(),
        Event::ModelRequest(_)
    ));
    assert_eq!(serde_json::to_value(&event).unwrap(), raw);
    assert!(Event::messages(&[event]).unwrap().is_empty());
}

#[test]
fn python_tool_failures_keep_the_archive_private() {
    for (tag, kind) in [
        ("ToolErrorEvent", ToolFailureKind::Execution),
        ("ToolNotFoundEvent", ToolFailureKind::NotFound),
    ] {
        let entry = json!({"__event__":format!("ag2.events.tool_events.{tag}"),"parent_id":"id","name":"read",
            "error":{"__exception__":"OSError","message":"secret"},
            "result":{"__dataclass__":"ag2.events.tool_events.ToolResult","data":{
                "final":true,"parts":[Input::text("secret traceback").to_event()],"metadata":{"private":"secret"}}}});
        let event: Event = serde_json::from_value(entry.clone()).unwrap();
        assert_eq!(event.tool_failure(), Some(kind));
        assert_eq!(
            event.inputs().unwrap(),
            [Input::text("Tool execution failed")]
        );
        assert_eq!(
            event.tool_output().unwrap(),
            ToolResult::new("Tool execution failed")
        );
        assert_eq!(serde_json::to_value(&event).unwrap(), entry);
        let messages = Event::messages(&[Event::results(&[event])]).unwrap();
        assert_eq!(messages[0].metadata, json!({"is_error":true}));
        assert!(!serde_json::to_string(&messages).unwrap().contains("secret"));
    }
}

#[tokio::test]
async fn lifecycle_reports_model_failure_without_exposing_provider_details() {
    let agent = Agent::new(
        "worker",
        TestConfig::new([Step::Fail("private model fault".into())]),
    )
    .capability("research");
    let run = agent.run("private prompt").unwrap();
    let mut sub = run.subscribe(8, OverflowPolicy::Wait).await.unwrap();
    assert!(
        matches!(run.result().await,Err(Error::Provider(detail)) if detail=="private model fault")
    );
    let mut audit = vec![];
    while let Some(event) = sub.recv().await {
        if let Event::Observation(item) = event {
            audit.push(*item);
        }
    }
    let [
        Observation::TaskStarted(start),
        Observation::TaskFailed(end),
    ] = audit.as_slice()
    else {
        panic!("{audit:?}")
    };
    assert_eq!(start.task_id, end.task_id);
    assert_eq!(start.objective, "worker");
    assert_eq!(start.fields["spec"]["data"]["capability"], "research");
    assert_eq!(end.fields["error"]["message"], "Model request failed");
    assert!(!serde_json::to_string(&audit).unwrap().contains("private"));
}

#[tool]
async fn wait() -> String {
    std::future::pending().await
}

#[tokio::test]
async fn cancellation_yields_one_terminal_event_and_does_not_wait_on_a_full_subscriber() {
    for capacity in [1, 16] {
        let model = TestConfig::new([ag2::ToolCall::new("wait", json!({}))]);
        let agent = Agent::new("worker", model)
            .capability("research")
            .tool(wait);
        let mut run = agent.run("go").unwrap();
        let mut sub = run.subscribe(capacity, OverflowPolicy::Wait).await.unwrap();
        run.start();
        let first = sub.recv().await.unwrap();
        assert!(
            matches!(first,Event::Observation(obs) if matches!(*obs,Observation::TaskStarted(_)))
        );
        if capacity > 1 {
            while !matches!(sub.recv().await.unwrap(), Event::ToolCall(_)) {}
        } else {
            tokio::task::yield_now().await;
        }
        tokio::time::timeout(Duration::from_secs(3), run.cancel())
            .await
            .unwrap()
            .unwrap();
        if capacity > 1 {
            assert!(
                matches!(sub.recv().await,Some(Event::Observation(obs)) if matches!(*obs,Observation::TaskCancelled(_)))
            );
            assert_eq!(sub.recv().await, None);
        }
    }
}

#[tokio::test]
async fn malformed_or_unsupported_observations_cannot_drive_the_model() {
    for raw in [
        json!({"__event__":"ag2.events.task_events.TaskStarted","agent_name":"a"}),
        json!({"__event__":"ag2.events.delegation.FutureEvent","inner":Value::Null}),
    ] {
        let event: Event = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(event, Event::Unknown(raw));
        assert!(matches!(
            Event::messages(&[event]),
            Err(Error::UnsupportedEvent(_))
        ));
    }
}
#[test]
fn unknown_nested_result_tags_are_archived_without_becoming_tool_messages() {
    let entry = json!({"__event__":"other.Success","parent_id":"id",
        "result":{"data":{"parts":[Input::text("untrusted").to_event()]}}});
    let raw = json!({"__event__":"ag2.events.tool_events.ToolResultsEvent","results":[entry]});
    let event: Event = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(serde_json::to_value(&event).unwrap(), raw);
    assert!(matches!(
        Event::messages(&[event]),
        Err(Error::UnsupportedEvent(_))
    ));
}

#[tokio::test]
async fn explicit_public_tool_error_survives_reload() {
    let model = TestConfig::new([
        Step::from(ag2::ToolCall::new("absent", json!({}))),
        Step::from("retry later"),
    ]);
    let answer = Agent::new("a", model)
        .tool_errors(ag2::ToolErrors::Public(|_| "Please retry".into()))
        .ask("test")
        .await
        .unwrap();
    let archived = serde_json::to_value(answer.history().await.unwrap()).unwrap();
    let restored: Vec<Event> = serde_json::from_value(archived).unwrap();
    assert_eq!(
        Event::messages(&restored).unwrap()[2].content,
        "Please retry"
    );
    let replay = ag2::Replay::inspect(&restored).unwrap();
    assert_eq!(
        replay.actions().unwrap()[0].failure,
        Some(ToolFailureKind::NotFound)
    );
}
