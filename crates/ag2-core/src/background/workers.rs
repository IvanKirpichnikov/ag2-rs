//! Session-local worker handles and unacknowledged terminal records.
use super::{BackgroundTask, child_record, journal_key};
use crate::{Error, Event, History, Task};
use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};
use tokio::sync::{Mutex as AsyncMutex, watch};

fn origin(event: &Event) -> Option<&str> {
    child_record(event)?.fields.get("origin_event_id")?.as_str()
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
pub(crate) struct Workers {
    active: Mutex<HashMap<String, Worker>>,
    deferred: AsyncMutex<Vec<Event>>,
}
impl Workers {
    pub(super) fn register(&self, task: Task) -> watch::Sender<bool> {
        let (done, rx) = watch::channel(false);
        self.active
            .lock()
            .unwrap()
            .insert(task.id().to_owned(), Worker { task, done: rx });
        done
    }
    pub(super) fn remove(&self, id: &str) {
        self.active.lock().unwrap().remove(id);
    }
    pub(super) fn mark_live(&self, tasks: &mut [BackgroundTask]) {
        let active = self.active.lock().unwrap();
        for task in tasks {
            task.live = active.contains_key(&task.task_id);
        }
    }
    pub(super) fn cancel(&self, id: &str) {
        if let Some(worker) = self.active.lock().unwrap().get(id) {
            worker.task.cancel();
        }
    }
    pub(super) async fn wait(&self, id: &str) {
        let worker = self.active.lock().unwrap().get(id).cloned();
        if let Some(worker) = worker {
            worker.wait().await;
        }
    }
    pub(crate) async fn stop(&self) {
        let workers: Vec<_> = self.active.lock().unwrap().values().cloned().collect();
        for worker in &workers {
            worker.task.cancel();
        }
        for worker in workers {
            worker.wait().await;
        }
    }

    pub(super) async fn defer(&self, terminal: Event) {
        self.deferred.lock().await.push(terminal);
    }

    /// Retrying an append after a lost acknowledgment must not duplicate
    /// terminal observations. Serialize reconciliation across local waiters,
    /// keeping the original envelopes until storage confirms the write.
    pub(super) async fn read(&self, history: &dyn History, id: &str) -> Result<Vec<Event>, Error> {
        let key = journal_key(id);
        let mut pending = self.deferred.lock().await;
        if pending.is_empty() {
            drop(pending);
            return history.load(&key).await;
        }
        let mut events = history.load(&key).await?;
        let committed: HashSet<_> = events.iter().filter_map(origin).collect();
        pending.retain(|event| !origin(event).is_some_and(|id| committed.contains(id)));
        if !pending.is_empty() {
            history.append(&key, &pending).await?;
            events.append(&mut pending);
        }
        Ok(events)
    }
}
