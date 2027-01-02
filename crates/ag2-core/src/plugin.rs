//! Run-scoped plugins. Discovery and dispatch use the same per-call snapshot.
use crate::{
    Error, Event, RegisteredTool, RunContext, Scope, ToolCall, ToolSchema, Variables,
    agent::{Config, Start},
};
use froodi::async_impl::Container;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

/// Trusted extension code has access to the run's bindings and Froodi Request.
#[derive(Clone)]
pub struct PluginContext {
    pub human: crate::HumanInput,
    pub agent: Arc<str>,
    pub conversation_id: Arc<str>,
    pub variables: Variables,
    /// Initial input at activation, latest event at each tool refresh.
    pub event: Option<Arc<Event>>,
    container: Container,
}
impl PluginContext {
    pub async fn get<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        self.container
            .get::<T>()
            .await
            .map_err(|e| Error::Dependency(e.to_string()))
    }
}

/// Borrowed view available only after a validated result, before compaction
/// and request teardown. Auxiliary calls use the enclosing run's budget.
pub struct CompletedTurn<'a> {
    pub agent: &'a str,
    pub conversation_id: &'a str,
    pub events: &'a [Event],
    pub(crate) history: &'a dyn crate::History,
    pub(crate) budget: &'a crate::Budget,
    pub(crate) bus: &'a dyn crate::EventBus,
}
impl CompletedTurn<'_> {
    /// Messages without duplicate tool notifications or embedded media bytes.
    pub fn transcript(&self) -> Result<String, Error> {
        crate::compact::render_transcript(self.events)
    }

    /// Reload the durable journal, including charge events recorded by hooks.
    pub async fn archive(&self) -> Result<Vec<Event>, Error> {
        self.history.load(self.conversation_id).await
    }

    pub async fn auxiliary_model(
        &self,
        provider: &crate::DynProvider,
        prompt: String,
        kind: &str,
    ) -> Result<(String, Option<crate::UsageRecord>), Error> {
        crate::compact::auxiliary_model(provider, prompt, kind, Some(self.budget)).await
    }

    pub async fn observe(&self, observation: crate::Observation) -> Result<(), Error> {
        self.bus
            .publish(self.conversation_id, observation.into())
            .await
    }

    pub fn maintenance_info(&self, fields: Value) -> crate::MaintenanceInfo {
        let mut fields = fields.as_object().cloned().unwrap_or_default();
        fields.insert("created_at".into(), json!(crate::event::now()));
        crate::MaintenanceInfo {
            agent: self.agent.to_owned(),
            fields,
        }
    }
}

/// Post-turn side effects must report their own failures. The model's reply
/// has already been accepted and journalled.
#[async_trait::async_trait]
pub trait AfterTurn: Send + Sync + 'static {
    async fn after_turn(&self, turn: &CompletedTurn<'_>);
}

type Open = Arc<
    dyn Fn(PluginContext) -> BoxFuture<'static, Result<Option<PluginSession>, Error>> + Send + Sync,
>;
type Discover = Arc<
    dyn Fn(PluginContext) -> BoxFuture<'static, Result<Vec<RegisteredTool>, Error>> + Send + Sync,
>;
type Close = Box<dyn FnOnce(PluginExit) -> BoxFuture<'static, ()> + Send>;

/// A reusable recipe. Give each plugin a stable, public name for approval and recovery.
/// Return `Ok(None)` from the initializer to skip this run.
#[derive(Clone)]
pub struct Plugin {
    name: Arc<str>,
    open: Open,
}
impl Plugin {
    pub fn new<F, Fut>(name: impl Into<Arc<str>>, open: F) -> Self
    where
        F: Fn(PluginContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<PluginSession>, Error>> + Send + 'static,
    {
        Self {
            name: name.into(),
            open: Arc::new(move |ctx| Box::pin(open(ctx))),
        }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum PluginExit {
    Completed,
    Interrupted,
    Failed,
    #[default]
    Cancelled,
}

#[derive(Default)]
struct Contributions {
    assembler: crate::Assembler,
    prompt: Vec<String>,
    tools: Vec<RegisteredTool>,
    dynamic: Vec<Discover>,
    after: Vec<Box<dyn AfterTurn>>,
}

/// Contributions for one active run. Tools and closures never mutate the agent.
#[derive(Default)]
pub struct PluginSession {
    contributions: Contributions,
    cleanup: Vec<Close>,
}
impl PluginSession {
    pub fn new() -> Self {
        Self::default()
    }
    /// Add a policy to this invocation only, after the agent's policies.
    pub fn policy(mut self, policy: impl crate::AssemblyPolicy) -> Self {
        self.contributions.assembler.push(policy);
        self
    }
    pub fn prompt(mut self, text: impl Into<String>) -> Self {
        self.contributions.prompt.push(text.into());
        self
    }
    pub fn tool(mut self, tool: impl Into<RegisteredTool>) -> Self {
        self.contributions.tools.push(tool.into());
        self
    }
    pub fn tools(mut self, tools: impl IntoIterator<Item = RegisteredTool>) -> Self {
        self.contributions.tools.extend(tools);
        self
    }
    /// Rebuild this part of the catalog before each model request, including
    /// after a tool changes a variable. An empty list withdraws all its tools.
    pub fn dynamic_tools<F, Fut>(mut self, discover: F) -> Self
    where
        F: Fn(PluginContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<RegisteredTool>, Error>> + Send + 'static,
    {
        self.contributions
            .dynamic
            .push(Arc::new(move |ctx| Box::pin(discover(ctx))));
        self
    }
    /// Called once on success, including after a resumed tool handoff.
    pub fn after_turn(mut self, hook: impl AfterTurn) -> Self {
        self.contributions.after.push(Box::new(hook));
        self
    }
    /// Called once in reverse registration order before closing Froodi Request.
    pub fn on_close<F, Fut>(mut self, close: F) -> Self
    where
        F: FnOnce(PluginExit) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.cleanup
            .push(Box::new(move |state| Box::pin(close(state))));
        self
    }
}

#[derive(Default)]
pub(crate) struct PluginCleanup {
    pub outcome: PluginExit,
    stack: Vec<Close>,
}
impl PluginCleanup {
    pub async fn close(self) {
        for close in self.stack.into_iter().rev() {
            close(self.outcome).await;
        }
    }
}

#[derive(Default)]
pub(crate) struct ActivePlugins {
    active: Vec<(Arc<str>, Contributions)>,
    context: Option<PluginContext>,
}
impl ActivePlugins {
    pub async fn open(
        cfg: &Config,
        id: &str,
        scope: &Scope,
        run: &RunContext,
        start: &Start,
        history: &[Event],
    ) -> Result<Self, Error> {
        if run.plugins.is_empty() {
            return Ok(Self::default());
        }
        let mut names = HashSet::new();
        for plugin in &run.plugins {
            if plugin.name().trim().is_empty() || !names.insert(plugin.name()) {
                return Err(Error::Config("empty or duplicate plugin name".into()));
            }
        }
        let event = match start {
            Start::Ask(input) => Some(Event::request(input.clone())),
            Start::Resume(events) => crate::replay::trigger(events).cloned(),
            _ => crate::replay::trigger(history).cloned(),
        };
        let mut ctx = PluginContext {
            human: crate::HumanInput::bind(run.human.as_ref(), id, None, scope),
            agent: cfg.name.as_str().into(),
            conversation_id: id.into(),
            variables: run.variables.clone(),
            event: event.map(Arc::new),
            container: scope.container.clone(),
        };
        let mut active = Vec::new();
        for plugin in &run.plugins {
            if let Some(session) = (plugin.open)(ctx.clone()).await? {
                scope.plugins.lock().unwrap().stack.extend(session.cleanup);
                active.push((plugin.name.clone(), session.contributions));
            }
        }
        if !matches!(start, Start::Ask(_)) {
            ctx.event = None;
        }
        Ok(Self {
            active,
            context: Some(ctx),
        })
    }
    /// Persist the exact trigger (including its timestamp) seen by initializers.
    pub fn input(&mut self, input: crate::Prompt) -> Event {
        self.context
            .as_mut()
            .and_then(|ctx| ctx.event.take())
            .map(Arc::unwrap_or_clone)
            .unwrap_or_else(|| Event::request(input))
    }
    pub fn assembler(&self, base: &crate::Assembler) -> crate::Assembler {
        let mut pipeline = base.clone();
        for (_, contributions) in &self.active {
            pipeline.extend(&contributions.assembler);
        }
        pipeline
    }
    pub async fn complete(&self, turn: &CompletedTurn<'_>) {
        for (_, contributions) in &self.active {
            for hook in &contributions.after {
                hook.after_turn(turn).await;
            }
        }
    }

    pub fn prompts(&self) -> impl Iterator<Item = String> + '_ {
        self.active
            .iter()
            .flat_map(|(_, p)| p.prompt.iter().cloned())
    }
    pub async fn round<'a>(
        &self,
        cfg: &'a Config,
        scope: &'a Scope,
        events: &[Event],
    ) -> Result<ToolRound<'a>, Error> {
        let mut round = ToolRound {
            cfg,
            scope,
            tools: Cow::Borrowed(&cfg.tools),
            sources: BTreeMap::new(),
        };
        let Some(ctx) = &self.context else {
            return Ok(round);
        };
        let mut trigger = None;
        for (name, session) in &self.active {
            for tool in &session.tools {
                round.add(name, tool.clone())?;
            }
            for discover in &session.dynamic {
                let event = trigger
                    .get_or_insert_with(|| crate::replay::trigger(events).cloned().map(Arc::new));
                for tool in discover(PluginContext {
                    event: event.clone(),
                    ..ctx.clone()
                })
                .await?
                {
                    round.add(name, tool)?;
                }
            }
        }
        Ok(round)
    }
}

/// A tool advertised for a given model call remains bound until its batch completes.
pub(crate) struct ToolRound<'a> {
    cfg: &'a Config,
    pub scope: &'a Scope,
    pub tools: Cow<'a, BTreeMap<String, RegisteredTool>>,
    sources: BTreeMap<String, Arc<str>>,
}
impl ToolRound<'_> {
    fn add(&mut self, plugin: &Arc<str>, tool: RegisteredTool) -> Result<(), Error> {
        let name = tool.schema.name.clone();
        if name.trim().is_empty() || !tool.schema.parameters.is_object() {
            return Err(Error::Config("invalid plugin tool".into()));
        }
        // Explicit local and client tools win. Then the first plugin, then
        // the first discovered catalog (including static MCP registrations).
        if self.cfg.is_client_tool(&name)
            || self
                .tools
                .get(&name)
                .is_some_and(|existing| !existing.discovered || tool.discovered)
        {
            return Ok(());
        }
        self.sources.insert(name.clone(), plugin.clone());
        self.tools.to_mut().insert(name, tool);
        Ok(())
    }
    pub fn schemas(&self) -> Vec<ToolSchema> {
        self.cfg.schemas_from(&self.tools)
    }
    fn source(&self, name: &str) -> Option<Value> {
        let plugin = self.sources.get(name)?;
        let tool = self.tools.get(name)?;
        Some(
            json!({"plugin":plugin.as_ref(),"discovered":tool.discovered,"approval":tool.approval,"schema":tool.schema}),
        )
    }
    pub fn bind(&self, event: &mut Event, calls: &[ToolCall]) {
        if let Event::ModelResponse(data) = event {
            for call in calls {
                if let Some(source) = self.source(&call.name) {
                    data["ag2_rs_plugins"][&call.name] = source;
                }
            }
        }
    }
    /// Refuse to hand an interrupted call to another plugin or a fallback
    /// remote tool. Verify before consuming the single-use approval.
    pub fn verify<'a>(
        &self,
        events: &[Event],
        pending: impl IntoIterator<Item = &'a ToolCall>,
    ) -> Result<(), Error> {
        let response = events.iter().rev().find_map(|e| {
            if let Event::ModelResponse(data) = e {
                Some(data)
            } else {
                None
            }
        });
        for call in pending {
            let expected = response
                .and_then(|data| data.get("ag2_rs_plugins"))
                .and_then(|sources| sources.get(&call.name));
            if self.source(&call.name).as_ref() != expected {
                return Err(Error::Config(
                    "plugin tool changed during interruption".into(),
                ));
            }
        }
        Ok(())
    }
}
