//! Single-node Redis storage compatible with the AG2 JSON and Pub/Sub wire
//! formats. Persistence and live delivery are separate, so each event is
//! persisted once, regardless of the number of listeners.
#![forbid(unsafe_code)]

use ag2_core::{Error, Event, History};
use async_trait::async_trait;
use redis::{AsyncCommands, Client, aio::ConnectionManager};

mod bus;
mod knowledge;
pub use bus::RedisEventBus;
pub use knowledge::RedisKnowledgeStore;

const STREAM_PREFIX: &str = "ag2:stream";

fn storage(err: impl std::fmt::Display) -> Error {
    Error::Storage(err.to_string())
}

/// A shared, multiplexed connection for history, knowledge and publishing.
/// Each live subscription opens a dedicated Pub/Sub connection.
#[derive(Clone)]
pub struct RedisConnection {
    client: Client,
    commands: ConnectionManager,
}

impl RedisConnection {
    pub async fn connect(url: &str) -> Result<Self, Error> {
        let client = Client::open(url).map_err(storage)?;
        let commands = client.get_connection_manager().await.map_err(storage)?;
        Ok(Self { client, commands })
    }
}

/// One Redis list of serialized JSON records per stream.
#[derive(Clone)]
pub struct RedisHistory {
    commands: ConnectionManager,
    prefix: String,
}

impl RedisHistory {
    pub async fn connect(url: &str) -> Result<Self, Error> {
        Ok(Self::new(&RedisConnection::connect(url).await?))
    }

    pub fn new(connection: &RedisConnection) -> Self {
        Self {
            commands: connection.commands.clone(),
            prefix: STREAM_PREFIX.into(),
        }
    }

    pub fn with_prefix(mut self, prefix: &str) -> Self {
        self.prefix = prefix.trim_end_matches(':').into();
        self
    }

    fn key(&self, id: &str) -> String {
        format!("{}:{id}", self.prefix)
    }
}

fn encode(events: &[Event]) -> Result<Vec<Vec<u8>>, Error> {
    events
        .iter()
        .map(|event| serde_json::to_vec(event).map_err(storage))
        .collect()
}

#[async_trait]
impl History for RedisHistory {
    async fn load(&self, id: &str) -> Result<Vec<Event>, Error> {
        let raw: Vec<Vec<u8>> = self
            .commands
            .clone()
            .lrange(self.key(id), 0, -1)
            .await
            .map_err(storage)?;
        raw.iter()
            .map(|record| serde_json::from_slice(record).map_err(storage))
            .collect()
    }

    async fn append(&self, id: &str, events: &[Event]) -> Result<(), Error> {
        if !events.is_empty() {
            let _: usize = self
                .commands
                .clone()
                .rpush(self.key(id), encode(events)?)
                .await
                .map_err(storage)?;
        }
        Ok(())
    }

    async fn replace(&self, id: &str, events: &[Event]) -> Result<(), Error> {
        let key = self.key(id);
        let mut pipeline = redis::pipe();
        pipeline.atomic().del(&key).ignore();
        if !events.is_empty() {
            pipeline.rpush(key, encode(events)?).ignore();
        }
        pipeline
            .query_async(&mut self.commands.clone())
            .await
            .map_err(storage)
    }

    async fn consume_approval(&self, pending: &ag2_core::PendingApproval) -> Result<bool, Error> {
        redis::Script::new(
            "if redis.call('LINDEX', KEYS[1], -1) ~= ARGV[1] then return 0 end
             redis.call('RPOP', KEYS[1])
             return 1",
        )
        .key(self.key(&pending.conversation_id))
        .arg(serde_json::to_vec(&pending.event()).map_err(storage)?)
        .invoke_async(&mut self.commands.clone())
        .await
        .map_err(storage)
    }
}
