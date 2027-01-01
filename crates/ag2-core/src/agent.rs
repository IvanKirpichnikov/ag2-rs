use crate::execution::Turn;
use crate::*;
use froodi::DefaultScope;
use froodi::async_impl::{Container, TypedContainer};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroUsize,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use tower::{Layer, Service, service_fn, util::BoxCloneSyncService};

pub trait Output: DeserializeOwned + JsonSchema + Send + Sync + 'static {}
impl<T: DeserializeOwned + JsonSchema + Send + Sync + 'static> Output for T {}

#[derive(Default, Clone, Copy)]
pub enum Concurrency {
    #[default]
    Parallel,
    Limited(NonZeroUsize),
    Sequential,
}
#[derive(Default, Clone, Copy)]
pub enum ToolErrors {
    #[default]
    Redact,
    Abort,
    Public(fn(&Error) -> String),
}
#[derive(Default, Clone, Copy)]
pub enum Recovery {
    #[default]
    IdempotentOnly,
    Manual,
    RetryAll,
}
#[derive(Default, Clone, Copy)]
pub enum Inheritance {
    #[default]
    SharedApp,
    SharedSession,
    Independent,
}
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum ChildFailure {
    #[default]
    Isolate,
    Propagate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub conversation_id: String,
    pub id: String,
    pub calls: Vec<ToolCall>,
}
impl PendingApproval {
    pub fn event(&self) -> Event {
        Event::PendingApproval {
            id: self.id.clone(),
            calls: self.calls.clone(),
        }
    }
}
pub type ApprovalService = BoxCloneSyncService<ToolCall, bool, Error>;
#[derive(Clone)]
pub struct ModelCall {
    pub request: ModelRequest,
    pub stream: DeltaSink,
}
pub type ModelService = BoxCloneSyncService<ModelCall, ModelResponse, Error>;
type Bound = Arc<dyn Fn(&ModelRequest) -> Option<u64> + Send + Sync>;
#[derive(Clone)]
pub(crate) struct Config {
    pub name: String,
    pub prompt: Vec<String>,
    pub tool_order: Vec<String>,
    pub capability: Option<String>,
    pub model: ModelService,
    pub bound: Bound,
    pub tools: BTreeMap<String, RegisteredTool>,
    pub client_tools: BTreeMap<String, ToolSchema>,
    pub history: Arc<dyn History>,
    pub bus: Arc<dyn EventBus>,
    pub app: Arc<Scope>,
    pub sessions: Arc<Mutex<HashMap<String, Weak<Session>>>>,
    pub concurrency: Concurrency,
    pub tool_errors: ToolErrors,
    pub limits: Limits,
    pub recovery: Recovery,
    pub approval: Option<ApprovalService>,
    pub inheritance: Inheritance,
    pub child_failure: ChildFailure,
    pub options: RunOptions,
    pub dynamic_prompts: Vec<DynamicPrompt>,
}
impl Config {
    fn task(&self, parent: Option<(&Task, &str)>) -> Option<Task> {
        let mut spec = TaskSpec::new(&self.name);
        spec.capability = self.capability.clone();
        if let Some((parent, call_id)) = parent {
            Some(parent.child(spec).parent_tool_call(call_id).build())
        } else {
            self.capability
                .as_ref()
                .map(|_| Task::new(&self.name, spec))
        }
    }
    pub fn is_client_tool(&self, name: &str) -> bool {
        self.client_tools.contains_key(name) && !self.tools.contains_key(name)
    }
    pub fn schemas_from(&self, tools: &BTreeMap<String, RegisteredTool>) -> Vec<ToolSchema> {
        self.tool_order
            .iter()
            .filter_map(|name| tools.get(name))
            .chain(
                tools
                    .iter()
                    .filter(|(name, _)| !self.tools.contains_key(*name))
                    .map(|(_, t)| t),
            )
            .map(|t| t.schema.clone())
            .chain(
                self.client_tools
                    .values()
                    .filter(|t| self.is_client_tool(&t.name))
                    .cloned(),
            )
            .collect()
    }
}
pub(crate) struct Session {
    pub id: String,
    pub stream_id: uuid::Uuid,
    pub scope: Arc<Scope>,
    pub gate: AsyncMutex<()>,
}
/// Agents are immutable recipes for independently scoped conversations.
pub struct Agent<O = String, P = DynProvider> {
    pub(crate) config: Arc<Config>,
    provider: Arc<P>,
    pub(crate) output: ResponseSchema<O>,
}
impl<O, P> Clone for Agent<O, P> {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            provider: self.provider.clone(),
            output: self.output.clone(),
        }
    }
}

impl<P: Provider> Agent<String, P> {
    pub fn new(name: impl Into<String>, provider: P) -> Self {
        let provider = Arc::new(provider);
        let client = provider.clone();
        let meter = provider.clone();
        let config = Config {
            name: name.into(),
            prompt: Vec::new(),
            tool_order: Vec::new(),
            capability: None,
            model: BoxCloneSyncService::new(service_fn(move |call: ModelCall| {
                let client = client.clone();
                async move { client.complete(call.request, call.stream).await }
            })),
            bound: Arc::new(move |req| meter.token_bound(req)),
            history: Arc::new(MemoryHistory::default()),
            bus: Arc::new(MemoryEventBus::default()),
            app: Scope::root(),
            sessions: Default::default(),
            tools: Default::default(),
            client_tools: Default::default(),
            limits: Default::default(),
            concurrency: Default::default(),
            tool_errors: Default::default(),
            inheritance: Default::default(),
            child_failure: Default::default(),
            recovery: Default::default(),
            options: RunOptions::default(),
            dynamic_prompts: vec![],
            approval: None,
        };
        Self {
            config: Arc::new(config),
            provider,
            output: ResponseSchema::new(),
        }
    }
}
impl<O: Send + 'static, P: Provider> Agent<O, P> {
    fn config_mut(&mut self) -> &mut Config {
        Arc::make_mut(&mut self.config)
    }
    pub fn name(&self) -> &str {
        &self.config.name
    }
    pub fn provider(&self) -> &P {
        &self.provider
    }
    /// Publish task start and terminal observations on the event bus for
    /// driven runs. As in AG2, only the agent name is used as the objective.
    pub fn capability(mut self, capability: impl Into<String>) -> Self {
        self.config_mut().capability = Some(capability.into());
        self
    }
    pub fn prompt(mut self, prompt: impl Into<String>) -> Self {
        self.config_mut().prompt = vec![prompt.into()];
        self
    }
    /// Evaluate once per run in the Froodi request scope, before the first
    /// model call. Only names in `variables` are available to this callback.
    pub fn dynamic_prompt<F, Fut>(mut self, variables: &[&str], render: F) -> Self
    where
        F: Fn(PromptContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, Error>> + Send + 'static,
    {
        self.config_mut()
            .dynamic_prompts
            .push(DynamicPrompt::new(variables, render));
        self
    }
    /// Configure application defaults. A conversation and a single run may override them.
    pub fn options(mut self, options: RunOptions) -> Self {
        self.config_mut().options.extend(options);
        self
    }
    /// Append trusted guidance while preserving the original system prompt.
    pub fn append_prompt(mut self, text: impl AsRef<str>) -> Self {
        if !text.as_ref().is_empty() {
            self.config_mut().prompt.push(text.as_ref().to_owned());
        }
        self
    }
    /// Advertise tools that the caller will run externally, without registering
    /// any executable service. Client tools cannot override local tools.
    pub fn client_tools(
        mut self,
        tools: impl IntoIterator<Item = ToolSchema>,
    ) -> Result<Self, Error> {
        let cfg = self.config_mut();
        for tool in tools {
            if tool.name.trim().is_empty()
                || cfg.tools.contains_key(&tool.name)
                || cfg.client_tools.contains_key(&tool.name)
                || !tool.parameters.is_object()
            {
                return Err(Error::Config("invalid or duplicate client tool".into()));
            }
            cfg.client_tools.insert(tool.name.clone(), tool);
        }
        Ok(self)
    }
    pub fn tool_schemas(&self) -> Vec<ToolSchema> {
        self.config.schemas_from(&self.config.tools)
    }
    pub fn response_schema<T: Output>(self) -> Agent<T, P> {
        self.response(ResponseSchema::<T>::new())
    }
    /// Configure a native, prompted or transformed response for every turn.
    pub fn response<T: Send + 'static>(self, output: impl Into<ResponseSchema<T>>) -> Agent<T, P> {
        Agent {
            provider: self.provider,
            config: self.config,
            output: output.into(),
        }
    }
    /// Attach an extension to each run. Its tools are resolved only at run time.
    pub fn plugin(self, plugin: Plugin) -> Self {
        self.options(RunOptions::new().plugin(plugin))
    }
    pub fn tool(mut self, tool: impl Into<RegisteredTool>) -> Self {
        let tool = tool.into();
        if !tool.discovered || !self.config.is_client_tool(&tool.schema.name) {
            let cfg = self.config_mut();
            if !cfg.tools.contains_key(&tool.schema.name) {
                cfg.tool_order.push(tool.schema.name.clone());
            }
            tool.register(&mut cfg.tools);
        }
        self
    }
    pub fn tools(self, tools: impl IntoIterator<Item = RegisteredTool>) -> Self {
        tools.into_iter().fold(self, Self::tool)
    }
    pub fn history(mut self, history: Arc<dyn History>) -> Self {
        self.config_mut().history = history;
        self
    }
    pub fn event_bus(mut self, bus: Arc<dyn EventBus>) -> Self {
        self.config_mut().bus = bus;
        self
    }
    pub fn container(mut self, app: Container) -> Self {
        let cfg = self.config_mut();
        cfg.app = Scope::new(app, false);
        cfg.sessions = Default::default();
        self
    }
    /// The caller retains ownership of the App scope and its finalizers.
    pub fn typed_container<T>(self, app: TypedContainer<T>) -> Self {
        self.container(app.into_container())
    }
    pub fn limits(mut self, limits: Limits) -> Self {
        self.config_mut().limits = limits;
        self
    }
    pub fn max_output_tokens(mut self, limit: u64) -> Self {
        self.config_mut().options.max_output_tokens = Some(limit);
        self
    }
    pub fn concurrency(mut self, policy: Concurrency) -> Self {
        self.config_mut().concurrency = policy;
        self
    }
    pub fn tool_errors(mut self, policy: ToolErrors) -> Self {
        self.config_mut().tool_errors = policy;
        self
    }
    pub fn recovery(mut self, policy: Recovery) -> Self {
        self.config_mut().recovery = policy;
        self
    }
    pub fn inheritance(mut self, policy: Inheritance) -> Self {
        self.config_mut().inheritance = policy;
        self
    }
    pub fn child_failure(mut self, policy: ChildFailure) -> Self {
        self.config_mut().child_failure = policy;
        self
    }
    /// Route human questions independently from the approval handler.
    pub fn human_input(self, handler: HumanInputHandler) -> Self {
        self.options(RunOptions::new().human_input(handler))
    }
    pub fn approval_handler<S>(mut self, handler: S) -> Self
    where
        S: Service<ToolCall, Response = bool, Error = Error> + Clone + Send + Sync + 'static,
        S::Future: Send + 'static,
    {
        self.config_mut().approval = Some(BoxCloneSyncService::new(handler));
        self
    }
    pub fn model_layer<L, S>(mut self, layer: L) -> Self
    where
        L: Layer<ModelService, Service = S>,
        S: Service<ModelCall, Response = ModelResponse, Error = Error>
            + Clone
            + Send
            + Sync
            + 'static,
        S::Future: Send + 'static,
    {
        self.config_mut().model = BoxCloneSyncService::new(layer.layer(self.config.model.clone()));
        self
    }
    pub fn conversation(&self) -> Result<Conversation<O>, Error> {
        self.conversation_with_id(new_id())
    }
    /// Create a conversation with a private in-memory history. Its transcript
    /// is released with the last handle, including on an adapter's LRU eviction.
    pub fn temporary_conversation(&self) -> Result<Conversation<O>, Error> {
        self.clone()
            .history(Arc::new(MemoryHistory::default()))
            .conversation()
    }
    pub fn conversation_with_id(&self, id: impl Into<String>) -> Result<Conversation<O>, Error> {
        let id = id.into();
        if id.is_empty() {
            return Err(Error::Config("empty conversation id".into()));
        }
        let mut sessions = self.config.sessions.lock().unwrap();
        sessions.retain(|_, s| s.strong_count() > 0);
        let session = if let Some(session) = sessions.get(&id).and_then(Weak::upgrade) {
            session
        } else {
            let session = Arc::new(Session {
                stream_id: uuid::Uuid::parse_str(&id).unwrap_or_else(|_| uuid::Uuid::new_v4()),
                id: id.clone(),
                scope: self.config.app.child(DefaultScope::Session)?,
                gate: Default::default(),
            });
            sessions.insert(id, Arc::downgrade(&session));
            session
        };
        Ok(Conversation {
            config: self.config.clone(),
            session,
            output: self.output.clone(),
        })
    }
    pub async fn ask(&self, text: impl Into<Prompt>) -> Result<AgentReply<O>, Error> {
        self.conversation()?.ask(text).await
    }
    pub async fn ask_as<T: Output>(
        &self,
        text: impl Into<Prompt>,
    ) -> Result<AgentReply<T, O>, Error> {
        self.conversation()?.ask_as(text).await
    }
    pub async fn ask_with<T: Send + 'static>(
        &self,
        text: impl Into<Prompt>,
        output: impl Into<ResponseSchema<T>>,
    ) -> Result<AgentReply<T, O>, Error> {
        self.conversation()?.ask_with(text, output).await
    }
    pub fn run_with<T: Send + 'static>(
        &self,
        text: impl Into<Prompt>,
        output: impl Into<ResponseSchema<T>>,
    ) -> Result<AgentRun<T, O>, Error> {
        Ok(self.conversation()?.run_with(text, output))
    }
    pub fn run(&self, text: impl Into<Prompt>) -> Result<AgentRun<O>, Error> {
        Ok(self.conversation()?.run(text))
    }
    pub async fn resume(&self, events: Vec<Event>) -> Result<AgentReply<O>, Error> {
        self.conversation()?.resume(events).await
    }
    pub async fn approve(
        &self,
        pending: PendingApproval,
        allow: bool,
    ) -> Result<AgentReply<O>, Error> {
        self.conversation_with_id(&pending.conversation_id)?
            .approve(pending, allow)
            .await
    }
    pub fn as_tool(&self, description: impl Into<String>) -> RegisteredTool {
        let child = self.clone();
        let schema = ToolSchema {
            name: format!("task_{}", self.name()),
            description: description.into(),
            parameters: json!({"type":"object","properties":{"objective":{"type":"string"},"context":{"type":"string"}},"required":["objective"],"additionalProperties":false}),
            output_schema: Some(json!({"type":"string"})),
        };
        RegisteredTool::dynamic(
            schema,
            service_fn(move |req: ToolRequest| {
                let child = child.clone();
                async move {
                    let args = req.call.arguments;
                    let mut text = args["objective"]
                        .as_str()
                        .ok_or_else(|| Error::Config("missing objective".into()))?
                        .to_owned();
                    if let Some(context) = args["context"].as_str() {
                        text.push('\n');
                        text.push_str(context);
                    }
                    let parent = req.context.parent;
                    let stream_id = uuid::Uuid::new_v4();
                    let budget = req.context.budget.child(
                        child.config.limits.clone(),
                        UsageTarget {
                            id: stream_id.simple().to_string(),
                            agent: child.name().into(),
                            task: Some(req.context.call_id.clone()),
                            bus: child.config.bus.clone(),
                            history: child.config.history.clone(),
                        },
                    )?;
                    let mut config = (*child.config).clone();
                    if !matches!(config.inheritance, Inheritance::Independent) {
                        config.app = parent.app.clone();
                    }
                    let scope = match config.inheritance {
                        Inheritance::SharedSession => parent.session,
                        _ => config.app.child(DefaultScope::Session)?,
                    };
                    let conversation = Conversation::<O> {
                        config: Arc::new(config),
                        session: Arc::new(Session {
                            id: stream_id.simple().to_string(),
                            stream_id,
                            scope,
                            gate: Default::default(),
                        }),
                        output: child.output.clone(),
                    };
                    let turn = Turn {
                        conversation: &conversation,
                        bus: conversation.config.bus.clone(),
                        owner: Some(&req.context.scope),
                        task: conversation.config.task(
                            req.context
                                .task
                                .as_ref()
                                .map(|task| (task, req.context.call_id.as_str())),
                        ),
                        context: conversation
                            .config
                            .options
                            .resolve(Some(&req.context.variables))?,
                    };
                    let reply = turn
                        .execute(
                            Start::Ask(text.into()),
                            budget,
                            CancellationToken::new(),
                            &conversation.output,
                        )
                        .await;
                    if !matches!(conversation.config.inheritance, Inheritance::SharedSession) {
                        conversation.close().await;
                    }
                    Ok(Value::String(reply?.body))
                }
            }),
        )
    }
}

pub(crate) fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
pub struct Conversation<D = String> {
    pub(crate) config: Arc<Config>,
    pub(crate) session: Arc<Session>,
    output: ResponseSchema<D>,
}
impl<D> Clone for Conversation<D> {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            session: self.session.clone(),
            output: self.output.clone(),
        }
    }
}
pub(crate) enum Start {
    Ask(Prompt),
    Resume(Vec<Event>),
    Approve(PendingApproval, bool),
    ClientResults(Vec<(String, ToolResult)>),
    Recover,
}
impl<D: Send + 'static> Conversation<D> {
    /// Apply defaults to this handle and its replies. Sibling handles and
    /// the agent recipe keep their own configuration.
    pub fn options(mut self, options: RunOptions) -> Self {
        Arc::make_mut(&mut self.config).options.extend(options);
        self
    }
    /// Ask directly from the application without sending a message to the model.
    pub fn human(&self) -> HumanInput {
        HumanInput::bind(
            self.config.options.human.as_ref(),
            self.id(),
            None,
            &self.session.scope,
        )
    }
    pub fn id(&self) -> &str {
        &self.session.id
    }
    pub async fn close(&self) {
        let _guard = self.session.gate.lock().await;
        self.session.scope.close().await;
    }
    pub async fn history(&self) -> Result<Vec<Event>, Error> {
        self.config.history.load(self.id()).await
    }
    /// Source records from all turns in durable history, including descendants.
    pub async fn usage_report(&self) -> Result<UsageReport, Error> {
        UsageReport::from_events(&self.history().await?)
    }
    pub async fn subscribe(
        &self,
        capacity: usize,
        policy: OverflowPolicy,
    ) -> Result<Subscription, Error> {
        self.config.bus.subscribe(self.id(), capacity, policy).await
    }
    fn launch(&self, start: Start) -> AgentRun<D> {
        self.launch_with(start, self.output.clone())
    }
    fn launch_with<O: Send + 'static>(
        &self,
        start: Start,
        output: ResponseSchema<O>,
    ) -> AgentRun<O, D> {
        let bus = Arc::new(RunEvents {
            upstream: self.config.bus.clone(),
            local: MemoryEventBus::default(),
        });
        AgentRun {
            task: self.config.task(None),
            conversation: self.clone(),
            token: CancellationToken::new(),
            events: Arc::downgrade(&bus),
            pending: Some(Box::new(PendingRun {
                conversation: self.clone(),
                start,
                bus,
                output,
                options: RunOptions::new(),
            })),
            handle: None,
            detached: false,
        }
    }
    pub fn run(&self, text: impl Into<Prompt>) -> AgentRun<D> {
        self.launch(Start::Ask(text.into()))
    }
    pub async fn ask(&self, text: impl Into<Prompt>) -> Result<AgentReply<D>, Error> {
        self.run(text).result().await
    }
    pub async fn ask_as<O: Output>(
        &self,
        text: impl Into<Prompt>,
    ) -> Result<AgentReply<O, D>, Error> {
        self.ask_with(text, ResponseSchema::<O>::new()).await
    }
    /// This contract is scoped to one run. The reply retains the original conversation.
    pub fn run_with<T: Send + 'static>(
        &self,
        text: impl Into<Prompt>,
        output: impl Into<ResponseSchema<T>>,
    ) -> AgentRun<T, D> {
        self.launch_with(Start::Ask(text.into()), output.into())
    }
    pub async fn ask_with<T: Send + 'static>(
        &self,
        text: impl Into<Prompt>,
        output: impl Into<ResponseSchema<T>>,
    ) -> Result<AgentReply<T, D>, Error> {
        self.run_with(text, output).result().await
    }
    /// Explicitly reapply a one-turn contract after an interruption. Neither
    /// the callable nor request-scoped dependencies are serialized into history.
    pub async fn resume_with<T: Send + 'static>(
        &self,
        events: Vec<Event>,
        output: impl Into<ResponseSchema<T>>,
    ) -> Result<AgentReply<T, D>, Error> {
        self.launch_with(Start::Resume(events), output.into())
            .result()
            .await
    }
    pub async fn recover_with<T: Send + 'static>(
        &self,
        output: impl Into<ResponseSchema<T>>,
    ) -> Result<AgentReply<T, D>, Error> {
        self.launch_with(Start::Recover, output.into())
            .result()
            .await
    }
    pub async fn approve_with<T: Send + 'static>(
        &self,
        pending: PendingApproval,
        allow: bool,
        output: impl Into<ResponseSchema<T>>,
    ) -> Result<AgentReply<T, D>, Error> {
        self.launch_with(Start::Approve(pending, allow), output.into())
            .result()
            .await
    }
    pub async fn client_results_with<T: Send + 'static>(
        &self,
        results: impl IntoIterator<Item = (String, ToolResult)>,
        output: impl Into<ResponseSchema<T>>,
    ) -> Result<AgentReply<T, D>, Error> {
        self.launch_with(
            Start::ClientResults(results.into_iter().collect()),
            output.into(),
        )
        .result()
        .await
    }
    /// Seed history and subscribe before the first event of the resumed turn.
    pub fn resume_run(&self, events: Vec<Event>) -> AgentRun<D> {
        self.launch(Start::Resume(events))
    }
    pub async fn resume(&self, events: Vec<Event>) -> Result<AgentReply<D>, Error> {
        self.resume_run(events).result().await
    }
    pub async fn approve(
        &self,
        pending: PendingApproval,
        allow: bool,
    ) -> Result<AgentReply<D>, Error> {
        self.approve_run(pending, allow).result().await
    }
    pub fn approve_run(&self, pending: PendingApproval, allow: bool) -> AgentRun<D> {
        self.launch(Start::Approve(pending, allow))
    }
    /// Supply exactly one result per outstanding client call, in any order.
    pub fn client_results_run(
        &self,
        results: impl IntoIterator<Item = (String, ToolResult)>,
    ) -> AgentRun<D> {
        self.launch(Start::ClientResults(results.into_iter().collect()))
    }
    pub async fn client_results(
        &self,
        results: impl IntoIterator<Item = (String, ToolResult)>,
    ) -> Result<AgentReply<D>, Error> {
        self.client_results_run(results).result().await
    }
    pub fn recover_run(&self) -> AgentRun<D> {
        self.launch(Start::Recover)
    }
    pub async fn recover(&self) -> Result<AgentReply<D>, Error> {
        self.recover_run().result().await
    }
}
pub struct AgentReply<O = String, D = O> {
    pub body: String,
    pub content: O,
    /// The final output in model order. Pass to ask directly to reuse as a prompt.
    pub parts: Vec<Input>,
    /// Metadata from the final model response or the tool that finished the turn.
    pub metadata: Value,
    pub usage: Usage,
    /// All calls in this run, including charges forwarded by child agents.
    pub usage_report: UsageReport,
    pub conversation: Conversation<D>,
    pub tool_errors: Vec<Error>,
    /// Values after tools and response handlers have run. Not persisted to history.
    pub variables: Variables,
}
impl<O, D: Send + 'static> AgentReply<O, D> {
    pub async fn ask_with<T: Send + 'static>(
        &self,
        text: impl Into<Prompt>,
        output: impl Into<ResponseSchema<T>>,
    ) -> Result<AgentReply<T, D>, Error> {
        self.conversation.ask_with(text, output).await
    }
    pub async fn ask(&self, text: impl Into<Prompt>) -> Result<AgentReply<D>, Error> {
        self.conversation.ask(text).await
    }
    pub fn run(&self, text: impl Into<Prompt>) -> AgentRun<D> {
        self.conversation.run(text)
    }
    pub async fn history(&self) -> Result<Vec<Event>, Error> {
        self.conversation.history().await
    }
    pub async fn ask_as<T: Output>(
        &self,
        text: impl Into<Prompt>,
    ) -> Result<AgentReply<T, D>, Error> {
        self.conversation.ask_as(text).await
    }
}
type RunResult<O, D> = Result<AgentReply<O, D>, Error>;
type Join<O, D> = tokio::task::JoinHandle<RunResult<O, D>>;
struct PendingRun<O, D> {
    conversation: Conversation<D>,
    start: Start,
    bus: Arc<RunEvents>,
    output: ResponseSchema<O>,
    options: RunOptions,
}
/// Subscribe before starting. Dropping this handle signals cancellation unless detached.
#[must_use]
pub struct AgentRun<O = String, D = O> {
    pub conversation: Conversation<D>,
    task: Option<Task>,
    token: CancellationToken,
    events: Weak<RunEvents>,
    pending: Option<Box<PendingRun<O, D>>>,
    handle: Option<Join<O, D>>,
    detached: bool,
}
impl<O: Send + 'static, D: Send + 'static> AgentRun<O, D> {
    /// Subscribe before starting the run. The future owns only the queue
    /// address, so it remains Send inside a multithreaded request handler.
    pub fn subscribe(
        &self,
        capacity: usize,
        policy: OverflowPolicy,
    ) -> impl Future<Output = Result<Subscription, Error>> + Send + 'static {
        let events = self.events.clone();
        let id = self.conversation.id().to_owned();
        async move {
            events
                .upgrade()
                .ok_or(Error::Closed)?
                .subscribe(&id, capacity, policy)
                .await
        }
    }
    /// Use an owner-provided task instead of an implicit capability task.
    pub fn with_task(mut self, task: Task) -> Result<Self, Error> {
        if self.pending.is_none() {
            return Err(Error::Config("run already started".into()));
        }
        self.task = Some(task);
        Ok(self)
    }
    pub fn task(&self) -> Option<&Task> {
        self.task.as_ref()
    }
    /// Override this run only, before start. The next reply uses the conversation defaults.
    pub fn options(mut self, options: RunOptions) -> Result<Self, Error> {
        self.pending
            .as_mut()
            .ok_or_else(|| Error::Config("run already started".into()))?
            .options
            .extend(options);
        Ok(self)
    }
    pub fn start(&mut self) {
        if let Some(pending) = self.pending.take() {
            let cancel = self.token.clone();
            let task = self.task.clone();
            self.handle = Some(tokio::spawn(async move {
                let PendingRun {
                    conversation,
                    start,
                    bus,
                    output,
                    options,
                } = *pending;
                let mut defaults = conversation.config.options.clone();
                defaults.extend(options);
                let context = defaults.resolve(None)?;
                let budget = Budget::new(
                    conversation.config.limits.clone(),
                    UsageTarget {
                        id: conversation.id().into(),
                        agent: conversation.config.name.clone(),
                        task: None,
                        bus: bus.clone(),
                        history: conversation.config.history.clone(),
                    },
                );
                let turn = Turn {
                    conversation: &conversation,
                    bus,
                    owner: None,
                    task,
                    context,
                };
                turn.execute(start, budget, cancel, &output).await
            }));
        }
    }
    pub async fn result(mut self) -> RunResult<O, D> {
        self.start();
        self.handle
            .take()
            .unwrap()
            .await
            .map_err(|e| Error::Task(e.to_string()))?
    }
    pub async fn cancel(mut self) -> Result<(), Error> {
        self.token.cancel();
        if let Some(handle) = self.handle.take() {
            match handle.await.map_err(|e| Error::Task(e.to_string()))? {
                Ok(_) | Err(Error::Cancelled) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    pub fn detach(mut self) -> Join<O, D> {
        self.start();
        self.detached = true;
        self.handle.take().unwrap()
    }
}
impl<O, D> Drop for AgentRun<O, D> {
    fn drop(&mut self) {
        if !self.detached {
            self.token.cancel();
        }
    }
}
