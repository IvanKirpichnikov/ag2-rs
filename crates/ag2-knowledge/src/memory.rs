use crate::{
    AggregateStrategy, AggregateTrigger, CONVERSATIONS_PREFIX, ChangeSubscription, EventLogWriter,
    KnowledgeStore, WORKING_MEMORY_PATH, scoped::UserStore,
};
use ag2_core::{
    AfterTurn, Assembly, AssemblyContext, AssemblyPolicy, CompletedTurn, Error, Observation,
    Plugin, PluginSession, normalize_knowledge_path,
};
use ag2_tools::KnowledgeTool;
use async_trait::async_trait;
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::{Mutex, OnceCell};

pub(crate) async fn read_text(store: &dyn KnowledgeStore, path: &str) -> Result<String, Error> {
    String::from_utf8(store.get(path).await?.unwrap_or_default())
        .map_err(|_| Error::Storage("memory entry is not UTF-8".into()))
}

#[derive(Clone)]
pub struct WorkingMemoryPolicy(pub Arc<dyn KnowledgeStore>);
#[async_trait]
impl AssemblyPolicy for WorkingMemoryPolicy {
    fn name(&self) -> &str {
        "working_memory"
    }
    async fn apply(&self, view: &mut Assembly, _: &AssemblyContext<'_>) -> Result<(), Error> {
        let text = read_text(self.0.as_ref(), WORKING_MEMORY_PATH).await?;
        if !text.is_empty() {
            view.prompts.push(format!("## Working Memory\n\n{text}"));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct EpisodicMemoryPolicy {
    pub store: Arc<dyn KnowledgeStore>,
    pub max_episodes: usize,
    pub transparent: bool,
}
#[async_trait]
impl AssemblyPolicy for EpisodicMemoryPolicy {
    fn name(&self) -> &str {
        "episodic_memory"
    }
    async fn apply(&self, view: &mut Assembly, _: &AssemblyContext<'_>) -> Result<(), Error> {
        if self.max_episodes == 0 {
            return Ok(());
        }
        let mut files = self.store.list(CONVERSATIONS_PREFIX).await?;
        files.retain(|file| !file.contains('/'));
        files.sort();
        let mut summaries = vec![];
        for name in &files[files.len().saturating_sub(self.max_episodes)..] {
            let text = read_text(
                self.store.as_ref(),
                &format!("{CONVERSATIONS_PREFIX}{name}"),
            )
            .await?;
            if !text.is_empty() {
                summaries.push(text);
            }
        }
        if !summaries.is_empty() {
            view.prompts.push(format!(
                "## Past Conversations\n\n{}",
                summaries.join("\n\n---\n\n")
            ));
            if self.transparent {
                view.prompts.push(format!(
                    "[episodic_memory] Injected {} past conversation summaries.",
                    summaries.len()
                ));
            }
        }
        Ok(())
    }
}

/// One configuration per authenticated owner. Clone it to share the
/// read/merge/write lock between conversations belonging to that owner.
#[derive(Clone)]
pub struct KnowledgeConfig {
    store: Arc<UserStore>,
    update: Arc<Mutex<()>>,
    bootstrap: bool,
    initial: BTreeMap<String, String>,
    working: bool,
    episodes: usize,
    transparent: bool,
    strategies: Vec<(AggregateTrigger, AggregateStrategy)>,
    tool: bool,
    write_scope: Option<String>,
    log: bool,
    interval: Duration,
}
impl KnowledgeConfig {
    /// The owner is a single virtual path component, provided by the application.
    pub fn new(store: Arc<dyn KnowledgeStore>, owner: &str) -> Result<Self, Error> {
        Ok(Self {
            store: Arc::new(UserStore::new(store, owner)?),
            update: Arc::default(),
            bootstrap: true,
            initial: BTreeMap::new(),
            working: true,
            episodes: 5,
            transparent: true,
            strategies: vec![],
            tool: false,
            write_scope: None,
            log: false,
            interval: Duration::from_millis(500),
        })
    }

    /// Trusted application access within this owner's namespace.
    pub fn store(&self) -> Arc<dyn KnowledgeStore> {
        self.store.clone()
    }
    pub fn bootstrap(mut self, enabled: bool) -> Self {
        self.bootstrap = enabled;
        self
    }
    /// Seed a missing file on first use, even with the default layout disabled.
    pub fn seed(mut self, path: &str, content: impl Into<String>) -> Result<Self, Error> {
        let key = normalize_knowledge_path(path)?;
        if key == "/" || key == "/log" || key.starts_with("/log/") {
            return Err(Error::Config("invalid knowledge seed path".into()));
        }
        self.initial.insert(key, content.into());
        Ok(self)
    }
    pub fn working_memory(mut self, enabled: bool) -> Self {
        self.working = enabled;
        self
    }
    /// Zero disables episodic injection.
    pub fn episodes(mut self, max: usize, transparent: bool) -> Self {
        self.episodes = max;
        self.transparent = transparent;
        self
    }
    pub fn aggregate(mut self, trigger: AggregateTrigger, strategy: AggregateStrategy) -> Self {
        self.strategies.push((trigger, strategy));
        self
    }
    pub fn write_event_log(mut self, enabled: bool) -> Self {
        self.log = enabled;
        self
    }
    /// The tool is disabled by default. When enabled it is initially read-only.
    pub fn expose_tool(mut self, enabled: bool) -> Self {
        self.tool = enabled;
        if !enabled {
            self.write_scope = None;
        }
        self
    }
    /// Expose the tool with mutation rights below this directory only.
    /// The framework manages logs and memory separately.
    pub fn writable_under(mut self, directory: &str) -> Result<Self, Error> {
        let key = normalize_knowledge_path(directory)?;
        if matches!(
            key.split('/').nth(1),
            Some("" | "memory" | "log" | "SKILL.md")
        ) {
            return Err(Error::Config("protected knowledge directory".into()));
        }
        self.tool = true;
        self.write_scope = Some(key);
        Ok(self)
    }

    pub fn poll_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }
    pub async fn subscribe(&self, path: &str) -> Result<ChangeSubscription, Error> {
        ChangeSubscription::new(self.store(), path, self.interval).await
    }

    async fn initialize(&self, agent: &str) -> Result<(), Error> {
        let _guard = self.update.lock().await;
        let mut files = self.initial.clone();
        if self.bootstrap {
            let intro = if self.tool {
                "Use the knowledge tool to access stored data."
            } else {
                "The application manages this store."
            };
            for (path, text) in [
                (
                    "/SKILL.md",
                    format!("# {agent} Knowledge Store\n\n{intro}\n"),
                ),
                ("/log/SKILL.md", "Conversation logs in JSONL format.".into()),
                (
                    "/artifacts/SKILL.md",
                    "Files and reference material.".into(),
                ),
                (
                    "/memory/SKILL.md",
                    "Working memory in working.md and summaries under conversations/.".into(),
                ),
            ] {
                files.entry(path.into()).or_insert(text);
            }
        }
        for (path, text) in files {
            if !self.store.exists(&path).await? {
                self.store.put(&path, text.as_bytes()).await?;
            }
        }
        Ok(())
    }

    /// Creating the plugin performs no I/O. Initialization errors abort before
    /// model dispatch and can be retried on the next invocation.
    pub fn plugin(&self) -> Plugin {
        let initialized = Arc::new(OnceCell::new());
        let config = self.clone();
        Plugin::new("knowledge", move |ctx| {
            let config = config.clone();
            let initialized = initialized.clone();
            async move {
                initialized
                    .get_or_try_init(|| config.initialize(&ctx.agent))
                    .await?;
                let mut session = PluginSession::new();
                if config.working {
                    session = session.policy(WorkingMemoryPolicy(config.store()));
                }
                if config.episodes > 0 {
                    session = session.policy(EpisodicMemoryPolicy {
                        store: config.store(),
                        max_episodes: config.episodes,
                        transparent: config.transparent,
                    });
                }
                if config.tool {
                    let tool = if let Some(prefix) = &config.write_scope {
                        let restricted = Arc::new(config.store.restrict(prefix.clone()));
                        KnowledgeTool::new(restricted, "/")?.writable()
                    } else {
                        KnowledgeTool::new(config.store(), "/")?
                    };
                    session = session.tool(tool);
                }
                Ok(Some(session.after_turn(config)))
            }
        })
    }
}

#[async_trait]
impl AfterTurn for KnowledgeConfig {
    async fn after_turn(&self, turn: &CompletedTurn<'_>) {
        for (trigger, strategy) in &self.strategies {
            if trigger.due(turn.events) {
                let _guard = self.update.lock().await;
                strategy.run(turn, self.store.as_ref()).await;
            }
        }
        if self.log {
            let result = async {
                let events = turn.archive().await?;
                EventLogWriter::new(self.store())
                    .persist(turn.conversation_id, &events)
                    .await
            }
            .await;
            if result.is_err() {
                let failure = turn.maintenance_info(json!({
                    "error_type":"storage", "error":"Event log persistence failed"
                }));
                let _ = turn.observe(Observation::EventLogFailed(failure)).await;
            }
        }
    }
}
