//! Portable AG2 event logs backed by any knowledge store.
#![forbid(unsafe_code)]
use ag2_core::{Error, Event};
pub use ag2_core::{KnowledgeStore, MemoryKnowledgeStore};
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
/// Read valid JSONL records, skipping malformed lines like the Python log reader.
pub fn decode(bytes: &[u8]) -> Vec<Event> {
    bytes
        .split(|&v| v == b'\n')
        .filter_map(|line| {
            let mut record: Value = serde_json::from_slice(line).ok()?;
            let kind = record["type"].as_str()?.to_owned();
            let data = record.get_mut("data")?;
            data.as_object_mut()?
                .insert("__event__".into(), kind.into());
            Event::try_from(data.take()).ok()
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
        let mut files = self.segments(id).await?;
        files.push((0, format!("{id}.jsonl")));
        let mut events = vec![];
        for (_, file) in files {
            if let Some(data) = self.store.get(&format!("/log/{file}")).await? {
                events.extend(decode(&data));
            }
        }
        Ok(events)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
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
