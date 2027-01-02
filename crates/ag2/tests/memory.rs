#![cfg(feature = "knowledge")]
use ag2::{knowledge::*, *};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::{sync::Arc, time::Duration};

fn charged(text: &str, cost: u64) -> ModelResponse {
    ModelResponse::text(text).with_usage(
        Usage {
            input_tokens: cost,
            output_tokens: 0,
        }
        .into(),
    )
}

#[tokio::test]
async fn separate_conversations_share_summaries_only_with_their_owner() -> Result<(), Error> {
    let store = Arc::new(MemoryKnowledgeStore::default());
    let work = TestConfig::new([charged("Ada likes tea", 3)]);
    let episodes = TestConfig::new([charged("Tea ordered", 5)]);
    let config = KnowledgeConfig::new(store.clone(), "ada")?
        .seed(WORKING_MEMORY_PATH, "seed {events}")?
        .write_event_log(true)
        .aggregate(
            AggregateTrigger::on_end(),
            AggregateStrategy::working_memory(work.clone()).prompt("{existing} + {events}"),
        )
        .aggregate(
            AggregateTrigger::on_end(),
            AggregateStrategy::conversation_summary(episodes.clone()),
        );
    let plugin = config.plugin();
    assert!(store.list("/").await?.is_empty());
    let chat = Agent::new("desk", TestConfig::new([charged("ordered", 1)]))
        .prompt("private instruction")
        .plugin(plugin)
        .conversation_with_id("first")?;
    let reply = chat
        .ask([
            Input::text("tea please"),
            Input::url(BinaryType::Image, "https://example.test/secret"),
        ])
        .await?;
    assert_eq!(reply.usage.total(), 9);
    assert_eq!(reply.usage_report.by_kind["aggregation"].basic().total(), 8);
    assert_eq!(
        EventLogWriter::new(config.store())
            .load_checked("first")
            .await?,
        chat.history().await?
    );
    let request = &work.requests()[0];
    assert!(request.tools.is_empty() && request.response_schema.is_none());
    let prompt = &request.messages[0].content;
    assert!(prompt.starts_with("seed {events} + User: tea please"));
    assert!(prompt.contains("Assistant: ordered"));
    assert!(!prompt.contains("secret") && !prompt.contains("private instruction"));
    assert_eq!(episodes.requests().len(), 1);
    chat.close().await;

    let model = TestConfig::new(["welcome back"]);
    // Reconstruct from the backing store. Neither seed nor previous history
    // should replace or leak into this new conversation.
    let reopened =
        KnowledgeConfig::new(store.clone(), "ada")?.seed(WORKING_MEMORY_PATH, "other seed")?;
    Agent::new("desk", model.clone())
        .plugin(reopened.plugin())
        .ask("hello")
        .await?;
    let calls = model.requests();
    assert_eq!(calls[0].messages.len(), 2);
    assert_eq!(
        calls[0].messages[0],
        Message::new(
            Role::System,
            "## Working Memory\n\nAda likes tea\n## Past Conversations\n\nTea ordered\n[episodic_memory] Injected 1 past conversation summaries."
        )
    );
    assert!(calls[0].tools.is_empty());
    let other = KnowledgeConfig::new(store, "ada2")?;
    Agent::new("desk", model.clone())
        .plugin(other.plugin())
        .ask("hello")
        .await?;
    assert_eq!(
        model.requests()[1].messages,
        [Message::new(Role::User, "hello")]
    );
    assert!(other.store().get(WORKING_MEMORY_PATH).await?.is_none());
    assert!(!other.store().exists("/log/first.jsonl").await?);
    Ok(())
}

#[tokio::test]
async fn failed_empty_or_tool_producing_updates_leave_the_last_good_value() -> Result<(), Error> {
    let work = TestConfig::new([
        Step::Fail("private diagnostic".into()),
        Step::from("  "),
        Step::from(ToolCall::new("unexpected", json!({}))),
        Step::from("recovered"),
    ]);
    let config = KnowledgeConfig::new(Arc::new(MemoryKnowledgeStore::default()), "a")?
        .seed(WORKING_MEMORY_PATH, "known")?
        .aggregate(
            AggregateTrigger::on_end(),
            AggregateStrategy::working_memory(work),
        );
    let chat = Agent::new("desk", TestConfig::new(["ok"; 4]))
        .plugin(config.plugin())
        .conversation()?;
    let mut lifecycle = chat.subscribe(64, OverflowPolicy::Wait).await?;
    for _ in 0..3 {
        assert_eq!(chat.ask("add").await?.body, "ok");
        assert_eq!(
            config.store().get(WORKING_MEMORY_PATH).await?.unwrap(),
            b"known"
        );
    }
    chat.ask("retry").await?;
    assert_eq!(
        config.store().get(WORKING_MEMORY_PATH).await?.unwrap(),
        b"recovered"
    );
    let mut states = vec![];
    while states.len() < 8 {
        let event = tokio::time::timeout(Duration::from_secs(2), lifecycle.recv())
            .await
            .unwrap()
            .unwrap();
        if let Event::Observation(o) = event {
            assert!(!serde_json::to_string(&o)?.contains("private diagnostic"));
            match *o {
                Observation::AggregationStarted(_) => states.push("start"),
                Observation::AggregationFailed(_) => states.push("fail"),
                Observation::AggregationCompleted(_) => states.push("done"),
                _ => {}
            }
        }
    }
    assert_eq!(
        states,
        [
            "start", "fail", "start", "fail", "start", "fail", "start", "done"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn owner_ids_and_model_mutations_are_scoped_before_dispatch() -> Result<(), Error> {
    let store = Arc::new(MemoryKnowledgeStore::default());
    for name in ["", " ", ".", "..", "a/b", "b\\c", "a\0"] {
        assert!(KnowledgeConfig::new(store.clone(), name).is_err());
    }
    let base = KnowledgeConfig::new(store.clone(), "a")?
        .bootstrap(false)
        .write_event_log(true);
    for dir in ["/", "/log", "//./log/foo", "/memory", "/artifacts/../log"] {
        assert!(base.clone().writable_under(dir).is_err());
    }
    let config = base.writable_under("/artifacts")?;
    let writer = |path: &str| {
        ToolCall::new(
            "knowledge",
            json!({"operation":"write","path":path,"text":"yes"}),
        )
    };
    let mut calls = vec![writer("artifacts/ok")];
    for key in [
        "artifacts2/file",
        "/artifacts",
        "/log/first.jsonl",
        "/memory/working.md",
        "/artifacts/../../b/ok",
    ] {
        calls.push(writer(key));
    }
    calls.push(ToolCall::new(
        "knowledge",
        json!({"operation":"delete","path":"/"}),
    ));
    calls.push(ToolCall::new(
        "knowledge",
        json!({"operation":"read","path":"../b/private"}),
    ));
    store.put("/users/b/private", b"never display").await?;
    let model = TestConfig::new([ModelResponse::calls(calls), ModelResponse::text("ok")]);
    let chat = Agent::new("desk", model.clone())
        .plugin(config.plugin())
        .conversation_with_id("first")?;
    let reply = chat.ask("save").await?;
    assert_eq!(reply.tool_errors.len(), 7);
    assert_eq!(store.get("/users/a/artifacts/ok").await?.unwrap(), b"yes");
    assert_eq!(config.store().list("/").await?, ["artifacts/", "log/"]);
    assert_eq!(
        store.get("/users/b/private").await?.unwrap(),
        b"never display"
    );
    assert!(!serde_json::to_string(&model.requests())?.contains("never display"));
    assert_eq!(
        EventLogWriter::new(config.store())
            .load_checked("first")
            .await?,
        chat.history().await?
    );
    Ok(())
}

#[tokio::test]
async fn watching_a_subtree_or_file_is_scoped_coalesced_and_cancellable() -> Result<(), Error> {
    let store = Arc::new(MemoryKnowledgeStore::default());
    let config = KnowledgeConfig::new(store.clone(), "a")?.poll_interval(Duration::from_millis(5));
    let mut watch = config.subscribe("/memory").await?;
    let mut file = config.subscribe(WORKING_MEMORY_PATH).await?;
    store.put("/users/b/memory/working.md", b"private").await?;
    config.store().put("memory2/file", b"skip").await?;
    assert!(watch.poll().await?.is_empty());
    config.store().put(WORKING_MEMORY_PATH, b"first").await?;
    config.store().put("/memory/nested/one", b"second").await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), watch.changed())
            .await
            .unwrap()?
            .unwrap(),
        ["/memory/nested/one", WORKING_MEMORY_PATH]
    );
    assert_eq!(file.poll().await?, [WORKING_MEMORY_PATH]);
    assert!(file.poll().await?.is_empty());
    config.store().append(WORKING_MEMORY_PATH, b"!").await?;
    assert_eq!(watch.poll().await?, [WORKING_MEMORY_PATH]);
    config.store().delete("/memory").await?;
    assert_eq!(
        watch.poll().await?,
        ["/memory/nested/one", WORKING_MEMORY_PATH]
    );
    assert_eq!(file.poll().await?, [WORKING_MEMORY_PATH]);
    watch.close();
    assert_eq!(watch.changed().await?, None);
    assert!(config.subscribe("../b").await.is_err());
    Ok(())
}
#[tokio::test]
async fn handoff_defers_a_crossed_threshold_and_aggregation_obeys_call_limits() -> Result<(), Error>
{
    let remote = ToolCall::new("weather", json!({}));
    let name = remote.name.clone();
    let model = TestConfig::new([
        ModelResponse::calls(vec![remote.clone()]),
        ModelResponse::text("done"),
    ]);
    let work = TestConfig::new(["rain"]);
    let config = KnowledgeConfig::new(Arc::new(MemoryKnowledgeStore::default()), "a")?.aggregate(
        AggregateTrigger {
            every_n_events: 3,
            ..Default::default()
        },
        AggregateStrategy::working_memory(work.clone()),
    );
    let chat = Agent::new("desk", model)
        .plugin(config.plugin())
        .client_tools([ToolSchema {
            name,
            parameters: json!({"type":"object"}),
            ..Default::default()
        }])?
        .conversation()?;
    assert!(matches!(
        chat.ask("forecast").await,
        Err(Error::ClientToolsRequired(_))
    ));
    assert!(work.requests().is_empty());
    chat.client_results(vec![(remote.id, ToolResult::new("wet"))])
        .await?;
    assert_eq!(work.requests().len(), 1);
    assert!(work.requests()[0].messages[0].content.contains("wet"));

    let refused = TestConfig::new(["exceeds budget"]);
    let config = config.aggregate(
        AggregateTrigger::on_end(),
        AggregateStrategy::working_memory(refused.clone()),
    );
    Agent::new("desk", TestConfig::new(["ok"]))
        .plugin(config.plugin())
        .limits(Limits {
            model_calls: Some(1),
            ..Default::default()
        })
        .ask("again")
        .await?;
    assert!(refused.requests().is_empty());
    assert_eq!(
        config.store().get(WORKING_MEMORY_PATH).await?.unwrap(),
        b"rain"
    );
    Ok(())
}

struct PausedMerge {
    model: TestConfig,
    started: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Provider for PausedMerge {
    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let response = self.model.complete(request, sink).await?;
        if self.model.requests().len() == 1 {
            self.started.notify_one();
            self.resume.notified().await;
        }
        Ok(response)
    }
}

struct BeforeMerge(Arc<tokio::sync::Notify>);
#[async_trait::async_trait]
impl AfterTurn for BeforeMerge {
    async fn after_turn(&self, turn: &CompletedTurn<'_>) {
        if turn.conversation_id == "second" {
            self.0.notify_one();
        }
    }
}

#[tokio::test]
async fn concurrent_conversations_merge_serially_and_each_new_call_reloads_memory()
-> Result<(), Error> {
    let merges = TestConfig::new(["first", "second"]);
    let started = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    let model = PausedMerge {
        model: merges.clone(),
        started: started.clone(),
        resume: resume.clone(),
    };
    let config = KnowledgeConfig::new(Arc::new(MemoryKnowledgeStore::default()), "a")?
        .bootstrap(false)
        .aggregate(
            AggregateTrigger::on_end(),
            AggregateStrategy::working_memory(model).prompt("{existing}"),
        );
    let agent = Agent::new("desk", TestConfig::new(["done"]))
        .plugin(Plugin::new("before_merge", move |_| {
            let hook = BeforeMerge(resume.clone());
            async move { Ok(Some(PluginSession::new().after_turn(hook))) }
        }))
        .plugin(config.plugin());
    let first = agent.conversation_with_id("first")?;
    let second = agent.conversation_with_id("second")?;
    // The first has read the old memory. The second reaches its merge before
    // the first can write. Without a shared lock both prompts see "(empty)".
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::try_join!(first.ask("one"), async {
            started.notified().await;
            second.ask("two").await
        })
    })
    .await
    .expect("overlapping merges must finish")?;
    assert_eq!(merges.requests()[0].messages[0].content, "(empty)");
    assert_eq!(merges.requests()[1].messages[0].content, "first");
    assert_eq!(
        config.store().get(WORKING_MEMORY_PATH).await?.unwrap(),
        b"second"
    );
    assert!(!config.store().exists("SKILL.md").await?);
    Ok(())
}

#[tokio::test]
async fn sorted_episodes_respect_window_opt_out_and_new_writes() -> Result<(), Error> {
    let config = KnowledgeConfig::new(Arc::new(MemoryKnowledgeStore::default()), "a")?
        .working_memory(false)
        .episodes(2, false)
        .seed(WORKING_MEMORY_PATH, "skip")?
        .seed("/memory/conversations/1.md", "old")?
        .seed("/memory/conversations/3.md", "three")?
        .seed("/memory/conversations/2.md", "two")?;
    let model = TestConfig::new(["done"; 2]);
    let chat = Agent::new("desk", model.clone())
        .plugin(config.plugin())
        .conversation()?;
    chat.ask("hello").await?;
    config
        .store()
        .put("/memory/conversations/4.md", b"four")
        .await?;
    chat.ask("hello again").await?;
    let calls = model.requests();
    assert_eq!(
        calls[0].messages[0].content,
        "## Past Conversations\n\ntwo\n\n---\n\nthree"
    );
    assert_eq!(
        calls[1].messages[0].content,
        "## Past Conversations\n\nthree\n\n---\n\nfour"
    );
    Ok(())
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn independent_connection_observes_external_updates_in_sqlite() -> Result<(), Error> {
    use ag2::storage::SqliteKnowledgeStore;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("knowledge.db");
    let listener = KnowledgeConfig::new(Arc::new(SqliteKnowledgeStore::open(&path).await?), "a")?;
    let mut watch = listener.subscribe(WORKING_MEMORY_PATH).await?;
    {
        let config = KnowledgeConfig::new(Arc::new(SqliteKnowledgeStore::open(&path).await?), "a")?
            .aggregate(
                AggregateTrigger::on_end(),
                AggregateStrategy::working_memory(TestConfig::new(["saved"])),
            );
        Agent::new("desk", TestConfig::new(["done"]))
            .plugin(config.plugin())
            .ask("hello")
            .await?;
    }
    assert_eq!(watch.poll().await?, [WORKING_MEMORY_PATH]);
    let llm = TestConfig::new(["seen"]);
    Agent::new("desk", llm.clone())
        .plugin(listener.plugin())
        .ask("what?")
        .await?;
    assert_eq!(
        llm.requests()[0].messages[0].content,
        "## Working Memory\n\nsaved"
    );
    Ok(())
}

#[derive(Default)]
struct FallibleStore {
    memory: MemoryKnowledgeStore,
    fail: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl KnowledgeStore for FallibleStore {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.memory.get(key).await
    }
    async fn put(&self, key: &str, bytes: &[u8]) -> Result<(), Error> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::Storage("refused".into()));
        }
        self.memory.put(key, bytes).await
    }
    async fn delete(&self, key: &str) -> Result<(), Error> {
        self.memory.delete(key).await
    }
    async fn append(&self, key: &str, bytes: &[u8]) -> Result<u64, Error> {
        self.memory.append(key, bytes).await
    }
    async fn list(&self, key: &str) -> Result<Vec<String>, Error> {
        self.memory.list(key).await
    }
    async fn read_range(&self, key: &str, start: u64, end: Option<u64>) -> Result<Vec<u8>, Error> {
        self.memory.read_range(key, start, end).await
    }
    async fn exists(&self, key: &str) -> Result<bool, Error> {
        self.memory.exists(key).await
    }
}

#[tokio::test]
async fn bootstrap_can_retry_and_failed_storage_write_preserves_old_memory() -> Result<(), Error> {
    use std::sync::atomic::Ordering::SeqCst;
    let store = Arc::new(FallibleStore::default());
    let config = KnowledgeConfig::new(store.clone(), "test")?
        .seed(WORKING_MEMORY_PATH, "seed")?
        .aggregate(
            AggregateTrigger::on_end(),
            AggregateStrategy::working_memory(TestConfig::new(["valid", "refused"])),
        );
    let model = TestConfig::new(["once", "twice"]);
    let chat = Agent::new("desk", model.clone())
        .plugin(config.plugin())
        .conversation()?;
    store.fail.store(true, SeqCst);
    assert!(matches!(chat.ask("first").await, Err(Error::Storage(_))));
    assert!(model.requests().is_empty());
    assert!(chat.history().await?.is_empty());
    store.fail.store(false, SeqCst);
    chat.ask("retry").await?;
    assert_eq!(
        config.store().get(WORKING_MEMORY_PATH).await?.unwrap(),
        b"valid"
    );
    store.fail.store(true, SeqCst);
    assert_eq!(chat.ask("second").await?.body, "twice");
    assert_eq!(
        config.store().get(WORKING_MEMORY_PATH).await?.unwrap(),
        b"valid"
    );
    Ok(())
}
