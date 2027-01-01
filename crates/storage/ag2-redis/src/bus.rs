use std::{collections::HashMap, sync::Arc};

use ag2_core::{Error, Event, EventBus, EventSender, OverflowPolicy, Subscription};
use async_trait::async_trait;
use futures::{StreamExt, future::join_all};
use redis::AsyncCommands;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{RedisConnection, STREAM_PREFIX, storage};

const SEPARATOR: u8 = 0x1e;
type Listeners = Arc<Mutex<HashMap<Uuid, (String, EventSender)>>>;

/// Live, at-most-once Pub/Sub delivery. The publisher can observe local queue
/// errors. For remote subscriptions, a fatal overflow or disconnected Redis
/// listener closes the subscription after queued events have been drained.
#[derive(Clone)]
pub struct RedisEventBus {
    connection: RedisConnection,
    prefix: String,
    origin: String,
    listeners: Listeners,
}

impl RedisEventBus {
    pub async fn connect(url: &str) -> Result<Self, Error> {
        Ok(Self::new(&RedisConnection::connect(url).await?))
    }

    pub fn new(connection: &RedisConnection) -> Self {
        Self {
            connection: connection.clone(),
            prefix: STREAM_PREFIX.into(),
            origin: Uuid::new_v4().to_string(),
            listeners: Listeners::default(),
        }
    }

    pub fn with_prefix(mut self, prefix: &str) -> Self {
        self.prefix = prefix.trim_end_matches(':').into();
        self
    }

    fn channel(&self, id: &str) -> String {
        format!("{}:pubsub:{id}", self.prefix)
    }
}

// AG2 frames Pub/Sub messages as <instance UUID><RS><JSON>. An untagged
// JSON payload is also accepted. This listener's own events are sent locally.
fn remote_event(raw: &[u8], origin: &str) -> Option<Event> {
    let payload = match raw.iter().position(|b| *b == SEPARATOR) {
        Some(i) if &raw[..i] == origin.as_bytes() => return None,
        Some(i) => &raw[i + 1..],
        None => raw,
    };
    serde_json::from_slice(payload).ok()
}

#[async_trait]
impl EventBus for RedisEventBus {
    async fn publish(&self, id: &str, event: Event) -> Result<(), Error> {
        let channel = self.channel(id);
        let mut frame = self.origin.as_bytes().to_vec();
        frame.push(SEPARATOR);
        serde_json::to_writer(&mut frame, &event).map_err(storage)?;
        let subscribers: Vec<_> = self
            .listeners
            .lock()
            .await
            .values()
            .filter(|(name, _)| name == &channel)
            .map(|(_, sender)| sender.clone())
            .collect();

        let _: usize = self
            .connection
            .commands
            .clone()
            .publish(channel, frame)
            .await
            .map_err(storage)?;
        join_all(subscribers.iter().map(|sender| sender.send(event.clone())))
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
        let (sender, receiver) = Subscription::channel(capacity, policy)?;
        let channel = self.channel(id);
        let mut pubsub = self
            .connection
            .client
            .get_async_pubsub()
            .await
            .map_err(storage)?;
        // Wait for Redis to acknowledge SUBSCRIBE before exposing the receiver.
        pubsub.subscribe(&channel).await.map_err(storage)?;
        let token = Uuid::new_v4();
        let listeners = self.listeners.clone();
        listeners
            .lock()
            .await
            .insert(token, (channel, sender.clone()));
        let origin = self.origin.clone();
        tokio::spawn(async move {
            let mut messages = pubsub.on_message();
            loop {
                tokio::select! {
                    _ = sender.closed() => break,
                    message = messages.next() => {
                        let Some(message) = message else { break };
                        if let Some(event) = remote_event(message.get_payload_bytes(), &origin)
                            && sender.send(event).await.is_err()
                        {
                            break;
                        }
                    }
                }
            }
            listeners.lock().await.remove(&token);
        });
        Ok(receiver)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_origin_tags_and_ignore_malformed_frames() {
        let json = r#"{"__event__":"ag2.events.types.ModelMessageChunk","content":"hello"}"#;
        let tagged = format!("source\x1e{json}");
        let event = Some(Event::TextDelta("hello".into()));
        assert_eq!(remote_event(tagged.as_bytes(), "source"), None);
        assert_eq!(remote_event(tagged.as_bytes(), "receiver"), event);
        assert_eq!(remote_event(json.as_bytes(), "receiver"), event);
        assert_eq!(remote_event(b"other\x1einvalid", "receiver"), None);
        assert_eq!(remote_event(b"[]", "receiver"), None);
    }
}
