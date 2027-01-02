use ag2::{
    Agent, Context, Error, Event, KnowledgeCheckpoints, Limit, Limits, MemoryKnowledgeStore,
    Observation, OverflowPolicy, Task, TaskSpec, TaskState, ToolCall, tool,
};
use ag2_testing::{Step, TestConfig};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::{
    sync::broadcast,
    time::{Duration, timeout},
};

fn drain(events: &mut broadcast::Receiver<Observation>) -> Vec<Observation> {
    let mut list = Vec::new();
    loop {
        match events.try_recv() {
            Ok(event) => list.push(event),
            Err(broadcast::error::TryRecvError::Closed) => return list,
            Err(e) => panic!("unexpected task delivery error {e}"),
        }
    }
}

#[tokio::test]
async fn standalone_merges_progress_and_ends_once() {
    let task = Task::new("owner", TaskSpec::new("extract").capability("parse"));
    let mut events = task.subscribe();
    assert_eq!(task.state(), TaskState::Created);
    assert!(task.progress(json!({})).await.is_err());
    let result = task
        .run(|t| async move {
            assert_eq!(t.state(), TaskState::Running);
            t.progress(json!({"files":2,"step":"start"})).await?;
            t.progress(json!({"step":"end"})).await?;
            Ok(json!({"count":2}))
        })
        .await
        .unwrap();
    task.progress(json!({"late":true})).await.unwrap();
    task.expire();
    task.cancel();
    assert!(task.run(|_| async { Ok(0) }).await.is_err());
    let metadata = task.metadata();
    assert_eq!(metadata.state, TaskState::Completed);
    assert_eq!(metadata.result, result);
    assert_eq!(
        metadata.progress,
        json!({"files":2,"step":"end"}).as_object().unwrap().clone()
    );
    assert!(
        metadata.started_at.is_some()
            && metadata.completed_at.is_some()
            && metadata.last_progress_at.is_some()
    );
    let records = drain(&mut events);
    let [
        Observation::TaskStarted(start),
        Observation::TaskProgress(first),
        Observation::TaskProgress(second),
        Observation::TaskCompleted(end),
    ] = records.as_slice()
    else {
        panic!("{records:?}")
    };
    assert_eq!(start.fields["spec"]["data"]["capability"], "parse");
    assert_eq!(start.objective, "extract");
    assert_eq!(first.fields["payload"]["files"], 2);
    assert_eq!(second.fields["payload"], json!({"step":"end"}));
    assert_eq!(end.fields["result"], result);
    assert_eq!(task.terminal().as_ref(), records.last());
    assert_eq!(drain(&mut task.subscribe()), records[3..]);
}

#[tokio::test]
async fn failure_cancellation_and_expiry_each_emit_one_terminal() {
    for mode in [TaskState::Failed, TaskState::Expired, TaskState::Cancelled] {
        let task = Task::builder("owner", "download")
            .ttl(Duration::from_millis(100))
            .build();
        let mut events = task.subscribe();
        let result = task
            .run(|t| async move {
                t.progress(json!({"received":1})).await?;
                match mode {
                    TaskState::Failed => Err(Error::Provider("private".into())),
                    TaskState::Cancelled => {
                        t.cancel();
                        Ok(())
                    }
                    TaskState::Expired => std::future::pending().await,
                    _ => unreachable!(),
                }
            })
            .await;
        assert!(result.is_err());
        assert_eq!(task.state(), mode);
        let audit = drain(&mut events);
        assert!(matches!(
            audit.as_slice(),
            [Observation::TaskStarted(_), Observation::TaskProgress(_), _]
        ));
        assert_eq!(Some(&audit[2]), task.terminal().as_ref());
        assert!(matches!(
            (&audit[2], mode),
            (Observation::TaskFailed(_), TaskState::Failed)
                | (Observation::TaskCancelled(_), TaskState::Cancelled)
                | (Observation::TaskExpired(_), TaskState::Expired)
        ));
        assert!(!serde_json::to_string(&audit).unwrap().contains("private"));
        assert!(!task.metadata().error.contains("private"));
    }
}

#[tokio::test]
async fn dropped_work_cancels_both_nested_leases() {
    let outer = Task::new("owner", "outer");
    let inner = outer.child("inner").build();
    let mut outer_events = outer.subscribe();
    let mut inner_events = inner.subscribe();
    {
        let child = inner.clone();
        let mut run = std::pin::pin!(outer.run(|_| async move {
            child
                .run(|_| std::future::pending::<Result<(), Error>>())
                .await
        }));
        assert!(futures_poll_once(run.as_mut()).await);
    }
    for (task, events) in [(&outer, &mut outer_events), (&inner, &mut inner_events)] {
        assert_eq!(task.state(), TaskState::Cancelled);
        assert!(matches!(
            drain(events).as_slice(),
            [Observation::TaskStarted(_), Observation::TaskCancelled(_)]
        ));
    }
    assert_eq!(inner.metadata().parent_task_id.as_deref(), Some(outer.id()));
}
async fn futures_poll_once<F: Future>(mut future: std::pin::Pin<&mut F>) -> bool {
    std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx).is_pending())).await
}

#[tokio::test]
async fn checkpoint_ids_and_owner_are_checked_before_user_code() {
    let store = Arc::new(KnowledgeCheckpoints(Arc::new(
        MemoryKnowledgeStore::default(),
    )));
    let original = Task::builder("alice", "ingest")
        .checkpoint_store(store.clone())
        .build();
    let mut events = original.subscribe();
    original
        .run(|t| async move {
            t.checkpoint(json!({"offset":2})).await?;
            t.checkpoint(json!({"offset":4,"private":"checkpoint"}))
                .await
        })
        .await
        .unwrap();
    assert!(
        !serde_json::to_string(&drain(&mut events))
            .unwrap()
            .contains("private")
    );
    for (owner, id) in [
        ("bob", original.id()),
        ("alice", "../x"),
        ("alice", "00000000000000000000000000000000"),
    ] {
        let resumed = Task::builder(owner, "resume")
            .checkpoint_store(store.clone())
            .resume_from(id)
            .build();
        assert!(resumed.run(|_| async { Ok(()) }).await.is_err());
        assert_eq!(resumed.state(), TaskState::Failed);
        assert!(resumed.resumed_state().is_none());
    }
    let resumed = Task::builder("alice", "resume")
        .checkpoint_store(store)
        .resume_from(original.id())
        .build();
    assert_ne!(original.id(), resumed.id());
    resumed
        .run(|t| async move {
            assert_eq!(
                t.resumed_state(),
                Some(json!({"offset":4,"private":"checkpoint"}))
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[cfg(all(unix, feature = "fs"))]
#[tokio::test]
async fn filesystem_checkpoint_survives_a_process_restart() {
    use ag2::storage::FsKnowledgeStore;
    if let Some(dir) = std::env::var_os("AG2_RS_TEST_REOPEN_DIR") {
        let store = Arc::new(KnowledgeCheckpoints(Arc::new(FsKnowledgeStore::new(dir))));
        let id = std::env::var("AG2_RS_TEST_REOPEN_TASK").unwrap();
        let resumed = Task::builder("reader", "restore")
            .checkpoint_store(store)
            .resume_from(id)
            .build();
        let offset = resumed
            .run(|t| async move { Ok(t.resumed_state().unwrap()["offset"].clone()) })
            .await
            .unwrap();
        assert_eq!(offset, 17);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let id = {
        let store = Arc::new(KnowledgeCheckpoints(Arc::new(FsKnowledgeStore::new(
            dir.path(),
        ))));
        let original = Task::builder("reader", "save")
            .checkpoint_store(store)
            .build();
        original
            .run(|t| async move { t.checkpoint(json!({"offset":17})).await })
            .await
            .unwrap();
        original.id().to_owned()
    };
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "filesystem_checkpoint_survives_a_process_restart",
            "--nocapture",
        ])
        .env("AG2_RS_TEST_REOPEN_DIR", dir.path())
        .env("AG2_RS_TEST_REOPEN_TASK", id)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

#[tool]
async fn report(task: Task, ctx: Context) -> Result<String, Error> {
    assert_eq!(task.id(), ctx.task.as_ref().unwrap().id());
    task.progress(json!({"step":"lookup"})).await?;
    task.checkpoint(json!({"offset":7})).await?;
    Ok(task.id().to_string())
}

#[tokio::test]
async fn attached_task_reaches_typed_tool_and_publishes_to_the_run() {
    let script = TestConfig::new([
        Step::from(ToolCall::new("report", json!({}))),
        Step::from("result"),
    ]);
    let agent = Agent::new("desk", script.clone())
        .capability("default")
        .tool(report);
    let task = Task::builder("account", "read")
        .checkpoint_store(Arc::new(KnowledgeCheckpoints(Arc::new(
            MemoryKnowledgeStore::default(),
        ))))
        .build();
    let run = agent
        .run("private")
        .unwrap()
        .with_task(task.clone())
        .unwrap();
    assert_eq!(run.task().unwrap().id(), task.id());
    let mut stream = run.subscribe(20, OverflowPolicy::Wait).await.unwrap();
    let mut local = task.subscribe();
    run.result().await.unwrap();
    let mut bus = Vec::new();
    while let Some(event) = stream.recv().await {
        if let Event::Observation(o) = event {
            bus.push(*o)
        }
    }
    assert_eq!(drain(&mut local), bus);
    assert!(matches!(
        bus.as_slice(),
        [
            Observation::TaskStarted(_),
            Observation::TaskProgress(_),
            Observation::TaskCompleted(_)
        ]
    ));
    assert_eq!(task.metadata().result, "result");
    let requests = script.requests();
    assert_eq!(requests[1].messages.last().unwrap().content, task.id());
    assert!(!requests[0].tools[0].parameters.to_string().contains("task"));
}

#[tool]
fn inspect(task: Task) -> Value {
    let meta = task.metadata();
    json!({"parent":meta.parent_task_id,"path":meta.path,"call":meta.parent_tool_call_id,"owner":meta.owner_id,"id":meta.task_id})
}
#[tokio::test]
async fn delegated_agent_has_an_independent_task_and_the_parent_call_id() {
    let script = TestConfig::new([
        Step::from(ToolCall::new("inspect", json!({}))),
        Step::from("child"),
    ]);
    let child = Agent::new("worker", script.clone()).tool(inspect);
    let call = ToolCall::new("task_worker", json!({"objective":"lookup"}));
    let parent = Agent::new(
        "desk",
        TestConfig::new([Step::from(call.clone()), Step::from("answer")]),
    )
    .tool(child.as_tool("delegate"));
    let task = Task::new("tenant", "outer");
    parent
        .run("go")
        .unwrap()
        .with_task(task.clone())
        .unwrap()
        .result()
        .await
        .unwrap();
    let info: Value =
        serde_json::from_str(&script.requests()[1].messages.last().unwrap().content).unwrap();
    assert_eq!(info["parent"], task.id());
    assert_eq!(info["path"], json!([task.id()]));
    assert_eq!(info["call"], call.id);
    assert_eq!(info["owner"], "tenant");
    assert_ne!(info["id"], task.id());
}

#[tool]
async fn wait_for_owner(task: Task) -> Result<String, Error> {
    task.progress(json!({"waiting":true})).await?;
    std::future::pending().await
}
#[tokio::test]
async fn timeout_and_owner_cancel_finish_once_even_when_a_bus_reader_lags() {
    for mode in [TaskState::Expired, TaskState::Cancelled] {
        let mut agent = Agent::new(
            "desk",
            TestConfig::new([ToolCall::new("wait_for_owner", json!({}))]),
        )
        .capability("waiting")
        .tool(wait_for_owner);
        if mode == TaskState::Expired {
            agent = agent.limits(Limits {
                timeout: Some(Duration::from_millis(100)),
                ..Limits::default()
            });
        }
        let mut run = agent.run("go").unwrap();
        let task = run.task().unwrap().clone();
        let mut events = task.subscribe();
        let _blocked = run.subscribe(1, OverflowPolicy::Wait).await.unwrap();
        run.start();
        assert!(matches!(
            events.recv().await.unwrap(),
            Observation::TaskStarted(_)
        ));
        if mode == TaskState::Cancelled {
            task.cancel();
        }
        let result = timeout(Duration::from_secs(3), run.result()).await.unwrap();
        assert!(matches!(
            (mode, result),
            (TaskState::Cancelled, Err(Error::Cancelled))
                | (TaskState::Expired, Err(Error::Limit(Limit::Time)))
        ));
        assert_eq!(task.state(), mode);
        assert_eq!(drain(&mut events).len(), 1);
    }
}
#[tokio::test]
async fn simultaneous_drivers_and_a_lagging_reader_share_one_outcome() {
    let task = Task::new("owner", "index");
    let mut slow = task.subscribe();
    let (a, b) = tokio::join!(
        task.run(|t| async move {
            for i in 0..96 {
                t.progress(json!({"offset":i})).await?;
            }
            tokio::task::yield_now().await;
            Ok(96)
        }),
        async {
            while task.state() == TaskState::Created {
                tokio::task::yield_now().await;
            }
            task.run(|_| async { Ok(0) }).await
        }
    );
    assert_eq!(a.unwrap(), 96);
    assert!(matches!(b, Err(Error::Task(_))));
    assert!(matches!(
        slow.try_recv(),
        Err(broadcast::error::TryRecvError::Lagged(_))
    ));
    let history = drain(&mut slow);
    assert_eq!(
        history
            .iter()
            .filter(|e| matches!(e, Observation::TaskCompleted(_)))
            .count(),
        1
    );
    assert_eq!(history.last(), task.terminal().as_ref());
    assert_eq!(task.metadata().progress["offset"], 95);
}
#[tokio::test]
async fn queued_runs_observe_cancellation_and_deadlines_before_the_first_turn_finishes() {
    let config = TestConfig::new([
        Step::Stream(vec!["a".into(), "b".into()]),
        Step::from("next"),
    ]);
    let agent = Agent::new("desk", config.clone());
    let chat = agent.conversation_with_id("busy").unwrap();
    // A one-slot stream blocks on the second chunk while holding the conversation.
    let mut first = chat.run("first");
    let mut blocked = first.subscribe(1, OverflowPolicy::Wait).await.unwrap();
    first.start();
    assert!(matches!(blocked.recv().await, Some(Event::ModelRequest(_))));
    for mode in [
        "task cancel",
        "task expire",
        "task ttl",
        "run cancel",
        "budget timeout",
    ] {
        let task = if mode == "task ttl" {
            Task::builder("owner", mode)
                .ttl(Duration::from_millis(25))
                .build()
        } else {
            Task::new("owner", mode)
        };
        let mut events = task.subscribe();
        let handle = if mode == "budget timeout" {
            agent
                .clone()
                .limits(Limits {
                    timeout: Some(Duration::from_millis(25)),
                    ..Default::default()
                })
                .conversation_with_id("busy")
                .unwrap()
        } else {
            chat.clone()
        };
        let mut queued = handle.run(mode).with_task(task.clone()).unwrap();
        queued.start();
        tokio::task::yield_now().await;
        match mode {
            "task cancel" => task.cancel(),
            "task expire" => task.expire(),
            _ => {}
        }
        let expected = if mode.ends_with("cancel") {
            TaskState::Cancelled
        } else {
            TaskState::Expired
        };
        timeout(Duration::from_secs(2), async {
            if mode == "run cancel" {
                queued.cancel().await.unwrap();
            } else {
                let result = queued.result().await;
                assert!(matches!(
                    (expected, result),
                    (TaskState::Cancelled, Err(Error::Cancelled))
                        | (TaskState::Expired, Err(Error::Limit(Limit::Time)))
                ));
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{mode} had to wait for the active turn"));
        assert_eq!(task.state(), expected);
        let audit = drain(&mut events);
        assert!(matches!(
            audit.as_slice(),
            [
                Observation::TaskStarted(_),
                Observation::TaskCancelled(_) | Observation::TaskExpired(_)
            ]
        ));
        assert_eq!(audit.last(), task.terminal().as_ref());
        assert_eq!(config.requests().len(), 1);
    }
    drop(blocked);
    assert_eq!(first.result().await.unwrap().body, "ab");
    assert_eq!(chat.ask("resume").await.unwrap().body, "next");
}
#[tokio::test]
async fn budget_deadline_also_bounds_terminal_delivery_with_a_full_subscriber() {
    let agent = Agent::new("desk", TestConfig::new(["one", "two"]))
        .capability("answer")
        .limits(Limits {
            timeout: Some(Duration::from_millis(100)),
            ..Default::default()
        });
    let chat = agent.conversation().unwrap();
    let run = chat.run("first");
    let task = run.task().unwrap().clone();
    let blocked = run.subscribe(3, OverflowPolicy::Wait).await.unwrap();
    // Started, request and response fill the channel. The task owns its final
    // observation even if that fourth event cannot reach a subscriber.
    let result = timeout(Duration::from_secs(2), run.result())
        .await
        .expect("terminal delivery exceeded the run deadline");
    assert_eq!(task.state(), TaskState::Completed);
    assert!(matches!(
        task.terminal(),
        Some(Observation::TaskCompleted(_))
    ));
    assert_eq!(result.unwrap().body, "one");
    drop(blocked);
    assert_eq!(chat.ask("second").await.unwrap().body, "two");
}
