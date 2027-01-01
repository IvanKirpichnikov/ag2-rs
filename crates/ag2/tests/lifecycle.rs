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

#[tokio::test]
async fn subscriptions_end_with_their_own_run_even_when_turns_are_queued() {
    let agent = Agent::new("a", TestConfig::new(["first", "second"]));
    let convo = agent.conversation().unwrap();
    let mut all = convo.subscribe(8, OverflowPolicy::Wait).await.unwrap();
    let first = convo.run("one");
    let second = convo.run("two");
    let mut events = second.subscribe(4, OverflowPolicy::Wait).await.unwrap();
    first.result().await.unwrap();
    second.result().await.unwrap();
    assert!(matches!(events.recv().await, Some(Event::ModelRequest(_))));
    assert!(matches!(events.recv().await, Some(Event::ModelResponse(_))));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap(),
        None
    );
    for _ in 0..4 {
        assert!(all.recv().await.is_some());
    }
    let idle = convo.run("cancel");
    let mut stream = idle.subscribe(1, OverflowPolicy::Wait).await.unwrap();
    drop(idle);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), stream.recv())
            .await
            .unwrap(),
        None
    );
}

#[tool]
async fn hold_step(
    context: Context,
    Inject(entered): Inject<tokio::sync::Notify>,
) -> Result<(), Error> {
    context
        .step(|step| async move {
            step.get::<u16>().await?;
            entered.notify_one();
            std::future::pending::<Result<(), Error>>().await
        })
        .await
}

#[tokio::test]
async fn cancel_waits_for_nested_froodi_finalizers_in_child_first_order() {
    use froodi::DefaultScope::Step as StepScope;
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = Container::new(registry! {
        provide(App, || Ok(tokio::sync::Notify::new())),
        provide(Action, || Ok(1u8), finalizer={
            let order = order.clone();
            move |_: Arc<u8>| order.lock().unwrap().push("action")
        }),
        provide(StepScope, |Inject(_): Inject<u8>| Ok(2u16), finalizer={
            let order = order.clone();
            move |_: Arc<u16>| order.lock().unwrap().push("step")
        }),
    });
    let started = app.get::<tokio::sync::Notify>().await.unwrap();
    let agent = Agent::new(
        "a",
        TestConfig::new([ToolCall::new("hold_step", json!({}))]),
    )
    .container(app.clone())
    .tool(hold_step);
    let mut run = agent.run("hold").unwrap();
    run.start();
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    run.cancel().await.unwrap();
    assert_eq!(*order.lock().unwrap(), ["step", "action"]);
    app.close().await;
}
