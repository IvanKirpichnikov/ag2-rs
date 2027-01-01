//! The same byte-oriented contract for built-in knowledge stores.
use ag2::{Error, KnowledgeStore, MemoryKnowledgeStore};

async fn common(store: &dyn KnowledgeStore) -> Result<(), Error> {
    assert_eq!(store.get("missing").await?, None);
    assert_eq!(store.read_range("/missing", 0, None).await?, b"");
    store.put("doc/file", b"123").await?;
    assert_eq!(store.append("/doc//file", b"456").await?, 3);
    assert_eq!(store.get("doc/./file/").await?.unwrap(), b"123456");
    assert_eq!(store.read_range("doc/file", 1, Some(5)).await?, b"2345");
    assert_eq!(store.read_range("doc/file", 4, None).await?, b"56");
    assert_eq!(store.read_range("doc/file", 10, Some(2)).await?, b"");
    assert_eq!(store.read_range("doc/file", u64::MAX, None).await?, b"");
    assert!(store.exists("/doc").await?);
    assert!(store.exists("doc/file").await?);
    assert_eq!(store.append("/doc/text/one", "ёж".as_bytes()).await?, 0);
    assert_eq!(store.append("doc/text/one", b"!").await?, 4);
    assert_eq!(
        store.read_range("doc/text/one", 1, Some(4)).await?,
        &"ёж".as_bytes()[1..]
    );
    store.put("doc/text/two", &[0, 255, 1]).await?;
    assert_eq!(store.append("doc/text/two", &[0, 3]).await?, 3);
    assert_eq!(store.get("doc/text/two").await?.unwrap(), [0, 255, 1, 0, 3]);
    store.put("doc/file", b"").await?;
    assert_eq!(store.get("doc/file").await?, Some(vec![]));
    assert_eq!(store.list("/").await?, ["doc/"]);
    assert_eq!(store.list("doc").await?, ["file", "text/"]);
    for key in ["../escape", "/doc/../x", "a\\b", "x\0y"] {
        assert!(store.put(key, b"no").await.is_err());
        assert!(store.delete(key).await.is_err());
    }
    assert!(store.put("/", b"no").await.is_err());
    store.put("/docs", b"keep").await?;
    store.delete("/doc/").await?;
    assert!(!store.exists("doc").await?);
    assert_eq!(store.get("doc/file").await?, None);
    assert_eq!(store.get("docs").await?.unwrap(), b"keep");
    store.delete("/").await?;
    assert!(store.list("/").await?.is_empty());
    Ok(())
}
#[tokio::test]
async fn memory() -> Result<(), Error> {
    common(&MemoryKnowledgeStore::default()).await
}

#[cfg(feature = "fs")]
#[tokio::test]
async fn filesystem() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    common(&ag2::storage::FsKnowledgeStore::new(dir.path())).await
}
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let store = ag2::storage::SqliteKnowledgeStore::open(dir.path().join("knowledge.db")).await?;
    common(&store).await
}
