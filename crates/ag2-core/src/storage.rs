use crate::{Error, Event, PendingApproval};
use async_trait::async_trait;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::{Mutex, RwLock, mpsc};

#[async_trait]
pub trait History: Send + Sync + 'static {
    async fn load(&self, id: &str) -> Result<Vec<Event>, Error>;
    async fn append(&self, id: &str, events: &[Event]) -> Result<(), Error>;
    async fn replace(&self, id: &str, events: &[Event]) -> Result<(), Error>;
    /// Atomically remove the last event if it is this pending approval.
    /// A backend without atomic consumption must decline resumable approvals.
    async fn consume_approval(&self, _pending: &PendingApproval) -> Result<bool, Error> {
        Err(Error::Storage(
            "history does not support atomic approval consumption".into(),
        ))
    }
}
#[derive(Default)]
pub struct MemoryHistory(RwLock<HashMap<String, Vec<Event>>>);
#[async_trait]
impl History for MemoryHistory {
    async fn load(&self, id: &str) -> Result<Vec<Event>, Error> {
        Ok(self.0.read().await.get(id).cloned().unwrap_or_default())
    }
    async fn append(&self, id: &str, events: &[Event]) -> Result<(), Error> {
        self.0
            .write()
            .await
            .entry(id.into())
            .or_default()
            .extend_from_slice(events);
        Ok(())
    }
    async fn replace(&self, id: &str, events: &[Event]) -> Result<(), Error> {
        self.0.write().await.insert(id.into(), events.to_vec());
        Ok(())
    }
    async fn consume_approval(&self, pending: &PendingApproval) -> Result<bool, Error> {
        let mut history = self.0.write().await;
        let Some(events) = history.get_mut(&pending.conversation_id) else {
            return Ok(false);
        };
        Ok(events.pop_if(|event| *event == pending.event()).is_some())
    }
}

#[async_trait]
pub trait KnowledgeStore: Send + Sync + 'static {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, Error>;
    async fn put(&self, key: &str, value: &[u8]) -> Result<(), Error>;
    async fn delete(&self, key: &str) -> Result<(), Error>;
    async fn list(&self, prefix: &str) -> Result<Vec<String>, Error>;
    async fn append(&self, key: &str, value: &[u8]) -> Result<u64, Error>;
    async fn read_range(&self, key: &str, start: u64, end: Option<u64>) -> Result<Vec<u8>, Error>;
    async fn exists(&self, key: &str) -> Result<bool, Error>;
}
pub fn normalize_knowledge_path(path: &str) -> Result<String, Error> {
    if path.contains(['\0', '\\']) || path.split('/').any(|p| p == "..") {
        return Err(Error::Storage("invalid knowledge path".into()));
    }
    let parts = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect::<Vec<_>>();
    Ok(format!("/{}", parts.join("/")))
}
#[derive(Default)]
pub struct MemoryKnowledgeStore(RwLock<BTreeMap<String, Vec<u8>>>);
impl MemoryKnowledgeStore {
    fn file(key: &str) -> Result<String, Error> {
        let path = normalize_knowledge_path(key)?;
        if path == "/" {
            return Err(Error::Storage("root is a directory".into()));
        }
        Ok(path)
    }
}
#[async_trait]
impl KnowledgeStore for MemoryKnowledgeStore {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        Ok(self
            .0
            .read()
            .await
            .get(&normalize_knowledge_path(key)?)
            .cloned())
    }
    async fn put(&self, key: &str, value: &[u8]) -> Result<(), Error> {
        self.0
            .write()
            .await
            .insert(Self::file(key)?, value.to_owned());
        Ok(())
    }
    async fn delete(&self, key: &str) -> Result<(), Error> {
        let path = normalize_knowledge_path(key)?;
        let prefix = format!("{}/", path.trim_end_matches('/'));
        self.0
            .write()
            .await
            .retain(|k, _| *k != path && !k.starts_with(&prefix));
        Ok(())
    }
    async fn list(&self, prefix: &str) -> Result<Vec<String>, Error> {
        let path = format!(
            "{}/",
            normalize_knowledge_path(prefix)?.trim_end_matches('/')
        );
        Ok(self
            .0
            .read()
            .await
            .keys()
            .filter_map(|k| k.strip_prefix(&path))
            .map(|k| k.split_inclusive('/').next().unwrap_or_default().to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect())
    }
    async fn append(&self, key: &str, value: &[u8]) -> Result<u64, Error> {
        let mut map = self.0.write().await;
        let file = map.entry(Self::file(key)?).or_default();
        let previous = file.len() as u64;
        file.extend_from_slice(value);
        Ok(previous)
    }
    async fn read_range(&self, key: &str, start: u64, end: Option<u64>) -> Result<Vec<u8>, Error> {
        let map = self.0.read().await;
        let Some(file) = map.get(&normalize_knowledge_path(key)?) else {
            return Ok(vec![]);
        };
        let end = end.unwrap_or(u64::MAX).min(file.len() as u64);
        Ok(file[start.min(end) as usize..end as usize].to_vec())
    }
    async fn exists(&self, key: &str) -> Result<bool, Error> {
        let path = normalize_knowledge_path(key)?;
        let map = self.0.read().await;
        let prefix = format!("{path}/");
        Ok(path == "/" || map.contains_key(&path) || map.keys().any(|k| k.starts_with(&prefix)))
    }
}
#[async_trait]
pub trait EventBus: Send + Sync + 'static {
    async fn publish(&self, id: &str, event: Event) -> Result<(), Error>;
    async fn subscribe(
        &self,
        id: &str,
        capacity: usize,
        policy: OverflowPolicy,
    ) -> Result<Subscription, Error>;
}
/// Each run has its own queue even when several turns share a conversation.
/// Dropping the run's publisher closes these queues after their last event.
pub(crate) struct RunEvents {
    pub upstream: Arc<dyn EventBus>,
    pub local: MemoryEventBus,
}
#[async_trait]
impl EventBus for RunEvents {
    async fn publish(&self, id: &str, event: Event) -> Result<(), Error> {
        tokio::try_join!(
            self.upstream.publish(id, event.clone()),
            self.local.publish(id, event)
        )?;
        Ok(())
    }
    async fn subscribe(
        &self,
        id: &str,
        capacity: usize,
        policy: OverflowPolicy,
    ) -> Result<Subscription, Error> {
        self.local.subscribe(id, capacity, policy).await
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OverflowPolicy {
    #[default]
    Wait,
    DropNewest,
    Error,
}
pub struct Subscription {
    rx: mpsc::Receiver<Event>,
    missed: Arc<AtomicU64>,
}
#[derive(Clone)]
pub struct EventSender {
    tx: mpsc::Sender<Event>,
    policy: OverflowPolicy,
    missed: Arc<AtomicU64>,
}
impl Subscription {
    pub fn channel(capacity: usize, policy: OverflowPolicy) -> Result<(EventSender, Self), Error> {
        if capacity == 0 || capacity > tokio::sync::Semaphore::MAX_PERMITS {
            return Err(Error::Config("invalid channel capacity".into()));
        }
        let (tx, rx) = mpsc::channel(capacity);
        let missed = Arc::new(AtomicU64::default());
        Ok((
            EventSender {
                tx,
                policy,
                missed: missed.clone(),
            },
            Self { rx, missed },
        ))
    }
    pub async fn recv(&mut self) -> Option<Event> {
        self.rx.recv().await
    }
    pub fn missed(&self) -> u64 {
        self.missed.load(Ordering::Relaxed)
    }
}
impl EventSender {
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
    pub async fn closed(&self) {
        self.tx.closed().await
    }
    pub async fn send(&self, event: Event) -> Result<(), Error> {
        if self.policy == OverflowPolicy::Wait {
            let _ = self.tx.send(event).await;
        } else if let Err(mpsc::error::TrySendError::Full(event)) = self.tx.try_send(event) {
            self.missed.fetch_add(1, Ordering::Relaxed);
            if self.policy == OverflowPolicy::Error
                || matches!(event, Event::PendingApproval { .. })
            {
                return Err(Error::Delivery("subscriber queue full".into()));
            }
        }
        Ok(())
    }
}
#[derive(Default)]
pub struct MemoryEventBus(Mutex<HashMap<String, Vec<EventSender>>>);
#[async_trait]
impl EventBus for MemoryEventBus {
    async fn publish(&self, id: &str, event: Event) -> Result<(), Error> {
        let subscribers = {
            let mut map = self.0.lock().await;
            let Some(subs) = map.get_mut(id) else {
                return Ok(());
            };
            subs.retain(|s| !s.is_closed());
            if subs.is_empty() {
                map.remove(id);
                return Ok(());
            }
            subs.clone()
        };
        let deliveries = subscribers.iter().map(|s| s.send(event.clone()));
        futures::future::join_all(deliveries)
            .await
            .into_iter()
            .collect()
    }
    async fn subscribe(
        &self,
        id: &str,
        capacity: usize,
        policy: OverflowPolicy,
    ) -> Result<Subscription, Error> {
        let (sender, sub) = Subscription::channel(capacity, policy)?;
        let mut map = self.0.lock().await;
        map.retain(|_, v| {
            v.retain(|s| !s.is_closed());
            !v.is_empty()
        });
        map.entry(id.into()).or_default().push(sender);
        Ok(sub)
    }
}
