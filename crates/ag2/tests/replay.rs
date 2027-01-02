use ag2::{
    Agent, Container, Error, Event, History, Inject, MemoryHistory, ModelResponse, RegisteredTool,
    Replay, ReplayPoint, ToolCall, ToolResult,
    froodi::{DefaultScope::App, instance, registry},
    tool,
};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Visits(Arc<Mutex<Vec<String>>>);

#[tool]
fn lookup(key: String, Inject(visits): Inject<Visits>) -> String {
    visits.0.lock().unwrap().push(key.clone());
    key
}

fn calls() -> Vec<ToolCall> {
    ["first", "second"]
        .into_iter()
        .map(|key| ToolCall {
            id: key.to_owned(),
            name: "lookup".into(),
            arguments: json!({"key":key}),
        })
        .collect()
}
fn before_calls() -> Vec<Event> {
    vec![
        Event::request("look up"),
        Event::response(&ModelResponse::calls(calls())),
    ]
}
fn result(index: usize) -> Event {
    Event::result(&calls()[index], ToolResult::new(format!("saved-{index}")))
}
fn agent(config: TestConfig, visits: Visits, approval: bool) -> Agent<String, TestConfig> {
    let tool = RegisteredTool::new(lookup).idempotent();
    Agent::new("desk", config)
        .container(Container::new(registry! {provide(App,instance(visits))}))
        .tool(if approval {
            tool.approval_required()
        } else {
            tool
        })
}

#[tokio::test]
async fn partial_python_group_resumes_only_missing_calls_even_after_a_second_crash() {
    let mut source = before_calls();
    source.push(Event::results(&[result(1)]));
    let before = source.clone();
    let plan = Replay::inspect(&source).unwrap();
    assert_eq!(
        plan.point(),
        &ReplayPoint::Tools {
            completed: vec!["second".into()],
            pending: vec![calls()[0].clone()]
        }
    );
    let config = TestConfig::new([Step::Fail("offline".into()), Step::from("ok")]).persistent();
    let visits = Visits::default();
    let chat = agent(config.clone(), visits.clone(), false)
        .conversation()
        .unwrap();
    assert!(matches!(
        chat.resume(source.clone()).await,
        Err(Error::Provider(_))
    ));
    assert_eq!(source, before);
    let logged = chat.history().await.unwrap();
    assert!(chat.resume(source).await.is_err());
    assert_eq!(chat.history().await.unwrap(), logged);
    assert_eq!(chat.recover().await.unwrap().body, "ok");
    assert!(chat.recover().await.is_err());
    assert_eq!(*visits.0.lock().unwrap(), ["first"]);
    assert_eq!(config.requests().len(), 2);
    for req in config.requests() {
        assert_eq!(req.messages[2].content, "first");
        assert_eq!(req.messages[3].content, "saved-1");
    }
}

#[tokio::test]
async fn approval_after_recovery_preserves_prior_results() {
    let store = Arc::new(MemoryHistory::default());
    let mut partial = before_calls();
    partial.push(result(0));
    store.append("case", &partial).await.unwrap();
    let visits = Visits::default();
    let model = TestConfig::new(["ok"]);
    let worker = agent(model.clone(), visits.clone(), true).history(store);
    let chat = worker.conversation_with_id("case").unwrap();
    let Err(Error::ApprovalRequired(pending)) = chat.recover().await else {
        panic!()
    };
    let locked = chat.history().await.unwrap();
    assert!(matches!(
        Replay::inspect(&locked).unwrap().point(),
        ReplayPoint::PendingApproval { .. }
    ));
    assert!(matches!(
        chat.recover().await,
        Err(Error::ApprovalRequired(_))
    ));
    assert!(chat.resume(vec![Event::request("bypass")]).await.is_err());
    let other = worker.conversation().unwrap();
    assert!(other.resume(locked.clone()).await.is_err());
    assert!(other.history().await.unwrap().is_empty());
    assert_eq!(chat.history().await.unwrap(), locked);
    assert!(visits.0.lock().unwrap().is_empty());
    assert_eq!(worker.approve(*pending, true).await.unwrap().body, "ok");
    assert_eq!(*visits.0.lock().unwrap(), ["second"]);
    assert_eq!(model.requests()[0].messages[2].content, "saved-0");
}

#[tokio::test]
async fn manual_reconciliation_accepts_only_missing_calls_and_never_invokes_tools() {
    let mut raw = before_calls();
    raw.push(result(1));
    let model = TestConfig::new(["owner checked"]);
    let chat = Agent::new("manual", model.clone())
        .tool(lookup)
        .conversation()
        .unwrap();
    assert!(matches!(chat.resume(raw.clone()).await,Err(Error::Unresolved(id)) if id=="first"));
    assert!(chat.history().await.unwrap().is_empty());
    let plan = Replay::inspect(&raw).unwrap();
    for keys in [vec!["second"], vec!["other"], vec!["first", "first"]] {
        assert!(
            plan.resolve(keys.into_iter().map(|k| (k.into(), ToolResult::new("no"))))
                .is_err()
        );
    }
    let ready = plan
        .resolve([("first".into(), ToolResult::new("external"))])
        .unwrap();
    assert_eq!(ready.point(), &ReplayPoint::Model);
    let reply = chat.resume(ready.into_events()).await.unwrap();
    assert!(reply.tool_errors.is_empty());
    assert_eq!(model.requests()[0].messages[2].content, "external");
    assert_eq!(model.requests()[0].messages[3].content, "saved-1");
}

#[tokio::test]
async fn all_individual_results_restore_model_order_and_final_answer() {
    let mut source = before_calls();
    source.push(result(1));
    source.push(Event::result(
        &calls()[0],
        ToolResult::finish("already done"),
    ));
    let preflight = Replay::inspect(&source).unwrap();
    assert_eq!(preflight.point(), &ReplayPoint::FinalTool);
    assert_eq!(
        Event::messages(preflight.events()).unwrap()[2].content,
        "already done"
    );
    let model = TestConfig::new(["unused"]);
    let done = Agent::new("a", model.clone()).resume(source).await.unwrap();
    assert_eq!(done.body, "already done");
    assert!(model.requests().is_empty());
}

#[tokio::test]
async fn invalid_records_are_rejected_before_replacing_history() {
    let model = TestConfig::new(["original"]);
    let chat = Agent::new("guard", model.clone()).conversation().unwrap();
    chat.ask("original").await.unwrap();
    let before = chat.history().await.unwrap();
    let mut nested = result(0);
    if let Event::ToolResult(v) = &mut nested {
        v["outer_call_id"] = json!("outer");
    }
    let mut wrong = result(1);
    if let Event::ToolResult(v) = &mut wrong {
        v["name"] = json!("other");
    }
    let mut malformed = result(1);
    if let Event::ToolResult(v) = &mut malformed {
        v["result"]["data"]["parts"] = json!(["broken"]);
    }
    let mut other = calls()[0].clone();
    other.name = "changed".into();
    let Event::ModelResponse(other_response) = Event::response(&ModelResponse::calls(vec![other]))
    else {
        unreachable!()
    };
    let cases = [
        vec![Event::Unknown(json!({"__event__":"future.V2"}))],
        vec![result(0), result(0)],
        vec![nested],
        vec![wrong],
        vec![malformed],
        vec![Event::ToolCalls(other_response["tool_calls"].clone())],
        vec![Event::ToolCall(
            other_response["tool_calls"]["calls"][0].clone(),
        )],
        vec![result(0), Event::request("orphaned")],
        vec![Event::results(&[result(0), result(0)])],
        vec![
            result(0),
            Event::results(&[
                Event::result(&calls()[0], ToolResult::new("different")),
                result(1),
            ]),
        ],
        vec![Event::PendingApproval {
            id: "token".into(),
            calls: vec![calls()[0].clone()],
        }],
    ];
    for suffix in cases {
        let mut archive = before_calls();
        archive.extend(suffix);
        assert!(Replay::inspect(&archive).is_err());
        assert!(chat.resume(archive).await.is_err());
        assert_eq!(chat.history().await.unwrap(), before);
    }
    assert_eq!(model.requests().len(), 1);
}

#[test]
fn separate_python_aggregates_form_one_complete_round() {
    let mut source = before_calls();
    source.extend([Event::results(&[result(1)]), Event::results(&[result(0)])]);
    let replay = Replay::try_from(source).unwrap();
    assert_eq!(replay.point(), &ReplayPoint::Model);
    let messages = Event::messages(replay.events()).unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[2].content, "saved-0");
    assert_eq!(messages[3].content, "saved-1");
    assert_eq!(
        Replay::inspect(replay.events()).unwrap().events(),
        replay.events()
    );
}
#[tokio::test]
async fn ask_never_bypasses_an_unannounced_batch_after_crash() {
    let store = Arc::new(MemoryHistory::default());
    let source = before_calls();
    store.append("case", &source).await.unwrap();
    let model = TestConfig::new(["unused"]);
    let chat = Agent::new("desk", model.clone())
        .history(store)
        .conversation_with_id("case")
        .unwrap();
    assert!(matches!(chat.ask("skip").await,Err(Error::Unresolved(id)) if id=="first"));
    assert_eq!(chat.history().await.unwrap(), source);
    assert!(model.requests().is_empty());
}
#[cfg(all(unix, feature = "fs"))]
#[tokio::test]
async fn rejected_recovery_leaves_the_original_file_byte_for_byte_intact() {
    use ag2::storage::FsHistory;
    use std::fs;

    let mut broken = result(0);
    if let Event::ToolResult(v) = &mut broken {
        v["parent_id"] = json!("orphan");
    }
    for last in [
        broken,
        Event::Unknown(json!({"__event__":"future.V2"})),
        Event::PendingApproval {
            id: "owner".into(),
            calls: calls(),
        },
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut original = before_calls();
        original.push(last);
        FsHistory::new(dir.path())
            .append("case", &original)
            .await
            .unwrap();
        let path = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .unwrap();
        let bytes = fs::read(&path).unwrap();
        let model = TestConfig::new(["unused"]);
        let visits = Visits::default();
        let worker = agent(model.clone(), visits.clone(), false)
            .history(Arc::new(FsHistory::new(dir.path())));
        let chat = worker.conversation_with_id("case").unwrap();
        assert!(chat.recover().await.is_err());
        assert!(worker.resume(original).await.is_err());
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert!(model.requests().is_empty());
        assert!(visits.0.lock().unwrap().is_empty());
    }
}
#[tokio::test]
async fn malformed_live_batch_keeps_usage_without_side_effects_or_broken_history() {
    for invalid in [
        ToolCall::new("lookup", json!([])),
        ToolCall::new("  ", json!({})),
        calls()[0].clone(),
    ] {
        let response =
            ModelResponse::calls(vec![calls()[0].clone(), invalid]).with_usage(ag2::UsageDetails {
                prompt_tokens: Some(6),
                completion_tokens: Some(1),
                total_tokens: Some(7),
                ..Default::default()
            });
        let source = [Event::request("test"), Event::response(&response)];
        assert!(Replay::inspect(&source).is_err());
        let visits = Visits::default();
        let model = TestConfig::new([Step::from(response), Step::from("corrected")]);
        let chat = agent(model.clone(), visits.clone(), false)
            .conversation()
            .unwrap();
        let failure = chat.ask("test").await;
        assert!(
            visits.0.lock().unwrap().is_empty(),
            "malformed batch dispatched a sibling"
        );
        assert!(matches!(failure, Err(Error::Provider(_))));
        assert_eq!(model.requests().len(), 1);
        assert_eq!(
            chat.usage_report().await.unwrap().total.total_tokens,
            Some(7)
        );
        let replay = Replay::inspect(&chat.history().await.unwrap()).unwrap();
        assert_eq!(replay.point(), &ReplayPoint::Model);
        assert_eq!(chat.recover().await.unwrap().body, "corrected");
        assert_eq!(chat.usage_report().await.unwrap().records.len(), 1);
    }
}
#[tokio::test]
async fn malformed_output_parts_do_not_poison_a_saved_transcript() {
    for input in [
        ag2::Input::image(vec![], "image/png"),
        ag2::Input::image_url("  "),
        ag2::Input::file_id("", None),
    ] {
        let response = ModelResponse::from_parts([input]);
        let config = TestConfig::new([Step::from(response), Step::from("fixed")]);
        let chat = Agent::new("desk", config).conversation().unwrap();
        assert!(matches!(
            chat.ask("return media").await,
            Err(Error::Provider(_))
        ));
        assert_eq!(
            Replay::inspect(&chat.history().await.unwrap())
                .unwrap()
                .point(),
            &ReplayPoint::Model
        );
        assert_eq!(chat.recover().await.unwrap().body, "fixed");
    }
}
#[tokio::test]
async fn approval_survives_failed_admission_before_any_tool_runs() {
    let calls = calls();
    let model = TestConfig::new([
        Step::from(ModelResponse::calls(calls)),
        Step::from("approved"),
    ]);
    let visits = Visits::default();
    let base = agent(model, visits.clone(), true);
    let chat = base
        .clone()
        .limits(ag2::Limits {
            tool_calls: Some(1),
            ..Default::default()
        })
        .conversation_with_id("approvals")
        .unwrap();
    let Err(Error::ApprovalRequired(pending)) = chat.ask("go").await else {
        panic!("expected approval")
    };
    let before = chat.history().await.unwrap();
    assert!(matches!(
        chat.approve(*pending.clone(), true).await,
        Err(Error::Limit(ag2::Limit::ToolCalls))
    ));
    assert_eq!(chat.history().await.unwrap(), before);
    assert!(visits.0.lock().unwrap().is_empty());
    assert_eq!(base.approve(*pending, true).await.unwrap().body, "approved");
    assert_eq!(visits.0.lock().unwrap().len(), 2);
}
#[tokio::test]
async fn incomplete_server_action_never_reaches_history_or_local_dispatch() {
    use ag2::builtin::BuiltinResult;
    let action = BuiltinResult::new("remote", "lookup", json!({"key":"unexpected"}));
    let mut broken = action.clone();
    broken.result.parts.push(ag2::Input::file_id("", None));
    for results in [
        vec![broken],
        vec![action.clone(), action.clone()],
        vec![BuiltinResult::new("", "lookup", json!({}))],
    ] {
        let response = ModelResponse {
            builtin_results: results,
            ..ModelResponse::calls(calls())
        };
        let visits = Visits::default();
        let model = TestConfig::new([Step::from(response), Step::from("fixed")]);
        let chat = agent(model, visits.clone(), false).conversation().unwrap();
        assert!(matches!(chat.ask("go").await, Err(Error::Provider(_))));
        assert!(visits.0.lock().unwrap().is_empty());
        let history = chat.history().await.unwrap();
        assert!(
            !history
                .iter()
                .any(|e| matches!(e, Event::Observation(o) if o.builtin_result().is_some()))
        );
        assert_eq!(
            Replay::inspect(&history).unwrap().point(),
            &ReplayPoint::Model
        );
        assert_eq!(chat.recover().await.unwrap().body, "fixed");
    }
}
