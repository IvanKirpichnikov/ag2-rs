use ag2::{
    Agent, Error, Event, ModelResponse, Observation, OverflowPolicy, PromptedSchema,
    ResponseErrorKind, ResponseSchema, Role, ToolCall, ToolResult, TypedContainer,
    froodi::{DefaultScope::Request, registry},
    tool,
};
use ag2_testing::{Step, TestConfig};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Deserialize, JsonSchema, Debug, PartialEq)]
struct Draft {
    value: u32,
}

// Application types need neither JSON support nor Clone.
#[derive(Debug, PartialEq)]
struct Checked(u32);

fn checked() -> ResponseSchema<Checked> {
    ResponseSchema::<Draft>::new().map(|d| Ok::<_, ()>(Checked(d.value + 1)))
}

#[tokio::test]
async fn prompted_default_one_native_turn_then_default_again() {
    let config = TestConfig::new([r#"{"value":1}"#, r#"{"data":2}"#, r#"{"value":3}"#]);
    let agent = Agent::new("desk", config.clone())
        .prompt("stay brief")
        .response(PromptedSchema::<Draft>::new().template("use {schema}"));
    let first = agent.ask("first").await.unwrap();
    let _: Draft = first.content;
    let second = first.ask_as::<u32>("second").await.unwrap();
    assert_eq!(second.content, 2);
    let last = second.ask("last").await.unwrap();
    assert_eq!(last.content, Draft { value: 3 });
    let requests = config.requests();
    for req in [&requests[0], &requests[2]] {
        assert!(req.response_schema.is_none());
        assert_eq!(req.messages[0].role, Role::System);
        let schema = req.messages[0]
            .content
            .strip_prefix("stay brief\nuse ")
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(schema).unwrap(),
            ag2::schema::<Draft>()
        );
    }
    assert!(requests[1].response_schema.is_some());
    assert_eq!(requests[1].messages[0].content, "stay brief");
    assert!(
        !serde_json::to_string(&last.history().await.unwrap())
            .unwrap()
            .contains("stay brief")
    );
}

#[tokio::test]
async fn native_default_supports_single_prompted_and_transformed_turns() {
    let model = TestConfig::new([r#"{"data":[1,2]}"#, r#"{"value":4}"#, r#"{"value":6}"#]);
    let agent = Agent::new("native", model.clone()).response_schema::<Draft>();
    let list = agent
        .ask_with("list", PromptedSchema::<Vec<u32>>::new())
        .await
        .unwrap();
    assert_eq!(list.content, [1, 2]);
    let converted = list.ask_with("convert", checked()).await.unwrap();
    assert_eq!(converted.content, Checked(5));
    assert_eq!(converted.body, r#"{"value":4}"#);
    assert_eq!(
        converted.ask("again").await.unwrap().content,
        Draft { value: 6 }
    );
    let requests = model.requests();
    assert!(requests[0].response_schema.is_none());
    assert!(requests[0].messages[0].content.contains("\"data\""));
    for request in &requests[1..] {
        assert_eq!(
            request.response_schema.as_ref().unwrap(),
            &ag2::schema::<Draft>()
        );
        assert_eq!(request.messages[0].role, Role::User);
    }
}

#[tokio::test]
async fn transformed_default_uses_wire_schema_and_froodi_inside_the_request() {
    let closed = Arc::new(AtomicUsize::new(0));
    let container = TypedContainer::new(registry! {
        provide(Request,||Ok(7_u32),finalizer={
            let closed=closed.clone();
            move|_:Arc<u32>|{closed.fetch_add(1,Ordering::SeqCst);}
        }),
    });
    let convert = ResponseSchema::<Draft>::new().then(|data, ctx| async move {
        assert_eq!(ctx.conversation_id.as_ref(), "fixed");
        assert_eq!(ctx.body(), r#"{"value":3}"#);
        let multiplier = ctx.get::<u32>().await?;
        Ok::<_, Error>(Checked(data.value * *multiplier))
    });
    let model = TestConfig::new([r#"{"value":3}"#, "plain", r#"{"value":3}"#]);
    let chat = Agent::new("transform", model.clone())
        .typed_container(container.clone())
        .response(convert)
        .conversation_with_id("fixed")
        .unwrap();
    let first = chat.ask("convert").await.unwrap();
    assert_eq!(first.content, Checked(21));
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    let text = chat
        .run_with("plain", ResponseSchema::<String>::new())
        .result()
        .await
        .unwrap();
    assert_eq!(text.content, "plain");
    assert_eq!(text.ask("again").await.unwrap().content, Checked(21));
    assert_eq!(closed.load(Ordering::SeqCst), 2);
    assert_eq!(
        model.requests()[0].response_schema,
        Some(ag2::schema::<Draft>())
    );
    assert!(model.requests()[1].response_schema.is_none());
    chat.close().await;
    container.close().await;
}

#[tokio::test]
async fn invalid_json_and_user_rejections_expose_body_only_to_explicit_callers() {
    let bad = r#"{"value":"private-wire"}"#;
    let model = TestConfig::new([bad, r#"{"value":4}"#, r#"{"value":"#, "next"]);
    let agent = Agent::new("desk", model.clone()).capability("inspect");
    let chat = agent.conversation().unwrap();
    let run = chat.run_with("first", PromptedSchema::<Draft>::new());
    let mut sub = run.subscribe(10, OverflowPolicy::Wait).await.unwrap();
    let error = run.result().await.err().unwrap();
    assert!(!format!("{error} {error:?}").contains("private-wire"));
    let Error::Response(err) = error else {
        panic!()
    };
    assert_eq!(err.kind, ResponseErrorKind::TypeMismatch);
    assert_eq!(err.line, Some(1));
    assert_eq!(err.body(), bad);
    let mut failed = false;
    while let Some(event) = sub.recv().await {
        if let Event::Observation(o) = event
            && matches!(*o, Observation::TaskFailed(_))
        {
            assert!(!serde_json::to_string(&o).unwrap().contains("private-wire"));
            failed = true;
        }
    }
    assert!(failed);
    let handler = ResponseSchema::<Draft>::new().map(|_| Err::<Checked, _>("private-handler"));
    let error = chat.ask_with("handler", handler).await.err().unwrap();
    assert!(!format!("{error} {error:?}").contains("private-handler"));
    let Error::Response(err) = error else {
        panic!()
    };
    assert_eq!(err.kind, ResponseErrorKind::Handler);
    assert_eq!(err.body(), r#"{"value":4}"#);
    let Err(Error::Response(err)) = chat.ask_as::<Draft>("incomplete").await else {
        panic!()
    };
    assert_eq!(err.kind, ResponseErrorKind::Incomplete);
    assert_eq!(chat.ask("again").await.unwrap().content, "next");
    assert!(model.requests()[3].response_schema.is_none());
    assert!(
        !serde_json::to_string(&chat.history().await.unwrap())
            .unwrap()
            .contains("private-handler")
    );
}

#[tool]
fn finish() -> ToolResult {
    ToolResult::finish(json!({"value":8}))
}
#[tokio::test]
async fn final_tool_and_stream_use_the_same_contract() {
    let config = TestConfig::new([
        Step::from(ToolCall::new("finish", json!({}))),
        Step::Stream(vec!["{\"value\":".into(), "9}".into()]),
    ])
    .persistent();
    let agent = Agent::new("tools", config.clone())
        .tool(finish)
        .response(checked().prompted());
    let reply = agent.ask("tool").await.unwrap();
    assert_eq!(reply.content, Checked(9));
    let reply = reply.run("stream").result().await.unwrap();
    assert_eq!(reply.content, Checked(10));
    assert_eq!(reply.body, r#"{"value":9}"#);
    assert_eq!(config.requests().len(), 2);
    assert!(
        config
            .requests()
            .iter()
            .all(|r| r.response_schema.is_none())
    );
}

#[tokio::test]
async fn child_conversion_error_cannot_enter_the_parent_prompt() {
    let child = Agent::new(
        "private",
        TestConfig::new([ModelResponse::text("private-body")]),
    )
    .response(ResponseSchema::<String>::new().map(|_| Err::<String, _>("private-handler")));
    let model = TestConfig::new([
        Step::from(ToolCall::new("task_private", json!({"objective":"task"}))),
        Step::from("ok"),
    ]);
    let reply = Agent::new("parent", model.clone())
        .tool(child.as_tool("read"))
        .ask("request")
        .await
        .unwrap();
    let Error::Response(error) = &reply.tool_errors[0] else {
        panic!()
    };
    assert_eq!(error.body(), "private-body");
    let sent = serde_json::to_string(&model.requests()).unwrap();
    assert!(!sent.contains("private-body") && !sent.contains("private-handler"));
    assert!(sent.contains("Tool execution failed"));
}
#[tokio::test]
async fn explicit_contract_can_finish_a_paused_turn_without_changing_later_turns() {
    let model = TestConfig::new([
        Step::from(ToolCall::new("finish", json!({}))),
        Step::from("plain"),
    ]);
    let chat = Agent::new("pause", model)
        .tool(ag2::RegisteredTool::new(finish).approval_required())
        .conversation()
        .unwrap();
    let schema = checked().prompted();
    let Err(Error::ApprovalRequired(pending)) = chat.ask_with("call", schema.clone()).await else {
        panic!()
    };
    let confirmed = chat.approve_with(*pending, true, schema).await.unwrap();
    assert_eq!(confirmed.content, Checked(9));
    assert_eq!(confirmed.ask("again").await.unwrap().content, "plain");
}

#[tokio::test]
async fn contract_is_reapplied_after_manual_client_results_and_recovery() {
    let call = ToolCall::new("pick", json!({}));
    let model = TestConfig::new([
        Step::from(call.clone()),
        Step::Fail("offline".into()),
        Step::from(r#"{"value":6}"#),
    ]);
    let chat = Agent::new("client", model)
        .client_tools([ag2::ToolSchema {
            name: "pick".into(),
            parameters: json!({"type":"object"}),
            ..Default::default()
        }])
        .unwrap()
        .conversation()
        .unwrap();
    assert!(matches!(
        chat.ask_with("pick", checked()).await,
        Err(Error::ClientToolsRequired(_))
    ));
    assert!(matches!(
        chat.client_results_with([(call.id, ToolResult::new("yes"))], checked())
            .await,
        Err(Error::Provider(_))
    ));
    let interrupted = chat.history().await.unwrap();
    assert_eq!(
        chat.recover_with(checked()).await.unwrap().content,
        Checked(7)
    );
    let other = Agent::new("client", TestConfig::new([r#"{"value":9}"#]))
        .conversation()
        .unwrap();
    assert_eq!(
        other
            .resume_with(interrupted, checked())
            .await
            .unwrap()
            .content,
        Checked(10)
    );
}
