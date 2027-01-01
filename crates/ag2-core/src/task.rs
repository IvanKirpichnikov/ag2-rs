//! An owned operation with a single terminal transition and optional checkpoints.
use crate::{Error, EventBus, KnowledgeStore, Limit, Observation, TaskInfo, Usage};
use async_trait::async_trait;
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{sync::broadcast, time::Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    #[default]
    Created,
    Running,
    Completed,
    Failed,
    Expired,
    Cancelled,
}
impl TaskState {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Created | Self::Running)
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskSpec {
    pub title: String,
    pub description: String,
    pub payload: Map<String, Value>,
    pub capability: Option<String>,
}
impl TaskSpec {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }
    pub fn capability(mut self, capability: impl Into<String>) -> Self {
        self.capability = Some(capability.into());
        self
    }
}
impl From<&str> for TaskSpec {
    fn from(title: &str) -> Self {
        Self::new(title)
    }
}
impl From<String> for TaskSpec {
    fn from(title: String) -> Self {
        Self::new(title)
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskMetadata {
    pub task_id: String,
    pub owner_id: String,
    pub spec: TaskSpec,
    pub state: TaskState,
    pub created_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub expires_at: Option<String>,
    pub last_progress_at: Option<String>,
    pub progress: Map<String, Value>,
    pub result: Value,
    pub error: String,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_from: Option<String>,
}

/// Owner-private data. This object is never published on the event bus.
#[derive(Clone, Serialize, Deserialize)]
pub struct TaskCheckpoint {
    pub task_id: String,
    pub owner_id: String,
    pub state: Map<String, Value>,
}

#[async_trait]
pub trait CheckpointStore: Send + Sync + 'static {
    async fn read(&self, task_id: &str) -> Result<Option<TaskCheckpoint>, Error>;
    async fn write(&self, entry: &TaskCheckpoint) -> Result<(), Error>;
}

/// Use a private knowledge-store namespace that tools cannot browse.
#[derive(Clone)]
pub struct KnowledgeCheckpoints(pub Arc<dyn KnowledgeStore>);
fn key(id: &str) -> Result<String, Error> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Config("invalid checkpoint id".into()));
    }
    Ok(format!("/checkpoints/{id}.json"))
}
#[async_trait]
impl CheckpointStore for KnowledgeCheckpoints {
    async fn read(&self, id: &str) -> Result<Option<TaskCheckpoint>, Error> {
        self.0
            .get(&key(id)?)
            .await?
            .map(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|_| Error::Storage("invalid checkpoint envelope".into()))
            })
            .transpose()
    }
    async fn write(&self, entry: &TaskCheckpoint) -> Result<(), Error> {
        self.0
            .put(&key(&entry.task_id)?, &serde_json::to_vec(entry)?)
            .await
    }
}

pub struct TaskBuilder {
    owner: String,
    spec: TaskSpec,
    ttl: Option<Duration>,
    parent_deadline: Option<Instant>,
    store: Option<Arc<dyn CheckpointStore>>,
    resume_from: Option<String>,
    path: Vec<String>,
    parent_call: Option<String>,
    cancel: CancellationToken,
    expire: CancellationToken,
}
impl TaskBuilder {
    pub fn ttl(mut self, ttl: Duration) -> Self {
        self.ttl = Some(ttl);
        self
    }
    pub fn checkpoint_store(mut self, store: Arc<dyn CheckpointStore>) -> Self {
        self.store = Some(store);
        self
    }
    pub fn resume_from(mut self, id: impl Into<String>) -> Self {
        self.resume_from = Some(id.into());
        self
    }
    pub fn parent_tool_call(mut self, id: impl Into<String>) -> Self {
        self.parent_call = Some(id.into());
        self
    }
    pub fn build(self) -> Task {
        let id = Uuid::new_v4().simple().to_string();
        let metadata = TaskMetadata {
            task_id: id.clone(),
            owner_id: self.owner,
            spec: self.spec,
            state: TaskState::Created,
            created_at: timestamp(OffsetDateTime::now_utc()),
            started_at: None,
            completed_at: None,
            expires_at: None,
            last_progress_at: None,
            progress: Map::new(),
            result: Value::Null,
            error: String::new(),
            channel_id: None,
            parent_task_id: self.path.last().cloned(),
            parent_tool_call_id: self.parent_call,
            path: self.path,
            resume_from: self.resume_from,
        };
        let status = Status {
            agent: metadata.owner_id.clone(),
            metadata,
            stream: Uuid::new_v4(),
            deadline: self.parent_deadline,
            resumed: None,
            terminal: None,
            route: None,
            sender: Some(broadcast::channel(64).0),
        };
        Task(Arc::new(Inner {
            id,
            ttl: self.ttl,
            store: self.store,
            cancel: self.cancel,
            expire: self.expire,
            status: Mutex::new(status),
            writing: Default::default(),
        }))
    }
}
fn timestamp(dt: OffsetDateTime) -> String {
    dt.format(&Rfc3339).expect("current time in RFC3339 range")
}
struct Route {
    conversation: String,
    bus: Weak<dyn EventBus>,
}
struct Status {
    metadata: TaskMetadata,
    agent: String,
    stream: Uuid,
    deadline: Option<Instant>,
    resumed: Option<Value>,
    terminal: Option<Observation>,
    route: Option<Route>,
    sender: Option<broadcast::Sender<Observation>>,
}
impl Status {
    fn info(&self) -> TaskInfo {
        let mut info = TaskInfo::for_run(&self.agent, &self.metadata.task_id);
        info.objective = self.metadata.spec.title.clone();
        info.fields.insert("path".into(), json!(self.metadata.path));
        if let Some(parent) = &self.metadata.parent_task_id {
            info.fields.insert("parent_task_id".into(), json!(parent));
        }
        info
    }
    fn emit(&self, event: &Observation) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(event.clone());
        }
    }
}
struct Inner {
    id: String,
    ttl: Option<Duration>,
    store: Option<Arc<dyn CheckpointStore>>,
    cancel: CancellationToken,
    expire: CancellationToken,
    status: Mutex<Status>,
    writing: tokio::sync::Mutex<()>,
}

/// Clones are handles to a single execution. Use a new task for each attempt.
#[derive(Clone)]
pub struct Task(Arc<Inner>);
impl Task {
    pub fn new(owner: impl Into<String>, spec: impl Into<TaskSpec>) -> Self {
        Self::builder(owner, spec).build()
    }
    pub fn builder(owner: impl Into<String>, spec: impl Into<TaskSpec>) -> TaskBuilder {
        TaskBuilder {
            owner: owner.into(),
            spec: spec.into(),
            ttl: None,
            parent_deadline: None,
            store: None,
            resume_from: None,
            path: vec![],
            parent_call: None,
            cancel: CancellationToken::new(),
            expire: CancellationToken::new(),
        }
    }
    pub fn child(&self, spec: impl Into<TaskSpec>) -> TaskBuilder {
        let s = self.0.status.lock().unwrap();
        let mut path = s.metadata.path.clone();
        path.push(self.id().to_owned());
        TaskBuilder {
            path,
            parent_deadline: s.deadline,
            store: self.0.store.clone(),
            cancel: self.0.cancel.child_token(),
            expire: self.0.expire.child_token(),
            ..Self::builder(s.metadata.owner_id.clone(), spec)
        }
    }
    pub fn id(&self) -> &str {
        &self.0.id
    }
    pub fn state(&self) -> TaskState {
        self.0.status.lock().unwrap().metadata.state
    }
    pub fn metadata(&self) -> TaskMetadata {
        self.0.status.lock().unwrap().metadata.clone()
    }
    pub fn resumed_state(&self) -> Option<Value> {
        self.0.status.lock().unwrap().resumed.clone()
    }
    pub fn terminal(&self) -> Option<Observation> {
        self.0.status.lock().unwrap().terminal.clone()
    }
    /// Subscribe before running. A lagging reader can retrieve the final
    /// observation separately via `terminal`. The sender closes on completion.
    pub fn subscribe(&self) -> broadcast::Receiver<Observation> {
        let s = self.0.status.lock().unwrap();
        if let Some(tx) = &s.sender {
            return tx.subscribe();
        }
        let (tx, rx) = broadcast::channel(1);
        if let Some(event) = &s.terminal {
            let _ = tx.send(event.clone());
        }
        rx
    }
    pub fn cancel(&self) {
        self.0.cancel.cancel();
    }
    pub fn expire(&self) {
        self.0.expire.cancel();
    }
    pub async fn progress(&self, payload: Value) -> Result<(), Error> {
        let Value::Object(payload) = payload else {
            return Err(Error::Config("progress must be an object".into()));
        };
        let event = {
            let mut s = self.0.status.lock().unwrap();
            if s.metadata.state.is_terminal() {
                return Ok(());
            }
            if s.metadata.state != TaskState::Running {
                return Err(Error::Task("task has not started".into()));
            }
            s.metadata.progress.extend(payload.clone());
            s.metadata.last_progress_at = Some(timestamp(OffsetDateTime::now_utc()));
            let mut info = s.info();
            info.fields.insert("content".into(), json!(""));
            info.fields.insert("payload".into(), Value::Object(payload));
            let event = Observation::TaskProgress(info);
            s.emit(&event);
            event
        };
        self.publish(event).await
    }
    pub async fn checkpoint(&self, data: Value) -> Result<(), Error> {
        let Value::Object(state) = data else {
            return Err(Error::Config("checkpoint must be an object".into()));
        };
        let _guard = self.0.writing.lock().await;
        let owner_id = {
            let s = self.0.status.lock().unwrap();
            if s.metadata.state.is_terminal() {
                return Ok(());
            }
            if s.metadata.state != TaskState::Running {
                return Err(Error::Task("task has not started".into()));
            }
            s.metadata.owner_id.clone()
        };
        let store = self
            .0
            .store
            .as_ref()
            .ok_or_else(|| Error::Config("no checkpoint store".into()))?;
        store
            .write(&TaskCheckpoint {
                task_id: self.id().into(),
                owner_id,
                state,
            })
            .await
    }

    /// Drive a standalone operation. The result is public in TaskCompleted.
    pub async fn run<T, F, Fut>(&self, work: F) -> Result<T, Error>
    where
        T: Serialize,
        F: FnOnce(Task) -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        let lease = self.enter(None)?;
        let result = tokio::select! {
            biased;
            error=self.interrupted()=>Err(error),
            r=async{
                lease.initialize().await?;
                let output=work(self.clone()).await?;
                self.check_running()?;
                let wire=serde_json::to_value(&output)?;
                Ok((output,wire))
            }=>r,
        };
        match result {
            Ok((output, wire)) => {
                lease.end(Ok((wire, Usage::default())));
                Ok(output)
            }
            Err(error) => {
                lease.end(Err(&error));
                Err(error)
            }
        }
    }

    pub(crate) fn enter(
        &self,
        route: Option<(&str, &str, Uuid, &Arc<dyn EventBus>)>,
    ) -> Result<TaskLease, Error> {
        let mut s = self.0.status.lock().unwrap();
        if s.metadata.state != TaskState::Created {
            return Err(Error::Task("task already started".into()));
        }
        if s.metadata.owner_id.trim().is_empty() || s.metadata.spec.title.trim().is_empty() {
            return Err(Error::Config("empty task owner or title".into()));
        }
        let now = OffsetDateTime::now_utc();
        let clock = Instant::now();
        let inherited = s.deadline.map(|d| d.saturating_duration_since(clock));
        if let Some(ttl) = self.0.ttl.into_iter().chain(inherited).min() {
            let invalid = || Error::Config("task lifetime out of range".into());
            let deadline = clock.checked_add(ttl).ok_or_else(invalid)?;
            let expiry = now
                .checked_add(time::Duration::try_from(ttl).map_err(|_| invalid())?)
                .ok_or_else(invalid)?;
            s.metadata.expires_at = Some(expiry.format(&Rfc3339).map_err(|_| invalid())?);
            s.deadline = Some(deadline);
        }
        if let Some((agent, id, stream, bus)) = route {
            s.agent = agent.into();
            s.stream = stream;
            s.route = Some(Route {
                conversation: id.into(),
                bus: Arc::downgrade(bus),
            });
        }
        s.metadata.state = TaskState::Running;
        s.metadata.started_at = Some(timestamp(now));
        let started = s.info().started(&s.metadata);
        s.emit(&started);
        Ok(TaskLease {
            task: self.clone(),
            started,
        })
    }

    pub(crate) fn check_running(&self) -> Result<(), Error> {
        if self.0.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if self.0.expire.is_cancelled()
            || self
                .0
                .status
                .lock()
                .unwrap()
                .deadline
                .is_some_and(|at| at <= Instant::now())
        {
            return Err(Error::Limit(Limit::Time));
        }
        Ok(())
    }
    pub(crate) async fn interrupted(&self) -> Error {
        if let Err(error) = self.check_running() {
            return error;
        }
        let deadline = self.0.status.lock().unwrap().deadline;
        tokio::select! {
            biased;
            _=self.0.cancel.cancelled()=>Error::Cancelled,
            _=self.0.expire.cancelled()=>Error::Limit(Limit::Time),
            _=async{if let Some(at)=deadline{tokio::time::sleep_until(at).await}else{std::future::pending::<()>().await}}=>Error::Limit(Limit::Time),
        }
    }
    pub(crate) async fn publish(&self, event: Observation) -> Result<(), Error> {
        let route = self
            .0
            .status
            .lock()
            .unwrap()
            .route
            .as_ref()
            .and_then(|r| Some((r.conversation.clone(), r.bus.upgrade()?)));
        if let Some((id, bus)) = route {
            bus.publish(&id, event.into()).await?;
        }
        Ok(())
    }
}

pub(crate) struct TaskLease {
    task: Task,
    pub(crate) started: Observation,
}
impl TaskLease {
    pub async fn initialize(&self) -> Result<(), Error> {
        self.task.publish(self.started.clone()).await?;
        self.task.check_running()?;
        let Some(id) = self
            .task
            .0
            .status
            .lock()
            .unwrap()
            .metadata
            .resume_from
            .clone()
        else {
            return Ok(());
        };
        key(&id)?;
        let store = self
            .task
            .0
            .store
            .as_ref()
            .ok_or_else(|| Error::Config("no checkpoint store".into()))?;
        let invalid = || Error::Task("checkpoint unavailable to this owner".into());
        let checkpoint = store.read(&id).await?.ok_or_else(invalid)?;
        let mut s = self.task.0.status.lock().unwrap();
        if checkpoint.owner_id != s.metadata.owner_id || checkpoint.task_id != id {
            return Err(invalid());
        }
        s.resumed = Some(Value::Object(checkpoint.state));
        Ok(())
    }
    pub fn end(&self, result: Result<(Value, Usage), &Error>) -> Option<Observation> {
        let mut s = self.task.0.status.lock().unwrap();
        if s.metadata.state != TaskState::Running {
            return None;
        }
        let info = s.info();
        let event = match result {
            Ok((value, usage)) => {
                s.metadata.state = TaskState::Completed;
                s.metadata.result = value.clone();
                info.completed(s.stream, value, usage)
            }
            Err(error) => {
                s.metadata.state = match error {
                    Error::Cancelled => TaskState::Cancelled,
                    Error::Limit(Limit::Time) => TaskState::Expired,
                    _ => TaskState::Failed,
                };
                let terminal = info.ended(error);
                if let Observation::TaskFailed(details) = &terminal {
                    s.metadata.error = details.fields["error"]["message"]
                        .as_str()
                        .unwrap_or_default()
                        .into();
                }
                terminal
            }
        };
        s.metadata.completed_at = Some(timestamp(OffsetDateTime::now_utc()));
        s.terminal = Some(event.clone());
        s.emit(&event);
        s.sender.take();
        Some(event)
    }
}
impl Drop for TaskLease {
    fn drop(&mut self) {
        // A dropped nested future cannot await its bus. The owner still sees
        // the terminal state synchronously, even with a stalled subscriber.
        if let Some(event) = self.end(Err(&Error::Cancelled)) {
            let _ = self.task.publish(event).now_or_never();
        }
    }
}
