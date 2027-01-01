use ag2::{
    froodi::{
        DefaultScope::{Action, App, Request},
        instance, registry,
    },
    *,
};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

#[tool]
async fn scale(
    value: u32,
    Inject(factor): Inject<u32>,
    InjectTransient(offset): InjectTransient<i32>,
) -> i32 {
    (value * *factor) as i32 + offset
}
#[tokio::test]
async fn injects_services_without_disclosing_them() {
    let count = Arc::new(AtomicUsize::new(0));
    let app = TypedContainer::new(registry! {
        provide(Request,|| Ok(3_u32),finalizer={
            let count=count.clone();
            move |_:Arc<u32>|{count.fetch_add(1,Ordering::SeqCst);}
        }),
        provide(Action,||Ok(1_i32)),
    });
    let config = TestConfig::new([
        Step::from(ToolCall::new("scale", json!({"value":5}))),
        Step::from("16"),
    ]);
    let agent = Agent::new("a", config.clone())
        .typed_container(app.clone())
        .tool(scale);
    let response = agent.ask("calculate").await.unwrap();
    let req = &config.requests()[1];
    let props = req.tools[0].parameters["properties"].as_object().unwrap();
    assert_eq!(props.keys().collect::<Vec<_>>(), ["value"]);
    assert_eq!(req.messages[2].content, "16");
    assert_eq!(count.load(Ordering::SeqCst), 1);
    response.conversation.close().await;
    app.close().await;
}

#[tool]
fn inspect_value(Inject(x): Inject<String>) -> String {
    x.to_string()
}
#[tokio::test]
async fn accepts_external_dynamic_container_and_leaves_it_open() {
    let app = Container::new(registry! {provide(App,instance("ok".to_owned()))});
    let config = TestConfig::new([
        Step::from(ToolCall::new("inspect_value", json!({}))),
        Step::from("done"),
    ]);
    let agent = Agent::new("inspector", config.clone())
        .container(app.clone())
        .tool(inspect_value);
    agent
        .ask("inspect")
        .await
        .unwrap()
        .conversation
        .close()
        .await;
    assert_eq!(&*app.get::<String>().await.unwrap(), "ok");
    assert_eq!(config.requests()[1].messages[2].content, "ok");
    app.close().await;
}

#[tokio::test]
async fn streaming_detach_and_overflow() {
    let config = TestConfig::new([Step::Stream(vec!["one".into(), "two".into()])]);
    let agent = Agent::new("a", config);
    let mut run = agent.run("go").unwrap();
    let mut full = run.subscribe(2, OverflowPolicy::Wait).await.unwrap();
    let skipped = run.subscribe(1, OverflowPolicy::DropNewest).await.unwrap();
    run.start();
    let handle = run.detach();
    assert!(matches!(full.recv().await, Some(Event::ModelRequest(_))));
    assert_eq!(full.recv().await, Some(Event::TextDelta("one".into())));
    assert_eq!(full.recv().await, Some(Event::TextDelta("two".into())));
    assert!(matches!(full.recv().await, Some(Event::ModelResponse(_))));
    assert_eq!(handle.await.unwrap().unwrap().body, "onetwo");
    assert_eq!(skipped.missed(), 3);
}

#[tokio::test]
async fn child_is_a_tool_with_its_own_history() {
    let child_config = TestConfig::new(["research"]);
    let child = Agent::new("researcher", child_config.clone());
    let config = TestConfig::new([
        Step::from(ToolCall::new(
            "task_researcher",
            json!({"objective":"question","context":"facts"}),
        )),
        Step::from("summary"),
    ]);
    let parent = Agent::new("writer", config.clone())
        .prompt("private")
        .tool(child.as_tool("Delegate research"));
    assert_eq!(parent.ask("write").await.unwrap().body, "summary");
    assert_eq!(config.requests()[1].messages[3].content, "research");
    assert_eq!(
        child_config.requests()[0].messages,
        [Message::new(Role::User, "question\nfacts")]
    );
}

#[tool]
async fn wait_forever() -> String {
    std::future::pending().await
}
#[tokio::test]
async fn explicit_cancel_releases_conversation_and_blocks_unsafe_retries() {
    let config = TestConfig::new([ToolCall::new("wait_forever", json!({}))]);
    let agent = Agent::new("a", config).tool(wait_forever);
    let convo = agent.conversation().unwrap();
    let mut run = convo.run("hold");
    let mut events = run.subscribe(8, OverflowPolicy::Wait).await.unwrap();
    run.start();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !matches!(events.recv().await, Some(Event::ToolCall(_))) {}
        run.cancel().await.unwrap();
    })
    .await
    .unwrap();
    assert!(matches!(convo.recover().await, Err(Error::Unresolved(_))));
    convo.close().await;
}

#[tokio::test]
async fn retries_only_marked_tools_after_interruption() {
    let history = Arc::new(MemoryHistory::default());
    let call = ToolCall::new("inspect_value", json!({}));
    history
        .append(
            "chat",
            &[
                Event::request("inspect"),
                Event::response(&ModelResponse::calls(vec![call])),
            ],
        )
        .await
        .unwrap();
    let config = TestConfig::new(["recovered"]);
    let agent = Agent::new("a", config.clone())
        .history(history)
        .container(Container::new(
            registry! {provide(App,instance("secret".to_string()))},
        ))
        .tool(RegisteredTool::new(inspect_value).idempotent());
    let reply = agent
        .conversation_with_id("chat")
        .unwrap()
        .recover()
        .await
        .unwrap();
    assert_eq!(reply.body, "recovered");
    assert_eq!(config.requests()[0].messages[2].content, "secret");
}
