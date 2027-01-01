use ag2::{
    Agent, Concurrency, Context, Error, Event, ModelResponse, Plugin, PluginExit, PluginSession,
    RegisteredTool, Role, RunOptions, ToolCall, ToolRequest, ToolSchema, TypedContainer,
    froodi::{DefaultScope::Request, registry},
    tool,
    tower::service_fn,
};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::{
    sync::Notify,
    time::{Duration, timeout},
};

fn call(name: &str) -> ToolCall {
    ToolCall::new(name, json!({}))
}
fn named(name: &str, label: &'static str) -> RegisteredTool {
    RegisteredTool::dynamic(
        ToolSchema {
            name: name.into(),
            description: label.into(),
            parameters: json!({"type":"object"}),
            output_schema: None,
        },
        service_fn(move |_: ToolRequest| async move { Ok::<_, Error>(json!(label)) }),
    )
}

#[tool]
fn toggle(ctx: Context) -> Result<bool, Error> {
    let next = ctx.variables.get("enabled") != Some(json!(true));
    ctx.variables.set("enabled", next)?;
    Ok(next)
}

fn feature() -> Plugin {
    Plugin::new("editor", |ctx| async move {
        if ctx.variables.get("editor") != Some(json!(true)) {
            return Ok(None);
        }
        Ok(Some(
            PluginSession::new()
                .prompt("editor mode")
                .tool(toggle)
                .dynamic_tools(|ctx| async move {
                    assert!(matches!(
                        ctx.event.as_deref(),
                        Some(Event::ModelRequest(_) | Event::ToolResults(_))
                    ));
                    if ctx.variables.get("enabled") == Some(json!(true)) {
                        Ok(vec![named("edit", "edited")])
                    } else {
                        Ok(vec![])
                    }
                }),
        ))
    })
}

#[tokio::test]
async fn switch_catalog_between_model_calls_without_changing_the_outstanding_batch() {
    let model = TestConfig::new([
        Step::from(call("toggle")),
        Step::from(ModelResponse::calls(vec![call("toggle"), call("edit")])),
        Step::from(call("edit")),
        Step::from("done"),
        Step::from("next"),
    ]);
    let agent = Agent::new("desk", model.clone())
        .concurrency(Concurrency::Sequential)
        .plugin(feature());
    let reply = agent
        .run("enable")
        .unwrap()
        .options(RunOptions::new().variable("editor", true))
        .unwrap()
        .result()
        .await
        .unwrap();
    assert_eq!(reply.tool_errors.len(), 1);
    assert!(matches!(&reply.tool_errors[0], Error::Config(_)));
    reply.ask("next").await.unwrap();
    let req = model.requests();
    let lists: Vec<_> = req
        .iter()
        .map(|r| r.tools.iter().map(|s| s.name.as_str()).collect::<Vec<_>>())
        .collect();
    assert_eq!(
        lists,
        [
            vec!["toggle"],
            vec!["edit", "toggle"],
            vec!["toggle"],
            vec!["toggle"],
            vec![]
        ]
    );
    assert_eq!(req[2].messages.last().unwrap().content, "edited");
    assert_eq!(
        req[3].messages.last().unwrap().content,
        "Tool execution failed"
    );
    assert_eq!(req[0].messages[0].content, "editor mode");
    assert_eq!(req[4].messages[0].role, Role::User);
    assert!(agent.tool_schemas().is_empty());
}

#[tokio::test]
async fn local_and_client_then_first_plugin_then_discovered_catalogs() {
    let plugin = Plugin::new("first", |_| async {
        Ok(Some(PluginSession::new().tools([
            named("a", "plugin"),
            named("b", "plugin"),
            named("c", "plugin"),
            named("d", "plugin").discovered(),
            named("e", "first-discovered").discovered(),
        ])))
    });
    let other = Plugin::new("second", |_| async {
        Ok(Some(PluginSession::new().tools([
            named("b", "later"),
            named("e", "later").discovered(),
        ])))
    });
    let model = TestConfig::new([
        Step::from(ModelResponse::calls(vec![
            call("a"),
            call("b"),
            call("d"),
            call("e"),
        ])),
        Step::from("done"),
    ]);
    let agent = Agent::new("agent", model.clone())
        .tool(named("a", "local"))
        .plugin(plugin)
        .plugin(other)
        .tool(named("b", "remote").discovered())
        .tool(named("d", "original").discovered())
        .client_tools([named("c", "client").schema])
        .unwrap();
    agent.ask("start").await.unwrap();
    let requests = model.requests();
    let tools: Vec<_> = requests[0]
        .tools
        .iter()
        .map(|t| (t.name.as_str(), t.description.as_str()))
        .collect();
    assert_eq!(
        tools,
        [
            ("a", "local"),
            ("b", "plugin"),
            ("d", "original"),
            ("e", "first-discovered"),
            ("c", "client")
        ]
    );
    let results: Vec<_> = requests[1]
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(results, ["local", "plugin", "original", "first-discovered"]);
}

#[tokio::test]
async fn one_shot_and_persistent_extensions_cannot_modify_a_sibling() {
    let model = TestConfig::new(["first", "second"]);
    let base =
        Agent::new("desk", model.clone()).options(RunOptions::new().variable("editor", true));
    let configured = base.clone().plugin(feature());
    let run = configured
        .run("extended")
        .unwrap()
        .options(RunOptions::new().plugin(Plugin::new("once", |_| async {
            Ok(Some(PluginSession::new().tool(named("extra", "once"))))
        })))
        .unwrap();
    let (a, b) = tokio::join!(run.result(), base.ask("plain"));
    let first = a.unwrap();
    b.unwrap();
    first.ask("next").await.unwrap();
    let mut counts: Vec<_> = model
        .requests()
        .into_iter()
        .map(|r| r.tools.len())
        .collect();
    counts.sort();
    assert_eq!(counts, [0, 1, 2]);
    assert!(base.tool_schemas().is_empty());
}

type Trace = Arc<Mutex<Vec<String>>>;
fn trace(name: &'static str, log: Trace) -> Plugin {
    Plugin::new(name, move |ctx| {
        let log = log.clone();
        async move {
            ctx.get::<u32>().await?;
            log.lock().unwrap().push(format!("open {name}"));
            Ok(Some(PluginSession::new().on_close(
                move |exit| async move {
                    tokio::task::yield_now().await;
                    assert_eq!(*ctx.get::<u32>().await.unwrap(), 7);
                    log.lock().unwrap().push(format!("close {name} {exit:?}"));
                },
            )))
        }
    })
}
fn tracked(log: &Trace, model: TestConfig) -> Agent<String, TestConfig> {
    let app = TypedContainer::new(registry! {
        provide(Request,||Ok(7u32),finalizer={
            let log=log.clone();
            move|_:Arc<u32>|log.lock().unwrap().push("request".to_owned())
        }),
    });
    Agent::new("trace", model)
        .typed_container(app)
        .plugin(trace("a", log.clone()))
        .plugin(trace("b", log.clone()))
}
fn verify(log: &Trace, exit: PluginExit) {
    assert_eq!(
        *log.lock().unwrap(),
        [
            "open a".to_owned(),
            "open b".to_owned(),
            format!("close b {exit:?}"),
            format!("close a {exit:?}"),
            "request".to_owned()
        ]
    );
}

#[tokio::test]
async fn plugins_unwind_before_request_cleanup_on_success_and_model_error() {
    let log = Trace::default();
    let agent = tracked(
        &log,
        TestConfig::new([Step::from("ok"), Step::Fail("offline".into())]),
    );
    let reply = agent.ask("first").await.unwrap();
    verify(&log, PluginExit::Completed);
    log.lock().unwrap().clear();
    assert!(matches!(reply.ask("next").await, Err(Error::Provider(_))));
    verify(&log, PluginExit::Failed);
}

#[tokio::test]
async fn open_or_discovery_error_unwinds_only_acquired_resources() {
    for broken in [
        Plugin::new("bad", |_| async {
            Err(Error::Config("bad initializer".into()))
        }),
        Plugin::new("bad", |_| async {
            Ok(Some(PluginSession::new().dynamic_tools(|_| async {
                Err(Error::Config("bad catalog".into()))
            })))
        }),
    ] {
        let log = Trace::default();
        let model = TestConfig::new(["unreachable"]);
        let agent = tracked(&log, model.clone()).plugin(broken);
        assert!(matches!(agent.ask("start").await, Err(Error::Config(_))));
        verify(&log, PluginExit::Failed);
        assert!(model.requests().is_empty());
    }
}

fn suspended(entered: Arc<Notify>) -> Plugin {
    Plugin::new("waiting", move |_| {
        let entered = entered.clone();
        async move {
            entered.notify_one();
            std::future::pending().await
        }
    })
}
#[tokio::test]
async fn cancellation_of_a_child_while_opening_waits_for_nested_cleanup() {
    let log = Trace::default();
    let entered = Arc::new(Notify::new());
    let child = tracked(&log, TestConfig::new(["unreachable"]))
        .plugin(suspended(entered.clone()))
        .inheritance(ag2::Inheritance::Independent);
    let agent = Agent::new(
        "parent",
        TestConfig::new([ToolCall::new("task_trace", json!({"objective":"test"}))]),
    )
    .tool(child.as_tool("delegate"));
    let mut run = agent.run("start").unwrap();
    run.start();
    timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    run.cancel().await.unwrap();
    verify(&log, PluginExit::Cancelled);
}

#[tokio::test]
async fn cancellation_while_opening_waits_for_async_cleanup() {
    let log = Trace::default();
    let entered = Arc::new(Notify::new());
    let agent = tracked(&log, TestConfig::new(["unreachable"])).plugin(suspended(entered.clone()));
    let mut run = agent.run("start").unwrap();
    run.start();
    timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    run.cancel().await.unwrap();
    verify(&log, PluginExit::Cancelled);
}

fn gated(name: &'static str) -> Plugin {
    Plugin::new(name, |_| async {
        Ok(Some(
            PluginSession::new().tool(named("save", "saved").approval_required()),
        ))
    })
}
#[tokio::test]
async fn approval_cannot_fall_back_to_remote_or_another_plugin_and_remains_consumable() {
    let log = Trace::default();
    let model = TestConfig::new([Step::from(call("save")), Step::from("done")]);
    let chat = tracked(&log, model.clone())
        .tool(named("save", "remote").discovered())
        .conversation()
        .unwrap();
    let run = chat
        .run("start")
        .options(RunOptions::new().plugin(gated("original")))
        .unwrap();
    let Err(Error::ApprovalRequired(pending)) = run.result().await else {
        panic!()
    };
    verify(&log, PluginExit::Interrupted);
    assert!(matches!(
        chat.approve(*pending.clone(), true).await,
        Err(Error::Config(_))
    ));
    let changed = chat
        .approve_run(*pending.clone(), true)
        .options(RunOptions::new().plugin(gated("other")))
        .unwrap();
    assert!(matches!(changed.result().await, Err(Error::Config(_))));
    let ok = chat
        .approve_run(*pending, true)
        .options(RunOptions::new().plugin(gated("original")))
        .unwrap();
    ok.result().await.unwrap();
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages.last().unwrap().content, "saved");
}

#[tokio::test]
async fn duplicate_plugin_names_are_rejected_before_initialization() {
    let log = Trace::default();
    let agent = tracked(&log, TestConfig::new(["unreachable"])).plugin(trace("a", log.clone()));
    assert!(matches!(agent.ask("test").await, Err(Error::Config(_))));
    assert!(log.lock().unwrap().is_empty());
}
#[tokio::test]
async fn plugin_sees_the_persisted_trigger_and_replay_checks_its_binding() {
    let saved = Arc::new(Mutex::new(None));
    let observed = saved.clone();
    let plugin = Plugin::new("safe", move |ctx| {
        *observed.lock().unwrap() = ctx.event;
        async {
            Ok(Some(
                PluginSession::new().tool(named("read", "plugin").idempotent()),
            ))
        }
    });
    let config = TestConfig::new([Step::from(call("read")), Step::from("done")]);
    let first = Agent::new("desk", config)
        .plugin(plugin.clone())
        .ask("go")
        .await
        .unwrap();
    let history = first.history().await.unwrap();
    assert_eq!(saved.lock().unwrap().as_deref(), history.first());
    let partial: Vec<_> = history
        .into_iter()
        .take_while(|e| !matches!(e, Event::ToolResult(_)))
        .collect();
    let second = TestConfig::new(["resumed"]);
    let agent = Agent::new("desk", second.clone())
        .tool(named("read", "fallback").discovered().idempotent());
    let chat = agent.conversation().unwrap();
    assert!(matches!(
        chat.resume(partial.clone()).await,
        Err(Error::Config(_))
    ));
    assert!(chat.history().await.unwrap().is_empty());
    let restored = chat
        .resume_run(partial)
        .options(RunOptions::new().plugin(plugin))
        .unwrap()
        .result()
        .await
        .unwrap();
    assert_eq!(restored.content, "resumed");
    assert_eq!(
        second.requests()[0].messages.last().unwrap().content,
        "plugin"
    );
}
