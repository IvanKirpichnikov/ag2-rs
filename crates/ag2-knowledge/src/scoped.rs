use ag2_core::{Error, KnowledgeStore, normalize_knowledge_path};
use async_trait::async_trait;
use std::sync::Arc;

/// A virtual store rooted at one application-provided owner ID. Prefixing
/// applies to every operation, including the empty path and absolute keys.
#[derive(Clone)]
pub(crate) struct UserStore {
    inner: Arc<dyn KnowledgeStore>,
    root: String,
    writable: Option<String>,
}

impl UserStore {
    pub(crate) fn new(inner: Arc<dyn KnowledgeStore>, owner: &str) -> Result<Self, Error> {
        if owner.trim().is_empty()
            || matches!(owner, "." | "..")
            || owner.contains(['/', '\\', '\0'])
        {
            return Err(Error::Config("expected one non-empty owner ID".into()));
        }
        Ok(Self {
            inner,
            root: format!("/users/{owner}"),
            writable: None,
        })
    }
    pub(crate) fn restrict(&self, prefix: String) -> Self {
        Self {
            writable: Some(prefix),
            ..self.clone()
        }
    }

    fn key(&self, path: &str) -> Result<String, Error> {
        let path = normalize_knowledge_path(path)?;
        Ok(format!("{}{}", self.root, path.trim_end_matches('/')))
    }
    fn mutation(&self, path: &str) -> Result<String, Error> {
        let path = normalize_knowledge_path(path)?;
        // Model writes are restricted to descendants of the selected directory.
        if path == "/"
            || self.writable.as_ref().is_some_and(|prefix| {
                !path
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        {
            return Err(Error::Storage("outside knowledge write scope".into()));
        }
        self.key(&path)
    }
}

#[async_trait]
impl KnowledgeStore for UserStore {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        self.inner.get(&self.key(key)?).await
    }
    async fn put(&self, key: &str, value: &[u8]) -> Result<(), Error> {
        self.inner.put(&self.mutation(key)?, value).await
    }
    async fn delete(&self, key: &str) -> Result<(), Error> {
        self.inner.delete(&self.mutation(key)?).await
    }
    async fn append(&self, key: &str, value: &[u8]) -> Result<u64, Error> {
        self.inner.append(&self.mutation(key)?, value).await
    }
    async fn list(&self, prefix: &str) -> Result<Vec<String>, Error> {
        self.inner.list(&self.key(prefix)?).await
    }
    async fn read_range(&self, key: &str, start: u64, end: Option<u64>) -> Result<Vec<u8>, Error> {
        self.inner.read_range(&self.key(key)?, start, end).await
    }
    async fn exists(&self, key: &str) -> Result<bool, Error> {
        self.inner.exists(&self.key(key)?).await
    }
}
