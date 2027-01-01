use std::collections::BTreeSet;

use ag2_core::{Error, KnowledgeStore, normalize_knowledge_path};
use async_trait::async_trait;
use redis::{AsyncCommands, Script, aio::ConnectionManager};

use crate::{RedisConnection, storage};

// Keep the Python store's versioned index consistent with file mutations, even
// when different processes write to the same file at the same time.
const WRITE: &str = r#"
local offset = 0
if ARGV[1] == "append" then
    offset = redis.call("APPEND", KEYS[1], ARGV[3]) - string.len(ARGV[3])
else
    redis.call("SET", KEYS[1], ARGV[3])
end
local version = redis.call("INCR", KEYS[3])
redis.call("ZADD", KEYS[2], version, ARGV[2])
return offset
"#;

const DELETE: &str = r#"
local paths = redis.call("ZRANGE", KEYS[1], 0, -1)
for _, path in ipairs(paths) do
    if path == ARGV[2] or string.sub(path, 1, string.len(ARGV[3])) == ARGV[3] then
        redis.call("DEL", ARGV[1] .. path)
        redis.call("ZREM", KEYS[1], path)
    end
end
return 1
"#;

/// Virtual paths stored as Redis strings under `ag2:knowledge:` by default.
/// The sorted set at `__index` records each file's latest write version.
#[derive(Clone)]
pub struct RedisKnowledgeStore {
    commands: ConnectionManager,
    prefix: String,
}

impl RedisKnowledgeStore {
    pub async fn connect(url: &str) -> Result<Self, Error> {
        Ok(Self::new(&RedisConnection::connect(url).await?))
    }

    pub fn new(connection: &RedisConnection) -> Self {
        Self {
            commands: connection.commands.clone(),
            prefix: "ag2:knowledge:".into(),
        }
    }

    pub fn with_prefix(mut self, prefix: &str) -> Self {
        self.prefix = format!("{}:", prefix.trim_end_matches(':'));
        self
    }

    fn key(&self, path: &str) -> String {
        format!("{}{path}", self.prefix)
    }

    async fn paths(&self) -> Result<Vec<String>, Error> {
        self.commands
            .clone()
            .zrange(self.key("__index"), 0, -1)
            .await
            .map_err(storage)
    }

    async fn write(&self, key: &str, value: &[u8], action: &str) -> Result<u64, Error> {
        let path = normalize_knowledge_path(key)?;
        if path == "/" {
            return Err(Error::Storage("root is a directory".into()));
        }
        Script::new(WRITE)
            .key(self.key(&path))
            .key(self.key("__index"))
            .key(self.key("__version_counter"))
            .arg(action)
            .arg(path)
            .arg(value)
            .invoke_async(&mut self.commands.clone())
            .await
            .map_err(storage)
    }
}

fn children(path: &str) -> String {
    format!("{}/", path.trim_end_matches('/'))
}

#[async_trait]
impl KnowledgeStore for RedisKnowledgeStore {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.commands
            .clone()
            .get(self.key(&normalize_knowledge_path(key)?))
            .await
            .map_err(storage)
    }

    async fn put(&self, key: &str, value: &[u8]) -> Result<(), Error> {
        self.write(key, value, "set").await.map(|_| ())
    }

    async fn append(&self, key: &str, value: &[u8]) -> Result<u64, Error> {
        self.write(key, value, "append").await
    }

    async fn read_range(&self, key: &str, start: u64, end: Option<u64>) -> Result<Vec<u8>, Error> {
        let key = self.key(&normalize_knowledge_path(key)?);
        if start >= end.unwrap_or(u64::MAX) || start > i64::MAX as u64 {
            return Ok(Vec::new());
        }
        // Redis includes the end byte. -1 means the last byte.
        let last = end.and_then(|n| i64::try_from(n - 1).ok()).unwrap_or(-1);
        redis::cmd("GETRANGE")
            .arg(key)
            .arg(start)
            .arg(last)
            .query_async(&mut self.commands.clone())
            .await
            .map_err(storage)
    }

    async fn delete(&self, key: &str) -> Result<(), Error> {
        let path = normalize_knowledge_path(key)?;
        Script::new(DELETE)
            .key(self.key("__index"))
            .arg(&self.prefix)
            .arg(&path)
            .arg(children(&path))
            .invoke_async::<u64>(&mut self.commands.clone())
            .await
            .map(|_| ())
            .map_err(storage)
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, Error> {
        let prefix = children(&normalize_knowledge_path(prefix)?);
        Ok(self
            .paths()
            .await?
            .iter()
            .filter_map(|path| path.strip_prefix(&prefix)?.split_inclusive('/').next())
            .map(str::to_owned)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect())
    }

    async fn exists(&self, key: &str) -> Result<bool, Error> {
        let path = normalize_knowledge_path(key)?;
        let prefix = children(&path);
        Ok(path == "/"
            || self
                .paths()
                .await?
                .iter()
                .any(|k| k == &path || k.starts_with(&prefix)))
    }
}
