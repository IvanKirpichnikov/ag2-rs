//! Content-based polling works across processes and every KnowledgeStore.
use ag2_core::{Error, KnowledgeStore, normalize_knowledge_path};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

type Snapshot = BTreeMap<String, [u8; 32]>;

/// Changes are relative to the owner. Polling coalesces intermediate changes
/// and never publishes stored bytes. No worker runs while nobody is listening.
pub struct ChangeSubscription {
    store: Arc<dyn KnowledgeStore>,
    prefix: String,
    previous: Snapshot,
    interval: Duration,
    closed: bool,
}

impl ChangeSubscription {
    pub(crate) async fn new(
        store: Arc<dyn KnowledgeStore>,
        path: &str,
        interval: Duration,
    ) -> Result<Self, Error> {
        if interval.is_zero() {
            return Err(Error::Config("polling requires a positive interval".into()));
        }
        let mut subscription = Self {
            store,
            prefix: normalize_knowledge_path(path)?,
            previous: Snapshot::new(),
            interval,
            closed: false,
        };
        subscription.previous = subscription.snapshot().await?;
        Ok(subscription)
    }
    async fn snapshot(&self) -> Result<Snapshot, Error> {
        // List the parent first so the same path can refer to a file, a
        // directory, or both on key-value backends.
        let (parent, name) = self.prefix.rsplit_once('/').unwrap();
        let mut directories = vec![(parent.to_owned(), Some(name))];
        let mut files = Snapshot::new();
        while let Some((directory, filter)) = directories.pop() {
            for entry in self.store.list(&directory).await? {
                let name = entry.strip_suffix('/').unwrap_or(&entry);
                if filter.is_some_and(|f| !f.is_empty() && f != name) {
                    continue;
                }
                if matches!(name, "" | "." | "..") || name.contains('/') {
                    return Err(Error::Storage("invalid knowledge listing".into()));
                }
                let path = format!("{directory}/{name}");
                if entry.ends_with('/') {
                    directories.push((path, None));
                } else if let Some(value) = self.store.get(&path).await? {
                    files.insert(path, Sha256::digest(value).into());
                }
            }
        }
        Ok(files)
    }
    /// Return added, changed or removed keys since the previous successful poll.
    pub async fn poll(&mut self) -> Result<Vec<String>, Error> {
        if self.closed {
            return Ok(vec![]);
        }
        let next = self.snapshot().await?;
        let changes = self
            .previous
            .keys()
            .chain(next.keys())
            .filter(|key| self.previous.get(*key) != next.get(*key))
            .cloned()
            .collect::<BTreeSet<_>>();
        self.previous = next;
        Ok(changes.into_iter().collect())
    }

    /// Wait until a non-empty change set is available. Drop the future to
    /// cancel the wait. Closed subscriptions return None immediately.
    pub async fn changed(&mut self) -> Result<Option<Vec<String>>, Error> {
        if self.closed {
            return Ok(None);
        }
        loop {
            tokio::time::sleep(self.interval).await;
            let changes = self.poll().await?;
            if !changes.is_empty() {
                return Ok(Some(changes));
            }
        }
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.previous.clear();
    }
}
