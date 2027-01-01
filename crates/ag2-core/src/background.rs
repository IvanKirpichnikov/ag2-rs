//! Detached delegations. The per-conversation journal is independent of the
//! model transcript and its compare-and-consume approval boundary.
use crate::{
    agent::{Config, Start, new_id},
    execution::Turn,
    *,
};
use async_trait::async_trait;
use futures::FutureExt;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub(crate) const PREFIX: &str = "ag2-rs.background.";

#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundTask {
    pub task_id: String,
    pub agent_name: String,
    pub objective: String,
    pub parent_tool_call_id: String,
    pub parent_task_id: Option<String>,
    pub state: TaskState,
    pub progress: Map<String, Value>,
    pub result: Option<String>,
    pub error: Option<String>,
    /// A worker is attached to this session. A stored running task with no
    /// worker is a snapshot, never an instruction to repeat side effects.
    pub live: bool,
}

#[derive(Clone)]
struct Worker {
    task: Task,
    done: watch::Receiver<bool>,
}
impl Worker {
    async fn wait(mut self) {
        let _ = self.done.wait_for(|done| *done).await;
    }
}
#[derive(Default)]
pub(crate) struct Workers(Mutex<HashMap<String, Worker>>);
impl Workers {
    pub async fn stop(&self) {
        let workers: Vec<_> = self.0.lock().unwrap().values().cloned().collect();
        for worker in &workers {
            worker.task.cancel();
        }
        for worker in workers {
            worker.wait().await;
        }
    }
}

pub(crate) struct Route {
    parent: AgentContext,
    child_bus: Arc<dyn EventBus>,
    name: String,
    task_id: String,
    path: Vec<String>,
}
impl Route {
    pub fn new(ctx: &Context, config: &Config, task: &Task) -> Arc<Self> {
        let mut path = task.metadata().path;
        path.push(task.id().into());
        Arc::new(Self {
            parent: ctx.parent.clone(),
            child_bus: config.bus.clone(),
            name: config.name.clone(),
            task_id: task.id().into(),
            path,
        })
    }

    fn envelope(&self, event: &Event) -> Result<Event, Error> {
        let mut fields = Map::new();
        fields.insert("created_at".into(), json!(crate::event::now()));
        let id = match event {
            Event::Observation(o) if matches!(o.as_ref(), Observation::TaskStarted(info) if info.task_id == self.task_id) => {
                self.task_id.clone()
            }
            _ => new_id(),
        };
        fields.insert("origin_event_id".into(), json!(id));
        fields.insert("direction".into(), json!("up"));
        let mut inner = serde_json::to_value(event)?;
        if let Event::Usage(_) = event {
            let mut record = event
                .usage_record()?
                .ok_or_else(|| Error::Config("missing usage".into()))?;
            record.task_id.get_or_insert_with(|| self.task_id.clone());
            record.path.insert(0, self.task_id.clone());
            inner = record.event().into();
        }
        let route = Delegation {
            task_id: self.task_id.clone(),
            path: self.path.clone(),
            agent_name: self.name.clone(),
            inner,
            fields,
        };
        let observation = match event {
            Event::TextChunk(_) | Event::TextDelta(_) | Event::PartDelta(_) => {
                Observation::TransientChild(route)
            }
            _ => Observation::Child(route),
        };
        Ok(observation.into())
    }

    async fn write(&self, envelope: &Event) -> Result<(), Error> {
        self.parent
            .config
            .history
            .append(
                &format!("{PREFIX}{}", self.parent.session.id),
                std::slice::from_ref(envelope),
            )
            .await
    }

    async fn deliver(&self, id: &str, event: Event, envelope: Event) -> Result<(), Error> {
        tokio::try_join!(
            self.child_bus.publish(id, event),
            self.parent
                .config
                .bus
                .publish(&self.parent.session.id, envelope)
        )?;
        Ok(())
    }

    pub async fn launch<D: Send + 'static>(
        self: Arc<Self>,
        conversation: Conversation<D>,
        task: Task,
        text: String,
        budget: Budget,
        context: RunContext,
    ) -> Result<String, Error> {
        let id = task.id().to_owned();
        let lease = task.enter(Some((
            &self.name,
            conversation.id(),
            conversation.session.stream_id,
            &conversation.config.bus,
        )))?;
        // Commit the start before acknowledging the call, even if cancellation
        // wins the very first poll of the worker.
        self.write(&self.envelope(&lease.started.clone().into())?)
            .await?;
        let (done, rx) = watch::channel(false);
        self.parent.session.background.0.lock().unwrap().insert(
            id.clone(),
            Worker {
                task: task.clone(),
                done: rx,
            },
        );
        tokio::spawn(async move {
            let turn = Turn {
                conversation: &conversation,
                bus: conversation.config.bus.clone(),
                task: Some(task.clone()),
                owner: None,
                context,
            };
            let deadline = budget.deadline();
            let work = turn.execute_scoped(
                Start::Ask(text.into()),
                budget,
                CancellationToken::new(),
                &conversation.output,
                Some(&lease),
            );
            let result = AssertUnwindSafe(work)
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Err(Error::Task("background agent panicked".into())));
            conversation.close_child().await;
            if let Some(end) = lease.end(
                result
                    .as_ref()
                    .map(|reply| (Value::String(reply.body.clone()), reply.usage)),
            ) {
                let event = Event::from(end);
                if let Ok(envelope) = self.envelope(&event)
                    && self.write(&envelope).await.is_ok()
                {
                    // A blocked subscriber cannot hold cancellation hostage.
                    tokio::select! {
                        biased;
                        _ = self.deliver(conversation.id(), event, envelope) => (),
                        _ = task.interrupted() => (),
                        _ = async { if let Some(at) = deadline {tokio::time::sleep_until(at).await} else {std::future::pending::<()>().await} } => (),
                    }
                }
            }
            self.parent
                .session
                .background
                .0
                .lock()
                .unwrap()
                .remove(task.id());
            done.send_replace(true);
        });
        Ok(id)
    }
}
#[async_trait]
impl EventBus for Route {
    async fn publish(&self, id: &str, event: Event) -> Result<(), Error> {
        let envelope = self.envelope(&event)?;
        let started = matches!(&event, Event::Observation(o) if matches!(o.as_ref(), Observation::TaskStarted(info) if info.task_id == self.task_id));
        if !started
            && !matches!(
                &event,
                Event::TextDelta(_) | Event::TextChunk(_) | Event::PartDelta(_)
            )
        {
            self.write(&envelope).await?;
        }
        self.deliver(id, event, envelope).await
    }
    async fn subscribe(
        &self,
        id: &str,
        capacity: usize,
        policy: OverflowPolicy,
    ) -> Result<Subscription, Error> {
        self.child_bus.subscribe(id, capacity, policy).await
    }
}

fn absent() -> Error {
    Error::Task("unknown background task in this conversation".into())
}

fn records(events: &[Event]) -> impl Iterator<Item = &Delegation> {
    events.iter().filter_map(|event| match event {
        Event::Observation(o) => match o.as_ref() {
            Observation::Child(route) => Some(route),
            _ => None,
        },
        _ => None,
    })
}

fn snapshots(events: &[Event]) -> Result<Vec<BackgroundTask>, Error> {
    let mut tasks: Vec<BackgroundTask> = vec![];
    let mut index = HashMap::<&str, usize>::new();
    for record in records(events) {
        let Event::Observation(obs) = record.source_event()? else {
            continue;
        };
        if let Observation::TaskStarted(info) = obs.as_ref()
            && info.task_id == record.task_id
        {
            index.insert(&record.task_id, tasks.len());
            tasks.push(BackgroundTask {
                task_id: record.task_id.clone(),
                agent_name: record.agent_name.clone(),
                objective: info.objective.clone(),
                parent_tool_call_id: info
                    .fields
                    .get("parent_tool_call_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::Storage("missing background parent call".into()))?
                    .into(),
                parent_task_id: info
                    .fields
                    .get("parent_task_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                state: TaskState::Running,
                progress: Map::new(),
                result: None,
                error: None,
                live: false,
            });
            continue;
        }
        let Some(&i) = index.get(record.task_id.as_str()) else {
            continue;
        };
        let task = &mut tasks[i];
        match *obs {
            Observation::TaskProgress(info) if info.task_id == task.task_id => {
                if let Some(payload) = info.fields.get("payload").and_then(Value::as_object) {
                    task.progress.extend(payload.clone());
                }
            }
            Observation::TaskCompleted(info) if info.task_id == task.task_id => {
                task.state = TaskState::Completed;
                task.result = info
                    .fields
                    .get("result")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            Observation::TaskFailed(info) if info.task_id == task.task_id => {
                task.state = TaskState::Failed;
                task.error = info
                    .fields
                    .get("error")
                    .and_then(|e| e["message"].as_str())
                    .map(str::to_owned);
            }
            Observation::TaskExpired(info) if info.task_id == task.task_id => {
                task.state = TaskState::Expired
            }
            Observation::TaskCancelled(info) if info.task_id == task.task_id => {
                task.state = TaskState::Cancelled
            }
            _ => {}
        }
    }
    Ok(tasks)
}

pub(crate) fn receipts(events: &[Event]) -> impl Iterator<Item = &str> {
    events.iter().flat_map(|event| {
        let results = match event {
            Event::ToolResults(v) => v["results"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default(),
            Event::ToolResult(v) => std::slice::from_ref(v),
            _ => &[],
        };
        results
            .iter()
            .filter_map(|v| v["result"]["data"]["metadata"]["ag2_rs_background_id"].as_str())
    })
}

impl<D: Send + 'static> Conversation<D> {
    pub(crate) async fn journal(&self) -> Result<Vec<Event>, Error> {
        self.config
            .history
            .load(&format!("{PREFIX}{}", self.id()))
            .await
    }
    pub async fn background_tasks(&self) -> Result<Vec<BackgroundTask>, Error> {
        let mut tasks = snapshots(&self.journal().await?)?;
        let workers = self.session.background.0.lock().unwrap();
        for task in &mut tasks {
            task.live = workers.contains_key(&task.task_id);
        }
        Ok(tasks)
    }
    pub async fn background(&self, id: &str) -> Result<BackgroundTask, Error> {
        self.background_tasks()
            .await?
            .into_iter()
            .find(|t| t.task_id == id)
            .ok_or_else(absent)
    }
    pub async fn background_events(&self, id: &str) -> Result<Vec<Event>, Error> {
        let journal = self.journal().await?;
        let events = records(&journal)
            .filter(|r| r.task_id == id)
            .map(Delegation::source_event)
            .collect::<Result<Vec<_>, _>>()?;
        if events.is_empty() {
            return Err(absent());
        }
        Ok(events)
    }
    pub async fn wait_background(&self, id: &str) -> Result<BackgroundTask, Error> {
        let worker = self.session.background.0.lock().unwrap().get(id).cloned();
        if let Some(worker) = worker {
            worker.wait().await;
        }
        let task = self.background(id).await?;
        if !task.state.is_terminal() {
            return Err(Error::Task("no live worker or recorded outcome".into()));
        }
        Ok(task)
    }
    pub async fn cancel_background(&self, id: &str) -> Result<BackgroundTask, Error> {
        if let Some(worker) = self.session.background.0.lock().unwrap().get(id) {
            worker.task.cancel();
        }
        self.wait_background(id).await
    }
    pub(crate) async fn background_inbox(&self, events: &[Event]) -> Result<Inbox, Error> {
        let mut inbox = Inbox::default();
        let mut pending: HashSet<_> = receipts(events).collect();
        if pending.is_empty() {
            return Ok(inbox);
        }
        for event in events {
            if let Event::ModelRequest(v) = event
                && let Some(ids) = v["ag2_rs_background"].as_array()
            {
                for id in ids.iter().filter_map(Value::as_str) {
                    pending.remove(id);
                }
            }
        }
        if pending.is_empty() {
            return Ok(inbox);
        }
        for task in snapshots(&self.journal().await?)? {
            if !pending.contains(task.task_id.as_str()) {
                continue;
            }
            let outcome = match task.state {
                TaskState::Completed => format!("completed:\n{}", task.result.unwrap_or_default()),
                TaskState::Failed => format!("failed:\n{}", task.error.unwrap_or_default()),
                TaskState::Expired => "expired".into(),
                TaskState::Cancelled => "cancelled".into(),
                _ => continue,
            };
            inbox.parts.push(Input::text(format!(
                "Background task {} ({}) {outcome}",
                task.task_id, task.objective
            )));
            inbox.ids.push(task.task_id);
        }
        Ok(inbox)
    }
}

#[derive(Default)]
pub(crate) struct Inbox {
    ids: Vec<String>,
    parts: Vec<Input>,
}
impl Inbox {
    pub fn prepend(&mut self, prompt: &mut Prompt) {
        self.parts.append(&mut prompt.0);
        prompt.0 = std::mem::take(&mut self.parts);
    }
    pub fn mark(self, mut event: Event) -> Event {
        if !self.ids.is_empty()
            && let Event::ModelRequest(v) = &mut event
        {
            v["ag2_rs_background"] = json!(self.ids);
        }
        event
    }
    pub fn drain(mut self) -> Option<Event> {
        if self.parts.is_empty() {
            return None;
        }
        let mut request = Event::request(std::mem::take(&mut self.parts));
        if let Event::ModelRequest(v) = &mut request {
            v["__event__"] = json!("ag2.events.input_events.DrainedModelRequest");
            v["origin"] = json!("service");
            v["starts_turn"] = json!(false);
        }
        Some(self.mark(request))
    }
}
