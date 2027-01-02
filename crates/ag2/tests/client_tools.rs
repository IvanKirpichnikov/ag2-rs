use ag2::{
    Agent, Error, Event, ModelResponse, OverflowPolicy, ToolCall, ToolResult, ToolSchema, tool,
};
use ag2_testing::{Step, TestConfig};
use serde_json::json;

fn client(name: &str) -> ToolSchema {
    ToolSchema {
        name: name.into(),
        parameters: json!({"type":"object","properties":{}}),
        ..Default::default()
    }
}

#[tool]
fn local() -> String {
    "server".into()
}

#[tokio::test]
async fn mixed_calls_pause_after_local_completion_and_resume_in_model_order() {
    let calls = vec![
        ToolCall::new("pick", json!({})),
        ToolCall::new("local", json!({})),
        ToolCall::new("preview", json!({})),
    ];
    let mut response = ModelResponse::text("done");
    response.metadata = json!({"model":"resolved","score":0.76});
    let model = TestConfig::new([
        Step::from(ModelResponse::calls(calls.clone())),
        Step::from(response),
    ]);
    let agent = Agent::new("desk", model.clone())
        .tool(local)
        .client_tools([client("pick"), client("preview")])
        .unwrap();
    let conversation = agent.conversation().unwrap();
    let Err(Error::ClientToolsRequired(todo)) = conversation.ask("start").await else {
        panic!("expected client tools")
    };
    assert_eq!(todo, vec![calls[0].clone(), calls[2].clone()]);
    let before = conversation.history().await.unwrap();
    assert_eq!(
        before
            .iter()
            .filter(|e| matches!(e, Event::ToolResult(_)))
            .count(),
        1
    );
    let first = todo[0].id.clone();
    let last = todo[1].id.clone();
    for invalid in [
        vec![(first.clone(), ToolResult::new("incomplete"))],
        vec![
            (first.clone(), ToolResult::new("a")),
            (first.clone(), ToolResult::new("b")),
        ],
        vec![
            (first.clone(), ToolResult::finish("fake")),
            (last.clone(), ToolResult::new("z")),
        ],
        vec![
            (first.clone(), ToolResult::new("a")),
            (last.clone(), ToolResult::new("z")),
            (calls[1].id.clone(), ToolResult::new("spoof")),
        ],
    ] {
        assert!(conversation.client_results(invalid).await.is_err());
        assert_eq!(conversation.history().await.unwrap(), before);
    }
    let supplied = [(last, ToolResult::new("z")), (first, ToolResult::new("a"))];
    let mut run = conversation.client_results_run(supplied.clone());
    let mut events = run.subscribe(1, OverflowPolicy::Wait).await.unwrap();
    run.start();
    let mut outputs = Vec::new();
    while let Some(event) = events.recv().await {
        if matches!(event, Event::ToolResult(_)) {
            outputs.push(event.tool_output().unwrap());
        }
    }
    assert_eq!(outputs, vec![ToolResult::new("a"), ToolResult::new("z")]);
    let result = run.result().await.unwrap();
    assert_eq!(result.content, "done");
    assert_eq!(result.metadata["score"], 0.76);
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages[2..]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        ["a", "server", "z"]
    );
    assert!(conversation.client_results(supplied).await.is_err());
    assert_eq!(model.requests().len(), 2);
}

#[test]
fn client_tools_never_shadow_registered_names() {
    let agent = Agent::new("desk", TestConfig::new(["ok"])).tool(local);
    assert!(agent.clone().client_tools([client("local")]).is_err());
    assert!(agent.client_tools([client("a"), client("a")]).is_err());
}

#[tokio::test]
async fn approvals_cannot_be_bypassed_by_submitting_external_results() {
    let calls = vec![
        ToolCall::new("pick", json!({})),
        ToolCall::new("local", json!({})),
    ];
    let model = TestConfig::new([
        Step::from(ModelResponse::calls(calls.clone())),
        Step::from("approved"),
    ]);
    let agent = Agent::new("desk", model)
        .tool(ag2::RegisteredTool::new(local).approval_required())
        .client_tools([client("pick")])
        .unwrap();
    let conversation = agent.conversation().unwrap();
    let Err(Error::ApprovalRequired(pending)) = conversation.ask("use").await else {
        panic!("missing approval")
    };
    let answer = [(calls[0].id.clone(), ToolResult::new("ok"))];
    assert!(matches!(
        conversation.client_results(answer.clone()).await,
        Err(Error::ApprovalRequired(_))
    ));
    assert!(matches!(
        conversation.approve_run(*pending, true).result().await,
        Err(Error::ClientToolsRequired(_))
    ));
    assert_eq!(
        conversation.client_results(answer).await.unwrap().body,
        "approved"
    );
}
#[tokio::test]
async fn client_results_never_mutate_an_unverified_transcript() {
    use ag2::{History, MemoryHistory};
    use std::sync::Arc;
    let call = ToolCall::new("pick", json!({}));
    let store = Arc::new(MemoryHistory::default());
    let model = TestConfig::new([Step::from(call.clone()), Step::from("unused")]);
    let chat = Agent::new("desk", model.clone())
        .history(store.clone())
        .client_tools([client("pick")])
        .unwrap()
        .conversation()
        .unwrap();
    assert!(matches!(
        chat.ask("choose").await,
        Err(Error::ClientToolsRequired(_))
    ));
    store
        .append(
            chat.id(),
            &[Event::Unknown(json!({"__event__":"unsupported"}))],
        )
        .await
        .unwrap();
    let before = chat.history().await.unwrap();
    assert!(
        chat.client_results([(call.id, ToolResult::new("chosen"))])
            .await
            .is_err()
    );
    assert_eq!(chat.history().await.unwrap(), before);
    assert_eq!(model.requests().len(), 1);
}
