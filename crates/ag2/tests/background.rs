use ag2::{
    froodi::{
        DefaultScope::{App, Session},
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
use tokio::{
    sync::Notify,
    time::{Duration, timeout},
};

fn submit() -> Step {
    ToolCall::new(
        "background_task_worker",
        json!({"objective":"collect","context":"notes"}),
    )
    .into()
}

#[tool]
async fn pause_worker(task: Task, Inject(gate): Inject<Arc<Notify>>) -> Result<String, Error> {
    task.progress(json!({"page":2})).await?;
    task.progress(json!({"ready":true})).await?;
    gate.notified().await;
    Ok("saved".into())
}

fn gated(steps: Vec<Step>) -> (Agent<String, TestConfig>, Arc<Notify>, TestConfig) {
    let gate = Arc::new(Notify::new());
    let child = TestConfig::new([
        Step::from(ToolCall::new("pause_worker", json!({}))),
        Step::from(
            ModelResponse::text("answer").with_usage(
                Usage {
                    input_tokens: 4,
                    output_tokens: 3,
                }
                .into(),
            ),
        ),
    ]);
    let worker = Agent::new("worker", child.clone()).tool(pause_worker);
    let agent = Agent::new("parent", TestConfig::new(steps))
        .container(Container::new(
            registry! {provide(App,instance(gate.clone()))},
        ))
        .tool(worker.as_background_tool("Collect results"));
    (agent, gate, child)
}

async fn wait_ready(chat: &Conversation) -> BackgroundTask {
    timeout(Duration::from_secs(5), async {
        loop {
            let jobs = chat.background_tasks().await.unwrap();
            if let Some(task) = jobs.first()
                && task.progress.contains_key("ready")
            {
                return task.clone();
            }
            assert!(jobs.iter().all(|job| !job.state.is_terminal()), "{jobs:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("child must publish progress")
}

#[tokio::test]
async fn siblings_cannot_read_or_cancel_jobs_and_local_run_stream_ends() {
    let (parent, gate, child) = gated(vec![submit(), "ok".into(), "more".into(), "last".into()]);
    let chat = parent.conversation().unwrap();
    let task = Task::new("tenant", "assignment");
    let run = chat.run("go").with_task(task.clone()).unwrap();
    let mut local = run.subscribe(32, OverflowPolicy::Wait).await.unwrap();
    let reply = run.result().await.unwrap();
    timeout(Duration::from_secs(2), async {
        while let Some(event) = local.recv().await {
            if let Event::Observation(o) = event {
                assert!(!matches!(*o, Observation::Child(_)));
            }
        }
    })
    .await
    .unwrap();
    let bg = wait_ready(&chat).await;
    assert_eq!(bg.parent_task_id.as_deref(), Some(task.id()));
    assert_eq!(bg.progress["page"], 2);
    assert_eq!(reply.usage.total(), 0);
    assert_eq!(
        child.requests()[0].messages,
        [Message::new(Role::User, "collect\nnotes")]
    );
    let other = parent.conversation().unwrap();
    assert!(other.background(&bg.task_id).await.is_err());
    assert!(other.cancel_background(&bg.task_id).await.is_err());
    assert!(other.background_events(&bg.task_id).await.is_err());
    assert!(
        parent
            .conversation_with_id(format!("ag2-rs.background.{}", chat.id()))
            .is_err()
    );
    let same = parent.conversation_with_id(chat.id()).unwrap();
    gate.notify_one();
    let (a, b) = tokio::join!(
        chat.wait_background(&bg.task_id),
        same.wait_background(&bg.task_id)
    );
    let finished = a.unwrap();
    assert_eq!(finished, b.unwrap());
    assert_eq!(finished.result.as_deref(), Some("answer"));
    assert_eq!(chat.cancel_background(&bg.task_id).await.unwrap(), finished);
    chat.ask("anything?").await.unwrap();
    chat.ask("again?").await.unwrap();
    let history = chat.history().await.unwrap();
    assert_eq!(history.iter().filter(|e|matches!(e,Event::ModelRequest(v) if v["ag2_rs_background"]==json!([bg.task_id]))).count(),1);
    let report = chat.usage_report().await.unwrap();
    assert_eq!(report.total.basic().total(), 7);
    assert_eq!(report.records[0].path, [bg.task_id]);
}

#[tool]
fn confirm() -> String {
    "approved".into()
}

#[tokio::test]
async fn late_spend_and_delivery_preserve_the_pending_approval() {
    let (agent, gate, _) = gated(vec![
        submit(),
        ToolCall::new("confirm", json!({})).into(),
        "ok".into(),
    ]);
    let chat = agent
        .clone()
        .tool(RegisteredTool::new(confirm).approval_required())
        .conversation()
        .unwrap();
    let Err(Error::ApprovalRequired(pending)) = chat.ask("go").await else {
        panic!()
    };
    let bg = wait_ready(&chat).await;
    gate.notify_one();
    chat.wait_background(&bg.task_id).await.unwrap();
    assert_eq!(chat.history().await.unwrap().last(), Some(&pending.event()));
    chat.approve(*pending, true).await.unwrap();
    let requests = agent.provider().requests();
    let last = requests.last().unwrap().messages.last().unwrap();
    assert_eq!(
        last.content,
        format!(
            "Background task {} (collect) completed:\nanswer",
            bg.task_id
        )
    );
    let history = chat.history().await.unwrap();
    assert!(history.iter().any(
        |e| matches!(e,Event::ModelRequest(v) if v["starts_turn"]==false && v["origin"]=="service")
    ));
    Replay::try_from(history).unwrap();
}

#[tokio::test]
async fn closing_a_conversation_waits_for_child_cleanup_even_with_a_blocked_reader() {
    let (agent, gate, child) = gated(vec![submit(), "ok".into()]);
    let bus = Arc::new(MemoryEventBus::default());
    let chat = agent.event_bus(bus.clone()).conversation().unwrap();
    chat.ask("go").await.unwrap();
    let bg = wait_ready(&chat).await;
    let _stalled = chat.subscribe(1, OverflowPolicy::Wait).await.unwrap();
    bus.publish(chat.id(), Event::TextDelta("queued".into()))
        .await
        .unwrap();
    // Waiting work is not tied to the lifetime of the completed parent request.
    timeout(Duration::from_secs(3), chat.close()).await.unwrap();
    gate.notify_one();
    assert_eq!(child.requests().len(), 1);
    let state = chat.wait_background(&bg.task_id).await.unwrap();
    assert_eq!(state.state, TaskState::Cancelled);
    assert!(!state.live);
    let events = chat.background_events(&bg.task_id).await.unwrap();
    assert!(
        matches!(events.last(),Some(Event::Observation(o)) if matches!(o.as_ref(), Observation::TaskCancelled(_)))
    );
}

#[tokio::test]
async fn background_work_obeys_the_original_model_call_budget_and_depth() {
    let (agent, gate, child) = gated(vec![submit(), "ok".into()]);
    let chat = agent
        .limits(Limits {
            model_calls: Some(3),
            ..Default::default()
        })
        .conversation()
        .unwrap();
    chat.ask("go").await.unwrap();
    let bg = wait_ready(&chat).await;
    gate.notify_one();
    let state = chat.wait_background(&bg.task_id).await.unwrap();
    assert_eq!(state.state, TaskState::Failed);
    assert_eq!(state.error.as_deref(), Some("Run limit reached"));
    assert_eq!(child.requests().len(), 1);
    let (agent, _, child) = gated(vec![submit()]);
    let chat = agent
        .limits(Limits {
            max_depth: Some(0),
            ..Default::default()
        })
        .conversation()
        .unwrap();
    assert!(matches!(
        chat.ask("go").await,
        Err(Error::Limit(Limit::Depth))
    ));
    assert!(chat.background_tasks().await.unwrap().is_empty());
    assert!(child.requests().is_empty());
}

#[tokio::test]
async fn task_expiry_outlives_the_parent_return() {
    let (agent, _, _) = gated(vec![submit(), "ok".into()]);
    let chat = agent.conversation().unwrap();
    let owner = Task::builder("owner", "index")
        .ttl(Duration::from_millis(450))
        .build();
    chat.run("go")
        .with_task(owner.clone())
        .unwrap()
        .result()
        .await
        .unwrap();
    let bg = wait_ready(&chat).await;
    assert_eq!(owner.state(), TaskState::Completed);
    let state = timeout(Duration::from_secs(3), chat.wait_background(&bg.task_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.state, TaskState::Expired);
}

#[tool]
fn mark(Inject(app): Inject<String>, Inject(counter): Inject<AtomicUsize>) -> String {
    format!("{app}/{}", counter.fetch_add(1, Ordering::SeqCst) + 1)
}
fn resources(name: &str) -> Container {
    Container::new(registry! {
        provide(App,instance(name.to_owned())),
        provide(Session,||Ok(AtomicUsize::new(0))),
    })
}
#[tokio::test]
async fn parent_and_child_use_the_selected_froodi_session() {
    for (mode, worker_value, parent_value) in [
        (Inheritance::SharedApp, "parent/1", "parent/2"),
        (Inheritance::SharedSession, "parent/2", "parent/3"),
        (Inheritance::Independent, "worker/1", "parent/2"),
    ] {
        let marker = Step::from(ToolCall::new("mark", json!({})));
        let script = TestConfig::new([marker.clone(), "child".into()]);
        let child = Agent::new("worker", script.clone())
            .container(resources("worker"))
            .inheritance(mode)
            .tool(mark);
        let model = TestConfig::new([
            marker.clone(),
            submit(),
            "waiting".into(),
            marker,
            "done".into(),
        ]);
        let chat = Agent::new("parent", model.clone())
            .container(resources("parent"))
            .tool(mark)
            .tool(child.as_background_tool("Mark"))
            .conversation()
            .unwrap();
        chat.ask("go").await.unwrap();
        let task = chat.background_tasks().await.unwrap().pop().unwrap();
        chat.wait_background(&task.task_id).await.unwrap();
        chat.ask("more").await.unwrap();
        assert_eq!(
            script.requests()[1].messages.last().unwrap().content,
            worker_value
        );
        assert_eq!(
            model.requests()[4].messages.last().unwrap().content,
            parent_value
        );
        chat.close().await;
    }
}

#[tokio::test]
async fn private_provider_diagnostics_are_redacted() {
    let child = Agent::new(
        "worker",
        TestConfig::new([Step::Fail("private URL".into())]),
    );
    let mut renamed = child.as_background_tool("try");
    renamed.schema.name = "external_work".into();
    let parent = Agent::new(
        "desk",
        TestConfig::new([
            Step::from(ToolCall::new(
                "external_work",
                json!({"objective":"collect"}),
            )),
            "waiting".into(),
            "next".into(),
        ]),
    )
    .tool(renamed);
    let chat = parent.conversation().unwrap();
    chat.ask("go").await.unwrap();
    let id = chat
        .background_tasks()
        .await
        .unwrap()
        .pop()
        .unwrap()
        .task_id;
    let task = chat.wait_background(&id).await.unwrap();
    assert_eq!(task.state, TaskState::Failed);
    chat.ask("status?").await.unwrap();
    let log = serde_json::to_string(&(
        chat.history().await.unwrap(),
        chat.background_events(&id).await.unwrap(),
    ))
    .unwrap();
    assert!(!log.contains("private URL"));
    assert!(log.contains("Model request failed"));
    assert!(
        parent
            .provider()
            .requests()
            .last()
            .unwrap()
            .messages
            .iter()
            .any(|m| m.content.contains("Model request failed"))
    );
}

#[cfg(feature = "fs")]
#[tokio::test]
async fn reopening_an_archive_replays_events_without_restarting_a_worker() {
    use ag2::storage::FsHistory;
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        Agent::new("parent", TestConfig::new(["seen"]))
            .history(Arc::new(FsHistory::new(dir.path())))
            .conversation_with_id("durable")
            .unwrap()
    };
    let (agent, gate, _) = gated(vec![submit(), "ok".into()]);
    let chat = agent
        .history(Arc::new(FsHistory::new(dir.path())))
        .conversation_with_id("durable")
        .unwrap();
    chat.ask("go").await.unwrap();
    let bg = wait_ready(&chat).await;
    let cold = open();
    let copy = cold.background(&bg.task_id).await.unwrap();
    assert!(!copy.live);
    assert_eq!(copy.state, TaskState::Running);
    assert_eq!(copy.progress, bg.progress);
    assert!(cold.wait_background(&bg.task_id).await.is_err());
    assert!(cold.cancel_background(&bg.task_id).await.is_err());
    gate.notify_one();
    let end = chat.wait_background(&bg.task_id).await.unwrap();
    let events = chat.background_events(&bg.task_id).await.unwrap();
    chat.close().await;
    drop(chat);
    let reopened = open();
    assert_eq!(reopened.wait_background(&bg.task_id).await.unwrap(), end);
    assert_eq!(
        reopened.background_events(&bg.task_id).await.unwrap(),
        events
    );
    assert_eq!(
        reopened.usage_report().await.unwrap().total.basic().total(),
        7
    );
    let history = reopened.ask("more").await.unwrap().history().await.unwrap();
    assert_eq!(
        history
            .iter()
            .filter(|e| matches!(e, Event::ModelRequest(v) if v["ag2_rs_background"].is_array()))
            .count(),
        1
    );
}
#[derive(Default)]
struct FaultyJournal {
    history: MemoryHistory,
    fault: AtomicUsize,
    terminals: AtomicUsize,
}

#[async_trait::async_trait]
impl History for FaultyJournal {
    async fn load(&self, id: &str) -> Result<Vec<Event>, Error> {
        self.history.load(id).await
    }
    async fn replace(&self, id: &str, events: &[Event]) -> Result<(), Error> {
        self.history.replace(id, events).await
    }
    async fn append(&self, id: &str, events: &[Event]) -> Result<(), Error> {
        let terminal = events.iter().any(|e| {
            let Event::Observation(o) = e else {
                return false;
            };
            let Observation::Child(d) = o.as_ref() else {
                return false;
            };
            matches!(d.source_event(), Ok(Event::Observation(inner))
                if matches!(inner.as_ref(), Observation::TaskCompleted(_)))
        });
        if terminal {
            let mode = self.fault.load(Ordering::SeqCst);
            if mode == 1 {
                return Err(Error::Storage("temporarily unavailable".into()));
            }
            self.terminals.fetch_add(1, Ordering::SeqCst);
            self.history.append(id, events).await?;
            if mode == 2 {
                return Err(Error::Storage("acknowledgment lost".into()));
            }
            return Ok(());
        }
        self.history.append(id, events).await
    }
}

#[tokio::test]
async fn terminal_append_can_retry_before_or_after_commit_without_restarting_work() {
    for mode in [1, 2] {
        let history = Arc::new(FaultyJournal::default());
        let (agent, gate, child) = gated(vec![submit(), "ok".into(), "more".into(), "last".into()]);
        let chat = agent
            .history(history.clone())
            .conversation_with_id("durable")
            .unwrap();
        chat.ask("go").await.unwrap();
        let task = wait_ready(&chat).await;
        history.fault.store(mode, Ordering::SeqCst);
        gate.notify_one();
        let waited = chat.wait_background(&task.task_id).await;
        if mode == 1 {
            assert!(matches!(waited, Err(Error::Storage(_))), "{waited:?}");
        } else {
            assert_eq!(waited.unwrap().state, TaskState::Completed);
        }
        history.fault.store(0, Ordering::SeqCst);
        let (one, two) = tokio::join!(
            chat.wait_background(&task.task_id),
            chat.wait_background(&task.task_id)
        );
        let end = one.unwrap();
        assert_eq!(end, two.unwrap());
        assert_eq!(end.result.as_deref(), Some("answer"));
        assert!(!end.live);
        chat.ask("follow up").await.unwrap();
        chat.ask("again").await.unwrap();
        assert_eq!(chat.history().await.unwrap().iter().filter(|e|matches!(e,Event::ModelRequest(v) if v["ag2_rs_background"]==json!([task.task_id]))).count(),1);
        assert_eq!(child.requests().len(), 2);
        assert_eq!(history.terminals.load(Ordering::SeqCst), 1);
        let reopened = Agent::new("desk", TestConfig::default())
            .history(history)
            .conversation_with_id("durable")
            .unwrap();
        assert_eq!(reopened.wait_background(&task.task_id).await.unwrap(), end);
    }
}

#[tokio::test]
async fn same_conversation_id_on_a_different_history_cannot_cancel_a_worker() {
    let (parent, gate, _) = gated(vec![submit(), "ok".into()]);
    let chat = parent.conversation_with_id("same").unwrap();
    let isolated = parent
        .clone()
        .history(Arc::new(MemoryHistory::default()))
        .conversation_with_id("same")
        .unwrap();
    let mut observer = isolated
        .subscribe(64, OverflowPolicy::DropNewest)
        .await
        .unwrap();
    chat.ask("go").await.unwrap();
    let worker = wait_ready(&chat).await;
    assert!(
        timeout(Duration::ZERO, observer.recv()).await.is_err(),
        "isolated bus leaked another history"
    );
    assert!(isolated.cancel_background(&worker.task_id).await.is_err());
    isolated.close().await;
    gate.notify_one();
    assert_eq!(
        chat.wait_background(&worker.task_id).await.unwrap().state,
        TaskState::Completed
    );
}

#[tokio::test]
async fn an_explicit_bus_stays_connected_when_installing_a_history() -> Result<(), Error> {
    let bus = Arc::new(MemoryEventBus::default());
    let mut observer = bus
        .subscribe("external", 8, OverflowPolicy::DropNewest)
        .await?;
    let chat = Agent::new("desk", TestConfig::new(["yes"]))
        .event_bus(bus)
        .history(Arc::new(MemoryHistory::default()))
        .conversation_with_id("external")?;
    chat.ask("go").await?;
    assert!(matches!(
        timeout(Duration::ZERO, observer.recv()).await,
        Ok(Some(Event::ModelRequest(_)))
    ));
    Ok(())
}

#[tool]
async fn await_worker(Inject(ready): Inject<Arc<Notify>>) -> String {
    ready.notified().await;
    "received".into()
}

#[tokio::test]
async fn detached_grandchild_spend_survives_reopen_without_leaking_its_transcript()
-> Result<(), Error> {
    for detached_parent in [false, true] {
        check_nested_spend(detached_parent).await?;
    }
    Ok(())
}

async fn check_nested_spend(detached_parent: bool) -> Result<(), Error> {
    let ready = Arc::new(Notify::new());
    let signal = ready.clone();
    let worker = Agent::new(
        "worker",
        TestConfig::new([ModelResponse::text("private note").with_usage(
            Usage {
                input_tokens: 5,
                output_tokens: 2,
            }
            .into(),
        )]),
    )
    .plugin(Plugin::new("signal", move |_| {
        let signal = signal.clone();
        async move {
            Ok(Some(
                PluginSession::new().on_close(move |_| async move { signal.notify_one() }),
            ))
        }
    }));
    let child = Agent::new(
        "child",
        TestConfig::new([
            ModelResponse::calls(vec![
                ToolCall::new("background_task_worker", json!({"objective":"collect"})),
                ToolCall::new("await_worker", json!({})),
            ]),
            ModelResponse::text("done"),
        ]),
    )
    .concurrency(Concurrency::Sequential)
    .tool(worker.as_background_tool("collect"))
    .tool(await_worker);
    let history = Arc::new(MemoryHistory::default());
    let delegate = if detached_parent {
        child.as_background_tool("read")
    } else {
        child.as_tool("read")
    };
    let outer = ToolCall::new(&delegate.schema.name, json!({"objective":"read"}));
    let chat = Agent::new(
        "root",
        TestConfig::new([Step::from(outer.clone()), Step::from("ok")]),
    )
    .container(Container::new(registry! {provide(App,instance(ready))}))
    .history(history.clone())
    .tool(delegate)
    .conversation_with_id("root")?;
    let reply = timeout(Duration::from_secs(3), chat.ask("go"))
        .await
        .unwrap()?;
    let parent_id = if detached_parent {
        let task = chat.background_tasks().await?.pop().unwrap();
        assert_eq!(
            chat.wait_background(&task.task_id).await?.state,
            TaskState::Completed
        );
        task.task_id
    } else {
        assert_eq!(reply.usage_report.total.total_tokens, Some(7));
        outer.id
    };
    assert!(!serde_json::to_string(&chat.history().await?)?.contains("private note"));
    let reopened = Agent::new("root", TestConfig::default())
        .history(history)
        .conversation_with_id("root")?;
    let report = reopened.usage_report().await?;
    assert_eq!(report.total.total_tokens, Some(7));
    assert_eq!(report.records.len(), 1);
    let source = &report.records[0];
    assert_eq!(source.path, [parent_id, source.task_id.clone().unwrap()]);
    if !detached_parent {
        assert_eq!(report, reply.usage_report);
        assert!(reopened.background_tasks().await?.is_empty());
    }
    Ok(())
}
