use async_trait::async_trait;
use std::{collections::BTreeMap, path::PathBuf};
use tokio::{fs, io::AsyncWriteExt, sync::Mutex};
use uuid::Uuid;

use crate::{Envelope, NetworkError, Result};

/// Per-channel write-ahead log. Commit a whole batch atomically, rejecting
/// a stale expected length with [NetworkError::Conflict].
#[async_trait]
pub trait Wal: Send + Sync {
    async fn channels(&self) -> Result<Vec<Uuid>>;
    async fn read(&self, id: Uuid) -> Result<Vec<Envelope>>;
    async fn append(&self, id: Uuid, expected: usize, batch: &[Envelope]) -> Result<()>;
}

fn check(id: Uuid, expected: usize, batch: &[Envelope]) -> Result<()> {
    if batch.is_empty()
        || batch
            .iter()
            .enumerate()
            .any(|(i, e)| e.channel_id != id || Some(e.sequence) != expected.checked_add(i))
    {
        return Err(NetworkError::Log("invalid channel or log sequence".into()));
    }
    Ok(())
}

#[derive(Default)]
pub struct MemoryWal(Mutex<BTreeMap<Uuid, Vec<Envelope>>>);

#[async_trait]
impl Wal for MemoryWal {
    async fn channels(&self) -> Result<Vec<Uuid>> {
        Ok(self.0.lock().await.keys().copied().collect())
    }

    async fn read(&self, id: Uuid) -> Result<Vec<Envelope>> {
        self.0
            .lock()
            .await
            .get(&id)
            .cloned()
            .ok_or_else(|| NetworkError::NotFound(id.to_string()))
    }

    async fn append(&self, id: Uuid, expected: usize, batch: &[Envelope]) -> Result<()> {
        check(id, expected, batch)?;
        let mut logs = self.0.lock().await;
        if logs.get(&id).map_or(0, Vec::len) != expected {
            return Err(NetworkError::Conflict);
        }
        logs.entry(id).or_default().extend_from_slice(batch);
        Ok(())
    }
}

/// A directory of immutable JSON batches. Publishing via a hard link makes a
/// complete batch visible at once and prevents concurrent writers overwriting
/// a committed revision. Requires a local filesystem supporting hard links.
pub struct FileWal {
    root: PathBuf,
}

impl FileWal {
    pub async fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root).await?;
        Ok(Self { root })
    }

    async fn files(&self, id: Uuid) -> Result<Vec<PathBuf>> {
        let mut entries = fs::read_dir(self.root.join(id.to_string())).await?;
        let mut paths = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                paths.push(path);
            }
        }
        paths.sort_unstable();
        Ok(paths)
    }
}

#[async_trait]
impl Wal for FileWal {
    async fn channels(&self) -> Result<Vec<Uuid>> {
        let mut entries = fs::read_dir(&self.root).await?;
        let mut ids = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if let Ok(id) = Uuid::parse_str(&entry.file_name().to_string_lossy())
                && !self.files(id).await?.is_empty()
            {
                ids.push(id);
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    async fn read(&self, id: Uuid) -> Result<Vec<Envelope>> {
        let mut log = vec![];
        for path in self.files(id).await? {
            let batch: Vec<Envelope> = serde_json::from_slice(&fs::read(path).await?)?;
            check(id, log.len(), &batch)?;
            log.extend(batch);
        }
        Ok(log)
    }

    async fn append(&self, id: Uuid, expected: usize, batch: &[Envelope]) -> Result<()> {
        check(id, expected, batch)?;
        let dir = self.root.join(id.to_string());
        fs::create_dir_all(&dir).await?;
        let length = match self.files(id).await?.pop() {
            Some(path) => {
                let previous: Vec<Envelope> = serde_json::from_slice(&fs::read(path).await?)?;
                previous
                    .last()
                    .and_then(|e| e.sequence.checked_add(1))
                    .ok_or_else(|| NetworkError::Log("invalid previous batch".into()))?
            }
            None => 0,
        };
        if length != expected {
            return Err(NetworkError::Conflict);
        }
        let temp = dir.join(format!("{}.tmp", Uuid::new_v4()));
        let target = dir.join(format!("{expected:020}.json"));
        let mut file = fs::File::create_new(&temp).await?;
        let result = async {
            file.write_all(&serde_json::to_vec(batch)?).await?;
            file.flush().await?;
            file.sync_all().await?;
            match fs::hard_link(&temp, target).await {
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    Err(NetworkError::Conflict)
                }
                result => Ok(result?),
            }
        }
        .await;
        let _ = fs::remove_file(temp).await;
        result
    }
}
