//! SQLite knowledge storage using the AG2 1.4.5 entries table.
//! Clones serialize access to one connection. Independent handles synchronize
//! through SQLite's file locks. All blocking operations use Tokio's blocking pool.
#![forbid(unsafe_code)]
use ag2_core::{Error, KnowledgeStore, normalize_knowledge_path};
use async_trait::async_trait;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{sync::Mutex, task::spawn_blocking};

fn storage(error: impl std::fmt::Display) -> Error {
    Error::Storage(format!("sqlite: {error}"))
}

fn file(path: &str) -> Result<String, Error> {
    let path = normalize_knowledge_path(path)?;
    if path == "/" {
        return Err(Error::Storage("root is a directory".into()));
    }
    Ok(path)
}

fn subtree(path: &str) -> String {
    format!("{}/", path.trim_end_matches('/'))
}

struct Database {
    connection: Connection,
    version: i64,
}

fn version(connection: &Connection) -> Result<i64, Error> {
    connection
        .query_row("SELECT COALESCE(MAX(version), 0) FROM entries", [], |row| {
            row.get(0)
        })
        .map_err(storage)
}

#[derive(Clone)]
pub struct SqliteKnowledgeStore(Arc<Mutex<Database>>);
impl SqliteKnowledgeStore {
    /// Open an existing AG2 database or create one and any missing parent directories.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref().to_owned();
        if path.as_os_str().is_empty() {
            return Err(storage("empty database path"));
        }
        let database = spawn_blocking(move || {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).map_err(storage)?;
            }
            let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let connection = Connection::open_with_flags(path, flags).map_err(storage)?;
            connection
                .busy_timeout(Duration::from_secs(5))
                .map_err(storage)?;
            connection
                .execute_batch(
                    "PRAGMA trusted_schema = OFF;
                CREATE TABLE IF NOT EXISTS entries (
                    path TEXT PRIMARY KEY,
                    content BLOB NOT NULL,
                    version INTEGER NOT NULL DEFAULT 0
                );",
                )
                .map_err(storage)?;
            let version = version(&connection)?;
            Ok::<_, Error>(Database {
                connection,
                version,
            })
        })
        .await
        .map_err(storage)??;
        Ok(Self(Arc::new(Mutex::new(database))))
    }

    async fn run<T: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Database) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        // Acquire before spawning. Waiting clones do not occupy blocking threads.
        // A cancelled caller cannot release the guard halfway through a transaction.
        let mut db = self.0.clone().lock_owned().await;
        spawn_blocking(move || op(&mut db)).await.map_err(storage)?
    }

    async fn write(&self, key: &str, value: &[u8], append: bool) -> Result<u64, Error> {
        let key = file(key)?;
        let value = value.to_vec();
        self.run(move |db| {
            let tx = db
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage)?;
            // Read the file-wide high water mark and the offset only after
            // reserving the writer, including across independent connections.
            let next = db
                .version
                .max(version(&tx)?)
                .checked_add(1)
                .ok_or_else(|| storage("entry version exhausted"))?;
            let offset = if append {
                let offset = tx
                    .query_row(
                        "SELECT length(content) FROM entries WHERE path=?1",
                        [&key],
                        |r| r.get::<_, u32>(0),
                    )
                    .optional()
                    .map_err(storage)?
                    .unwrap_or(0);
                tx.execute(
                    "INSERT INTO entries(path,content,version) VALUES(?1,?2,?3)
                     ON CONFLICT(path) DO UPDATE SET
                     content=CAST(entries.content || excluded.content AS BLOB),
                     version=excluded.version",
                    params![key, value, next],
                )
                .map_err(storage)?;
                u64::from(offset)
            } else {
                tx.execute(
                    "INSERT OR REPLACE INTO entries(path,content,version) VALUES(?1,?2,?3)",
                    params![key, value, next],
                )
                .map_err(storage)?;
                0
            };
            tx.commit().map_err(storage)?;
            db.version = next;
            Ok(offset)
        })
        .await
    }

    /// The exact key and its descendants. Versions are change markers for the
    /// live entries, not a persistent sequence across database resets.
    pub async fn list_versions_under(&self, path: &str) -> Result<BTreeMap<String, i64>, Error> {
        let path = normalize_knowledge_path(path)?;
        self.run(move |db| {
            let mut query = db.connection.prepare(
                "SELECT path,version FROM entries WHERE path=?1 OR substr(path,1,length(?2))=?2"
            ).map_err(storage)?;
            query
                .query_map(params![path, subtree(&path)], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .map_err(storage)?
                .collect::<Result<_, _>>()
                .map_err(storage)
        })
        .await
    }
}

#[async_trait]
impl KnowledgeStore for SqliteKnowledgeStore {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        let path = normalize_knowledge_path(key)?;
        self.run(move |db| {
            db.connection
                .query_row("SELECT content FROM entries WHERE path=?1", [path], |r| {
                    r.get(0)
                })
                .optional()
                .map_err(storage)
        })
        .await
    }

    async fn put(&self, key: &str, value: &[u8]) -> Result<(), Error> {
        self.write(key, value, false).await.map(|_| ())
    }

    async fn append(&self, key: &str, value: &[u8]) -> Result<u64, Error> {
        self.write(key, value, true).await
    }

    async fn delete(&self, key: &str) -> Result<(), Error> {
        let path = normalize_knowledge_path(key)?;
        self.run(move |db| {
            let tx = db
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage)?;
            tx.execute(
                "DELETE FROM entries WHERE path=?1 OR substr(path,1,length(?2))=?2",
                params![path, subtree(&path)],
            )
            .map_err(storage)?;
            tx.commit().map_err(storage)
        })
        .await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, Error> {
        let base = subtree(&normalize_knowledge_path(prefix)?);
        self.run(move |db| {
            // LIKE folds ASCII and treats % and _ as wildcards. Compare literal
            // Unicode prefixes instead, as AG2 does.
            let mut query = db
                .connection
                .prepare("SELECT path FROM entries WHERE substr(path,1,length(?1))=?1")
                .map_err(storage)?;
            let mut names = BTreeSet::new();
            for row in query
                .query_map([&base], |r| r.get::<_, String>(0))
                .map_err(storage)?
            {
                let path = row.map_err(storage)?;
                if let Some(name) = path
                    .strip_prefix(&base)
                    .and_then(|s| s.split_inclusive('/').next())
                {
                    names.insert(name.to_owned());
                }
            }
            Ok(names.into_iter().collect())
        })
        .await
    }

    async fn read_range(&self, key: &str, start: u64, end: Option<u64>) -> Result<Vec<u8>, Error> {
        let path = normalize_knowledge_path(key)?;
        // SQLite limits a single BLOB to less than 2^31 bytes. Saturate
        // before converting from the storage API's unsigned offsets.
        let stop = end.unwrap_or(u64::MAX).min(i32::MAX as u64);
        if start >= stop {
            return Ok(vec![]);
        }
        self.run(move |db| {
            db.connection
                .query_row(
                    "SELECT coalesce(substr(content,?2,?3),X'') FROM entries WHERE path=?1",
                    params![path, (start + 1) as i64, (stop - start) as i64],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage)
                .map(Option::unwrap_or_default)
        })
        .await
    }

    async fn exists(&self, key: &str) -> Result<bool, Error> {
        let path = normalize_knowledge_path(key)?;
        if path == "/" {
            return Ok(true);
        }
        self.run(move |db| {
            db.connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM entries WHERE path=?1 OR substr(path,1,length(?2))=?2)",
                params![path, subtree(&path)], |r| r.get(0)
            ).map_err(storage)
        }).await
    }
}
