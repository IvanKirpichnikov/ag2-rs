//! Scoped memory, aggregation and portable AG2 event logs.
#![forbid(unsafe_code)]
mod aggregate;
mod changes;
mod memory;
mod scoped;
use ag2_core::{Error, Event};
pub use ag2_core::{KnowledgeStore, MemoryKnowledgeStore};
pub use aggregate::*;
pub use changes::ChangeSubscription;
pub use memory::*;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Clone)]
pub struct EventLogWriter {
    store: Arc<dyn KnowledgeStore>,
    lock: Arc<tokio::sync::Mutex<()>>,
}
fn check_id(id: &str) -> Result<(), Error> {
    if id.is_empty() || id.contains(['/', '\\', '\0']) || id.contains(".dropped-") {
        return Err(Error::Storage("invalid stream id".into()));
    }
    Ok(())
}
pub fn encode(events: &[Event]) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    for event in events {
        let mut data = Value::from(event.clone());
        let kind = data
            .as_object_mut()
            .and_then(|v| v.remove("__event__"))
            .ok_or_else(|| Error::Storage("event missing tag".into()))?;
        if !bytes.is_empty() {
            bytes.push(b'\n');
        }
        serde_json::to_writer(&mut bytes, &json!({"type":kind,"data":data}))?;
    }
    Ok(bytes)
}
fn decode_line(line: &[u8]) -> Option<Event> {
    let mut record: Value = serde_json::from_slice(line).ok()?;
    let kind = record["type"].as_str()?.to_owned();
    let data = record.get_mut("data")?;
    if kind.is_empty()
        || data
            .as_object_mut()?
            .insert("__event__".into(), kind.into())
            .is_some()
    {
        return None;
    }
    Event::try_from(data.take()).ok()
}

/// Read valid JSONL records, skipping malformed lines like the Python log reader.
pub fn decode(bytes: &[u8]) -> Vec<Event> {
    bytes
        .split(|&v| v == b'\n')
        .filter_map(decode_line)
        .collect()
}

/// Decode a migration source without silently losing a completed action.
/// Use [ag2_core::Replay::inspect] to check the event sequence afterwards.
pub fn decode_checked(bytes: &[u8]) -> Result<Vec<Event>, Error> {
    if bytes.is_empty() {
        return Ok(vec![]);
    }
    bytes
        .strip_suffix(b"\n")
        .unwrap_or(bytes)
        .split(|&v| v == b'\n')
        .enumerate()
        .map(|(i, line)| {
            decode_line(line).ok_or_else(|| {
                Error::Storage(format!("invalid event log record at line {}", i + 1))
            })
        })
        .collect()
}
impl EventLogWriter {
    pub fn new(store: Arc<dyn KnowledgeStore>) -> Self {
        Self {
            store,
            lock: Default::default(),
        }
    }
    async fn segments(&self, id: &str) -> Result<Vec<(u64, String)>, Error> {
        check_id(id)?;
        let prefix = format!("{id}.dropped-");
        let mut segments = self
            .store
            .list("/log/")
            .await?
            .into_iter()
            .filter_map(|name| {
                let n = name
                    .strip_prefix(&prefix)?
                    .strip_suffix(".jsonl")?
                    .parse()
                    .ok()?;
                Some((n, name))
            })
            .collect::<Vec<_>>();
        segments.sort();
        Ok(segments)
    }
    pub async fn persist(&self, id: &str, events: &[Event]) -> Result<(), Error> {
        check_id(id)?;
        self.store
            .put(&format!("/log/{id}.jsonl"), &encode(events)?)
            .await
    }
    pub async fn persist_dropped(&self, id: &str, events: &[Event]) -> Result<(), Error> {
        let _guard = self.lock.lock().await;
        let n = self
            .segments(id)
            .await?
            .last()
            .map_or(0, |s| s.0)
            .checked_add(1)
            .ok_or_else(|| Error::Storage("segment number exhausted".into()))?;
        self.store
            .put(&format!("/log/{id}.dropped-{n}.jsonl"), &encode(events)?)
            .await
    }
    pub async fn load(&self, id: &str) -> Result<Vec<Event>, Error> {
        self.read(id, false).await
    }
    /// Require every line in every segment to be readable.
    pub async fn load_checked(&self, id: &str) -> Result<Vec<Event>, Error> {
        self.read(id, true).await
    }
    async fn read(&self, id: &str, strict: bool) -> Result<Vec<Event>, Error> {
        let mut files = self.segments(id).await?;
        files.push((0, format!("{id}.jsonl")));
        let mut events = vec![];
        for (_, file) in files {
            if let Some(data) = self.store.get(&format!("/log/{file}")).await? {
                if strict {
                    events.extend(decode_checked(&data)?);
                } else {
                    events.extend(decode(&data));
                }
            } else if strict {
                return Err(Error::Storage("missing event log segment".into()));
            }
        }
        Ok(events)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn checked_log_does_not_skip_damaged_segments() {
        let store = Arc::new(MemoryKnowledgeStore::default());
        let log = EventLogWriter::new(store.clone());
        let event = Event::request("copy");
        log.persist("x", std::slice::from_ref(&event))
            .await
            .unwrap();
        assert_eq!(log.load_checked("x").await.unwrap(), vec![event.clone()]);
        let mut bytes = encode(std::slice::from_ref(&event)).unwrap();
        bytes.extend_from_slice(b"\n");
        assert_eq!(decode_checked(&bytes).unwrap(), vec![event.clone()]);
        bytes.extend_from_slice(b"broken private data");
        store.put("/log/x.dropped-1.jsonl", &bytes).await.unwrap();
        let err = log.load_checked("x").await.unwrap_err().to_string();
        assert!(err.contains("line 2") && !err.contains("private"));
        assert_eq!(log.load("x").await.unwrap(), vec![event.clone(), event]);
        assert_eq!(
            store.get("/log/x.dropped-1.jsonl").await.unwrap(),
            Some(bytes)
        );
    }
    #[tokio::test]
    async fn compaction_segments_are_numeric_and_preserve_extensions() {
        let store = Arc::new(MemoryKnowledgeStore::default());
        let log = EventLogWriter::new(store.clone());
        let first = Event::request("before");
        let unknown = Event::Unknown(json!({"__event__":"example.Future","rank":7}));
        store
            .put(
                "/log/a.dropped-9.jsonl",
                &encode(std::slice::from_ref(&first)).unwrap(),
            )
            .await
            .unwrap();
        log.persist_dropped("a", std::slice::from_ref(&unknown))
            .await
            .unwrap();
        log.persist("a", &[Event::TextDelta("done".into())])
            .await
            .unwrap();
        assert_eq!(
            log.load("a").await.unwrap(),
            vec![first, unknown, Event::TextDelta("done".into())]
        );
        assert!(log.load("../other").await.is_err());
    }
}
