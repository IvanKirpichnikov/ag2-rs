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
