use ag2_core::{Error, KnowledgeStore};
use ag2_sqlite::SqliteKnowledgeStore;
use rusqlite::Connection;
use std::{collections::BTreeSet, sync::Arc};
use tokio::{sync::Barrier, task::JoinSet};

#[tokio::test]
async fn independent_writers_return_their_actual_byte_positions() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/knowledge.db");
    let start = Arc::new(Barrier::new(4));
    let mut tasks = JoinSet::new();
    for writer in 0..4 {
        let start = start.clone();
        let db = SqliteKnowledgeStore::open(&path).await?;
        tasks.spawn(async move {
            start.wait().await;
            let mut offsets = Vec::new();
            for index in 0..10 {
                let item = [writer, index, 0, 0xff];
                let offset = db.append("/log", &item).await?;
                db.put(&format!("records/{writer}/{index}"), &item).await?;
                offsets.push((offset, item));
            }
            Ok::<_, Error>(offsets)
        });
    }
    let mut offsets = Vec::new();
    while let Some(task) = tasks.join_next().await {
        offsets.extend(task.unwrap()?);
    }
    offsets.sort_unstable();
    let db = SqliteKnowledgeStore::open(&path).await?;
    let log = db.get("/log").await?.unwrap();
    assert_eq!(log.len(), 160);
    for ((offset, item), (index, bytes)) in offsets
        .into_iter()
        .zip(log.as_chunks::<4>().0.iter().enumerate())
    {
        assert_eq!(offset, (index * 4) as u64);
        assert_eq!(*bytes, item);
        assert_eq!(
            db.get(&format!("records/{}/{}", item[0], item[1]))
                .await?
                .unwrap(),
            item
        );
    }
    let versions = db.list_versions_under("/").await?;
    assert_eq!(versions.len(), 41);
    assert_eq!(versions.values().collect::<BTreeSet<_>>().len(), 41);
    assert_eq!(versions.values().max(), Some(&80));
    db.put("/log", b"after restart").await?;
    assert_eq!(db.list_versions_under("/log").await?["/log"], 81);
    Ok(())
}

#[tokio::test]
async fn rollback_undoes_partial_append_and_subtree_delete() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rollback.db");
    let db = SqliteKnowledgeStore::open(&path).await?;
    db.put("doc/file", b"old").await?;
    db.put("doc/other", b"more").await?;
    let versions = db.list_versions_under("/").await?;
    let injector = Connection::open(&path).unwrap();
    // FAIL preserves earlier statement effects unless the transaction rolls back.
    injector
        .execute_batch(
            "
        CREATE TRIGGER reject_update AFTER UPDATE ON entries BEGIN
            INSERT INTO entries VALUES('/side-effect', X'01', 48);
            SELECT RAISE(FAIL, 'injected update error');
        END;
        CREATE TRIGGER reject_delete AFTER DELETE ON entries BEGIN
            SELECT RAISE(FAIL, 'injected delete error');
        END;
    ",
        )
        .unwrap();
    assert!(
        matches!(db.append("doc/file", b"new").await, Err(Error::Storage(s)) if s.contains("injected update"))
    );
    assert!(
        matches!(db.delete("doc").await, Err(Error::Storage(s)) if s.contains("injected delete"))
    );
    let witness = SqliteKnowledgeStore::open(&path).await?;
    assert_eq!(witness.list_versions_under("/").await?, versions);
    assert_eq!(witness.get("/doc/file").await?.unwrap(), b"old");
    injector
        .execute_batch("DROP TRIGGER reject_update; DROP TRIGGER reject_delete;")
        .unwrap();
    assert_eq!(db.append("doc/file", b"new").await?, 3);
    assert_eq!(witness.get("doc/file").await?.unwrap(), b"oldnew");
    assert_eq!(witness.list_versions_under("/doc").await?["/doc/file"], 3);
    Ok(())
}

#[tokio::test]
async fn prefixes_are_literal_case_sensitive_and_unicode_aware() -> Result<(), Error> {
    let db = SqliteKnowledgeStore::open(":memory:").await?;
    for path in [
        "A%_ёж/📚",
        "A%_ёж",
        "A%_ёж/x/y",
        "a%_ёж/z",
        "AaXёж/s",
        "A%_ёж2",
    ] {
        db.put(path, b"x").await?;
    }
    assert_eq!(db.list("A%_ёж").await?, ["x/", "📚"]);
    assert_eq!(db.list_versions_under("A%_ёж").await?.len(), 3);
    db.clone().delete("A%_ёж").await?;
    assert!(!db.exists("A%_ёж").await?);
    assert_eq!(db.list("/").await?, ["A%_ёж2", "AaXёж/", "a%_ёж/"]);
    Ok(())
}

#[tokio::test]
async fn version_overflow_preserves_data() -> Result<(), Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("overflow.db");
    let db = SqliteKnowledgeStore::open(&path).await?;
    db.put("last", b"previous").await?;
    Connection::open(&path)
        .unwrap()
        .execute("UPDATE entries SET version=?1", [i64::MAX])
        .unwrap();
    assert!(matches!(
        db.put("last", b"overflow").await,
        Err(Error::Storage(_))
    ));
    assert_eq!(db.get("last").await?.unwrap(), b"previous");
    Ok(())
}
