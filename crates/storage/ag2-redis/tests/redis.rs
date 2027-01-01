//! Run ignored integration tests with AG2_TEST_REDIS_URL pointing to a test Redis.
use std::time::Duration;

use ag2_core::{Error, Event, EventBus, History, KnowledgeStore, OverflowPolicy, Subscription};
use ag2_redis::{RedisConnection, RedisEventBus, RedisHistory, RedisKnowledgeStore};
use redis::{AsyncCommands, Client, aio::MultiplexedConnection};
use tokio::{task::JoinSet, time::timeout};
use uuid::Uuid;

const LIMIT: Duration = Duration::from_secs(5);

fn url() -> String {
    std::env::var("AG2_TEST_REDIS_URL").expect("set AG2_TEST_REDIS_URL for ignored tests")
}

async fn raw() -> MultiplexedConnection {
    Client::open(url())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap()
}

fn prefix() -> String {
    format!("ag2:test:{}", Uuid::new_v4())
}

fn delta(s: &str) -> Event {
    Event::TextDelta(s.into())
}

async fn receive(subscription: &mut Subscription) -> Option<Event> {
    timeout(LIMIT, subscription.recv())
        .await
        .expect("timed out waiting for Redis")
}

#[tokio::test]
async fn rejects_invalid_url() {
    assert!(matches!(
        RedisConnection::connect("invalid scheme").await,
        Err(Error::Storage(_))
    ));
}

#[tokio::test]
#[ignore = "requires AG2_TEST_REDIS_URL"]
async fn history_uses_ordered_json_lists_across_connections() {
    let prefix = prefix();
    let history = RedisHistory::connect(&url())
        .await
        .unwrap()
        .with_prefix(&prefix);
    let events = [delta("1"), delta("1"), delta("2")];
    history.append("id", &events[..2]).await.unwrap();
    history.append("id", &events[2..]).await.unwrap();
    history.append("id", &[]).await.unwrap();
    let other = RedisHistory::connect(&url())
        .await
        .unwrap()
        .with_prefix(&prefix);
    assert_eq!(other.load("id").await.unwrap(), events);
    other.replace("id", &events[1..]).await.unwrap();
    assert_eq!(history.load("id").await.unwrap(), events[1..]);
    let mut conn = raw().await;
    let key = format!("{prefix}:id");
    let records: Vec<String> = conn.lrange(&key, 0, -1).await.unwrap();
    assert_eq!(records.len(), 2);
    let first: serde_json::Value = serde_json::from_str(&records[0]).unwrap();
    assert_eq!(first["__event__"], "ag2.events.types.ModelMessageChunk");
    let _: usize = conn.rpush(&key, "malformed").await.unwrap();
    assert!(matches!(history.load("id").await, Err(Error::Storage(_))));
    history.replace("id", &[]).await.unwrap();
    assert!(other.load("id").await.unwrap().is_empty());
    assert!(!conn.exists::<_, bool>(&key).await.unwrap());
}

#[tokio::test]
#[ignore = "requires AG2_TEST_REDIS_URL"]
async fn knowledge_offsets_index_and_literal_subtrees() {
    let prefix = prefix();
    let a = RedisKnowledgeStore::connect(&url())
        .await
        .unwrap()
        .with_prefix(&prefix);
    let b = RedisKnowledgeStore::connect(&url())
        .await
        .unwrap()
        .with_prefix(&prefix);
    assert_eq!(a.get("missing").await.unwrap(), None);
    assert!(a.append("/", b"x").await.is_err());
    assert!(a.put("../x", b"x").await.is_err());
    a.put("a*//log", &[0xff, 0, 0xfe]).await.unwrap();
    a.put("ab", b"unrelated").await.unwrap();
    assert_eq!(b.get("/a*/log").await.unwrap().unwrap(), [0xff, 0, 0xfe]);
    assert!(b.exists("a*").await.unwrap());
    assert_eq!(b.list("/").await.unwrap(), ["a*/", "ab"]);
    assert_eq!(b.list("a*/").await.unwrap(), ["log"]);

    let mut tasks = JoinSet::new();
    for i in 0..24 {
        let writer = if i % 2 == 0 { a.clone() } else { b.clone() };
        tasks.spawn(async move { (writer.append("a*/log", &[i, i]).await.unwrap(), i) });
    }
    while let Some(task) = tasks.join_next().await {
        let (offset, i) = task.unwrap();
        assert_eq!(
            a.read_range("a*/log", offset, Some(offset + 2))
                .await
                .unwrap(),
            [i, i]
        );
    }
    assert_eq!(a.read_range("a*/log", 3, None).await.unwrap().len(), 48);
    assert_eq!(a.read_range("a*/log", u64::MAX, None).await.unwrap(), b"");
    assert_eq!(a.read_range("a*/log", 0, Some(0)).await.unwrap(), b"");
    let mut conn = raw().await;
    let version: u64 = conn
        .zscore(format!("{prefix}:__index"), "/a*/log")
        .await
        .unwrap();
    assert_eq!(version, 26);
    b.delete("a*").await.unwrap();
    assert_eq!(a.list("/").await.unwrap(), ["ab"]);
    assert_eq!(a.get("a*/log").await.unwrap(), None);
    a.delete("/").await.unwrap();
    assert!(b.list("/").await.unwrap().is_empty());
    let _: usize = conn
        .del(format!("{prefix}:__version_counter"))
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires AG2_TEST_REDIS_URL"]
async fn pubsub_forwards_once_accepts_python_frames_and_releases_connections() {
    let prefix = prefix();
    let a = RedisEventBus::connect(&url())
        .await
        .unwrap()
        .with_prefix(&prefix);
    let b = RedisEventBus::connect(&url())
        .await
        .unwrap()
        .with_prefix(&prefix);
    let mut local = a.subscribe("id", 4, OverflowPolicy::Wait).await.unwrap();
    let mut remote = b.subscribe("id", 4, OverflowPolicy::Wait).await.unwrap();
    a.publish("other", delta("wrong channel")).await.unwrap();
    a.publish("id", delta("one")).await.unwrap();
    a.publish("id", delta("two")).await.unwrap();
    let mut conn = raw().await;
    let channel = format!("{prefix}:pubsub:id");
    let json = r#"{"__event__":"ag2.events.types.ModelMessageChunk","content":"raw"}"#;
    let _: usize = conn.publish(&channel, "invalid").await.unwrap();
    let _: usize = conn
        .publish(&channel, format!("python\x1e{json}"))
        .await
        .unwrap();
    let _: usize = conn.publish(&channel, json).await.unwrap();
    for subscription in [&mut local, &mut remote] {
        for expected in ["one", "two", "raw", "raw"] {
            assert_eq!(receive(subscription).await, Some(delta(expected)));
        }
    }

    drop(local);
    drop(remote);
    timeout(LIMIT, async {
        loop {
            let (_, count): (String, usize) = redis::cmd("PUBSUB")
                .arg("NUMSUB")
                .arg(&channel)
                .query_async(&mut conn)
                .await
                .unwrap();
            if count == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("orphaned subscriber");
}

#[tokio::test]
#[ignore = "requires AG2_TEST_REDIS_URL"]
async fn overflow_is_visible_locally_and_remotely() {
    let connection = RedisConnection::connect(&url()).await.unwrap();
    let prefix = prefix();
    let a = RedisEventBus::new(&connection).with_prefix(&prefix);
    let b = RedisEventBus::new(&connection).with_prefix(&prefix);
    assert!(a.subscribe("id", 0, OverflowPolicy::Wait).await.is_err());
    let mut local = a.subscribe("id", 1, OverflowPolicy::Error).await.unwrap();
    let mut remote = b.subscribe("id", 1, OverflowPolicy::Error).await.unwrap();
    let mut lossy = a
        .subscribe("id", 1, OverflowPolicy::DropNewest)
        .await
        .unwrap();
    a.publish("id", delta("first")).await.unwrap();
    assert!(matches!(
        a.publish("id", delta("second")).await,
        Err(Error::Delivery(_))
    ));
    assert_eq!(local.missed(), 1);
    assert_eq!(lossy.missed(), 1);
    assert_eq!(receive(&mut local).await, Some(delta("first")));
    assert_eq!(receive(&mut lossy).await, Some(delta("first")));
    timeout(LIMIT, async {
        while remote.missed() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(receive(&mut remote).await, Some(delta("first")));
    assert_eq!(receive(&mut remote).await, None);
}

#[tokio::test]
#[ignore = "requires AG2_TEST_REDIS_URL"]
async fn one_worker_can_consume_a_pending_approval() {
    let prefix = prefix();
    let first = RedisHistory::connect(&url())
        .await
        .unwrap()
        .with_prefix(&prefix);
    let second = RedisHistory::connect(&url())
        .await
        .unwrap()
        .with_prefix(&prefix);
    let pending = ag2_core::PendingApproval {
        conversation_id: "id".into(),
        id: "batch".into(),
        calls: vec![ag2_core::ToolCall::new("tool", serde_json::json!({"n":1}))],
    };
    first
        .append("id", &[delta("a"), pending.event()])
        .await
        .unwrap();
    let mut invalid = pending.clone();
    invalid.calls.clear();
    assert!(!first.consume_approval(&invalid).await.unwrap());
    let (x, y) = tokio::join!(
        first.consume_approval(&pending),
        second.consume_approval(&pending)
    );
    assert_ne!(x.unwrap(), y.unwrap());
    assert_eq!(first.load("id").await.unwrap(), [delta("a")]);
    first.replace("id", &[]).await.unwrap();
}
