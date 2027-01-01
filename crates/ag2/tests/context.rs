use ag2::{
    Agent, ChildFailure, Context, Error, Event, Inheritance, Input, PromptedSchema, ResponseSchema,
    RunOptions, ToolCall, ToolErrors, TypedContainer, VariableScope,
    froodi::{DefaultScope::Request, registry},
    tool,
};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[tokio::test]
async fn request_event_allowed_variables_and_froodi_follow_each_layer() {
    let closed = Arc::new(AtomicUsize::new(0));
    let app = TypedContainer::new(registry! {
        provide(Request, ||Ok(17u32), finalizer={
            let closed=closed.clone();
            move|_:Arc<u32>|{closed.fetch_add(1,Ordering::SeqCst);}
        }),
    });
    let config = TestConfig::new(["a", "b", "c"]);
    let agent = Agent::new("desk", config.clone())
        .typed_container(app.clone())
        .prompt("first")
        .options(
            RunOptions::new()
                .variable("locale", "fr")
                .variable("internal", "not-visible"),
        )
        .max_output_tokens(100)
        .dynamic_prompt(&["locale"], |ctx| async move {
            assert!(matches!(&*ctx.event, Event::ModelRequest(_)));
            let inputs = ctx.event.inputs()?;
            assert_eq!(ctx.instructions, "first");
            assert!(ctx.variable("internal").is_none());
            let locale = ctx.variable("locale").unwrap().as_str().unwrap();
            let service = ctx.get::<u32>().await?;
            Ok(format!(
                "{locale}/{}/{service}/{}",
                inputs[0].as_text().unwrap(),
                ctx.max_output_tokens.unwrap()
            ))
        })
        .dynamic_prompt(&[], |ctx| async move {
            assert!(ctx.variable("locale").is_none());
            assert!(ctx.instructions.contains("/17/"));
            Ok("last".into())
        });
    let chat = agent.conversation().unwrap().options(
        RunOptions::new()
            .variable("locale", "en")
            .max_output_tokens(80),
    );
    let one = chat
        .run("one")
        .options(
            RunOptions::new()
                .variable("locale", "ru")
                .max_output_tokens(40),
        )
        .unwrap()
        .result()
        .await
        .unwrap();
    let two = one.ask("two").await.unwrap();
    let three = agent.ask("three").await.unwrap();
    assert_eq!(closed.load(Ordering::SeqCst), 3);
    for ((request, reply), (locale, input, limit)) in config
        .requests()
        .iter()
        .zip([one, two, three])
        .zip([("ru", "one", 40), ("en", "two", 80), ("fr", "three", 100)])
    {
        assert_eq!(
            request.messages[0].content,
            format!("first\n{locale}/{input}/17/{limit}\nlast")
        );
        assert_eq!(request.max_output_tokens, Some(limit));
        assert_eq!(reply.variables.get("locale"), Some(json!(locale)));
        let history = serde_json::to_string(&reply.history().await.unwrap()).unwrap();
        assert!(!history.contains("/17/") && !history.contains("not-visible"));
        assert!(
            !serde_json::to_string(request)
                .unwrap()
                .contains("not-visible")
        );
    }
    app.close().await;
}

#[tool]
fn contribute(ctx: Context) -> String {
    assert_eq!(ctx.variables.get("local"), None);
    assert_eq!(ctx.variables.get("copied"), Some(json!({"n":1})));
    assert_eq!(ctx.variables.get("shared"), Some(json!("old")));
    assert_eq!(ctx.variables.get("fallback"), Some(json!(3)));
    ctx.variables.set("copied", json!({"n":2})).unwrap();
    ctx.variables.set("shared", "updated").unwrap();
    ctx.variables.set("child_only", true).unwrap();
    "ok".into()
}

#[tokio::test]
async fn delegation_is_independent_of_froodi_inheritance_and_respects_declarations() {
    let child_model = TestConfig::new([
        Step::from(ToolCall::new("contribute", json!({}))),
        Step::from("child"),
    ]);
    let child = Agent::new("worker", child_model.clone())
        .inheritance(Inheritance::Independent)
        .max_output_tokens(12)
        .options(
            RunOptions::new()
                .variable("copied", 0)
                .variable("fallback", 3),
        )
        .tool(contribute)
        .tool_errors(ToolErrors::Abort);
    let parent = Agent::new(
        "root",
        TestConfig::new([
            Step::from(ToolCall::new("task_worker", json!({"objective":"update"}))),
            Step::from("done"),
        ]),
    )
    .options(
        RunOptions::new()
            .scoped("local", 42, VariableScope::Local)
            .variable("copied", json!({"n":1}))
            .scoped("shared", "old", VariableScope::Shared),
    )
    .max_output_tokens(52)
    .tool(child.as_tool("delegate"))
    .child_failure(ChildFailure::Propagate)
    .response(ResponseSchema::<String>::new().then(|s, ctx| async move {
        assert_eq!(ctx.variables.get("shared"), Some(json!("updated")));
        Ok::<_, Error>(s)
    }));
    let reply = parent
        .run("go")
        .unwrap()
        .options(RunOptions::new().variable("local", 123))
        .unwrap()
        .result()
        .await
        .unwrap();
    assert_eq!(reply.variables.get("local"), Some(json!(123)));
    assert_eq!(reply.variables.get("copied"), Some(json!({"n":1})));
    assert_eq!(reply.variables.get("shared"), Some(json!("updated")));
    assert_eq!(reply.variables.get("child_only"), None);
    assert_eq!(child_model.requests()[0].max_output_tokens, Some(12));
}

#[tool]
async fn update(ctx: Context) -> String {
    let prev = ctx.variables.get("message").unwrap();
    tokio::task::yield_now().await;
    ctx.variables.set("message", ctx.conversation_id).unwrap();
    prev.as_str().unwrap().to_owned()
}

#[tokio::test]
async fn concurrent_conversations_have_distinct_roots_even_for_shared_bindings() {
    let model = TestConfig::new([
        Step::from(ToolCall::new("update", json!({}))),
        Step::from("done"),
    ]);
    let agent = Agent::new("app", model.clone())
        .options(RunOptions::new().scoped("message", "default", VariableScope::Shared))
        .tool(update)
        .dynamic_prompt(&["message"], |ctx| async move {
            tokio::task::yield_now().await;
            Ok(ctx
                .variable("message")
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned())
        });
    let a = agent
        .conversation_with_id("a")
        .unwrap()
        .options(RunOptions::new().variable("message", "A"));
    let b = agent
        .conversation_with_id("b")
        .unwrap()
        .options(RunOptions::new().variable("message", "B"));
    let (a, b) = tokio::join!(a.ask("A"), b.ask("B"));
    assert_eq!(a.unwrap().variables.get("message"), Some(json!("a")));
    assert_eq!(b.unwrap().variables.get("message"), Some(json!("b")));
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    for req in requests {
        assert_eq!(req.messages[0].content, req.messages[1].content);
    }
}

#[tokio::test]
async fn explicit_prompt_overrides_callbacks_and_retains_the_response_contract() {
    let model = TestConfig::new([r#"{"data":2}"#]);
    let agent = Agent::new("test", model.clone())
        .prompt("default")
        .dynamic_prompt(&[], |_| async { panic!("overridden") })
        .response(PromptedSchema::<u32>::new().template("schema {schema}"));
    let reply = agent
        .run("test")
        .unwrap()
        .options(RunOptions::new().prompt("override"))
        .unwrap()
        .result()
        .await
        .unwrap();
    assert_eq!(reply.content, 2);
    assert!(
        model.requests()[0].messages[0]
            .content
            .starts_with("override\nschema ")
    );
}

#[tokio::test]
async fn invalid_bindings_fail_before_writing_history_or_calling_a_model() {
    let model = TestConfig::new(["must not run"]);
    let chat = Agent::new("test", model.clone())
        .options(RunOptions::new().scoped("secret", "no", VariableScope::Local))
        .conversation()
        .unwrap();
    for options in [
        RunOptions::new().variable("ag:status", "injected"),
        RunOptions::new().variable("a2a:tenant", "injected"),
        RunOptions::new().variable(" ", 0),
        RunOptions::new().scoped("secret", "leak", VariableScope::Shared),
    ] {
        assert!(matches!(
            chat.run("test").options(options).unwrap().result().await,
            Err(Error::Config(_))
        ));
    }
    assert!(model.requests().is_empty());
    assert!(chat.history().await.unwrap().is_empty());
}

#[tokio::test]
async fn child_cannot_create_a_new_shared_binding() {
    let model = TestConfig::new(["unreachable"]);
    let child = Agent::new("bad", model.clone()).options(RunOptions::new().scoped(
        "x",
        0,
        VariableScope::Shared,
    ));
    let agent = Agent::new(
        "test",
        TestConfig::new([ToolCall::new("task_bad", json!({"objective":"go"}))]),
    )
    .tool(child.as_tool("test"))
    .tool_errors(ToolErrors::Abort);
    assert!(matches!(agent.ask("test").await, Err(Error::Config(_))));
    assert!(model.requests().is_empty());
}

#[tokio::test]
async fn failed_render_skips_the_model_and_can_be_recovered_with_options() {
    let model = TestConfig::new(["done"]);
    let chat = Agent::new("test", model.clone())
        .dynamic_prompt(&["lang"], |ctx| async move {
            assert_eq!(ctx.event.inputs()?, [Input::text("hello")]);
            ctx.variable("lang")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| Error::Config("missing lang".into()))
        })
        .conversation()
        .unwrap();
    assert!(matches!(chat.ask("hello").await, Err(Error::Config(_))));
    assert!(model.requests().is_empty());
    let reply = chat
        .recover_run()
        .options(RunOptions::new().variable("lang", "en"))
        .unwrap()
        .result()
        .await
        .unwrap();
    assert_eq!(reply.content, "done");
    assert_eq!(model.requests()[0].messages[0].content, "en");
}
