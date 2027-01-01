use std::fs;

use ag2_core::{Error, Event, History, KnowledgeStore};
use ag2_fs::{FsHistory, FsKnowledgeStore};
use tempfile::tempdir;
use tokio::task::JoinSet;

fn delta(s: &str) -> Event {
    Event::TextDelta(s.into())
}

#[tokio::test]
async fn history_preserves_occurrences_and_opaque_ids_on_reopen() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("history");
    let history = FsHistory::new(&root);
    let id = format!("../untrusted/{}", "🦀".repeat(90));
    let events = [delta("first\n"), delta("first\n"), delta("last")];
    assert!(history.load(&id).await.unwrap().is_empty());
    history.append(&id, &events[..2]).await.unwrap();
    history.append(&id, &events[2..]).await.unwrap();
    history.append(&id, &[]).await.unwrap();
    history
        .append("other", &[delta("independent")])
        .await
        .unwrap();
    assert!(!dir.path().join("untrusted").exists());

    let reopened = FsHistory::new(root);
    assert_eq!(reopened.load(&id).await.unwrap(), events);
    reopened.replace(&id, &events[1..]).await.unwrap();
    assert_eq!(history.load(&id).await.unwrap(), events[1..]);
    reopened.replace(&id, &[]).await.unwrap();
    assert!(history.load(&id).await.unwrap().is_empty());
    assert_eq!(history.load("other").await.unwrap(), [delta("independent")]);
}

#[tokio::test]
async fn malformed_history_and_invalid_root_surface_as_errors() {
    let dir = tempdir().unwrap();
    let history = FsHistory::new(dir.path());
    history.append("id", &[delta("original")]).await.unwrap();
    let file = fs::read_dir(dir.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(&file, "{invalid").unwrap();
    assert!(matches!(history.load("id").await, Err(Error::Storage(_))));
    assert!(matches!(
        FsKnowledgeStore::new(&file).put("key", b"value").await,
        Err(Error::Storage(_))
    ));
    assert_eq!(fs::read(file).unwrap(), b"{invalid");
}

#[tokio::test]
async fn virtual_paths_persist_and_list_immediate_children() {
    let dir = tempdir().unwrap();
    let store = FsKnowledgeStore::new(dir.path());
    assert_eq!(store.get("missing").await.unwrap(), None);
    assert_eq!(store.read_range("missing", 0, None).await.unwrap(), b"");
    store.put("a//b/./file", b"first").await.unwrap();
    store.put("/a/b/file", b"\x00\xff\r\n").await.unwrap();
    store.put("ab", b"keep").await.unwrap();
    store.put("a/c", b"other").await.unwrap();
    assert_eq!(
        fs::read(dir.path().join("a/b/file")).unwrap(),
        b"\x00\xff\r\n"
    );

    let reopened = FsKnowledgeStore::new(dir.path());
    assert_eq!(
        reopened.get("/a/b/file/").await.unwrap().unwrap(),
        b"\x00\xff\r\n"
    );
    assert_eq!(reopened.get("a").await.unwrap(), None);
    assert_eq!(reopened.list("/").await.unwrap(), ["a/", "ab"]);
    assert_eq!(reopened.list("a/").await.unwrap(), ["b/", "c"]);
    assert!(reopened.exists("a/b").await.unwrap());
    assert!(reopened.list("missing").await.unwrap().is_empty());
    reopened.delete("/a/b/file").await.unwrap();
    assert!(!store.exists("a/b").await.unwrap());
    reopened.delete("/a").await.unwrap();
    reopened.delete("/a").await.unwrap();
    assert_eq!(store.list("").await.unwrap(), ["ab"]);
    store.delete("/").await.unwrap();
    assert!(store.exists("/").await.unwrap());
    assert!(store.list("/").await.unwrap().is_empty());
}

#[tokio::test]
async fn independent_writers_do_not_lose_or_interleave_appends() {
    let dir = tempdir().unwrap();
    let mut tasks = JoinSet::new();
    for i in 0..24 {
        let store = FsKnowledgeStore::new(dir.path().join("knowledge"));
        let history = FsHistory::new(dir.path().join("history"));
        tasks.spawn(async move {
            let item = delta(&i.to_string());
            history.append("id", &[item.clone(), item]).await.unwrap();
            let offset = store.append("log", &[i, i]).await.unwrap();
            (offset, i)
        });
    }
    let store = FsKnowledgeStore::new(dir.path().join("knowledge"));
    while let Some(task) = tasks.join_next().await {
        let (offset, i) = task.unwrap();
        assert_eq!(
            store
                .read_range("log", offset, Some(offset + 2))
                .await
                .unwrap(),
            [i, i]
        );
    }
    assert_eq!(store.read_range("log", 0, None).await.unwrap().len(), 48);
    assert_eq!(store.read_range("log", u64::MAX, None).await.unwrap(), b"");
    assert_eq!(store.read_range("log", 3, Some(1)).await.unwrap(), b"");
    let events = FsHistory::new(dir.path().join("history"))
        .load("id")
        .await
        .unwrap();
    assert_eq!(events.len(), 48);
    assert!(events.as_chunks::<2>().0.iter().all(|[a, b]| a == b));
}

#[tokio::test]
async fn rejects_invalid_and_escaping_paths() {
    let dir = tempdir().unwrap();
    let store = FsKnowledgeStore::new(dir.path().join("store"));
    store.put("sentinel", b"allowed").await.unwrap();
    for key in ["../other", "x/../../other", "a\\b", "x\0y", "/"] {
        assert!(store.put(key, b"invalid").await.is_err());
        assert!(store.append(key, b"invalid").await.is_err());
    }
    #[cfg(unix)]
    {
        fs::write(dir.path().join("outside"), "unchanged").unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("store/link")).unwrap();
        assert!(store.get("link/outside").await.is_err());
        assert!(store.put("link/outside", b"invalid").await.is_err());
        assert!(store.append("link/outside", b"invalid").await.is_err());
        assert!(store.delete("link/outside").await.is_err());
        fs::hard_link(dir.path().join("outside"), dir.path().join("store/hard")).unwrap();
        assert!(store.append("hard", b"invalid").await.is_err());
        assert_eq!(fs::read(dir.path().join("outside")).unwrap(), b"unchanged");
    }
}
