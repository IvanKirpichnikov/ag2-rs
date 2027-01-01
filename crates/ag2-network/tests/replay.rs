use ag2_network::*;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

async fn registered(wal: Arc<dyn Wal>) -> Result<Hub> {
    let hub = Hub::with_wal(wal);
    hub.register_passive("a").await?;
    hub.register_passive("b").await?;
    Ok(hub)
}

#[tokio::test]
async fn restart_from_disk_restores_pending_active_and_closed_channels() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let hub = registered(Arc::new(FileWal::open(dir.path()).await?)).await?;
    let pending = hub.invite(Discussion, ["a", "b"]).await?;
    let closed = hub.open(Consulting, ["a", "b"]).await?;
    closed.send("a", "hello").await?;
    closed.send("b", "world").await?;
    let channel = hub
        .open(
            Workflow::new(TransitionGraph::sequence(["a", "b"])?),
            ["a", "b"],
        )
        .await?;
    channel
        .packet(
            "a",
            Packet::new("review").updates(ContextUpdates::default().set("draft", "first")),
        )
        .await?;
    let state = channel.state().await;
    let log = channel.read_wal(0).await;
    let (active_id, pending_id, closed_id) = (channel.id(), pending.id(), closed.id());
    drop((hub, channel, pending, closed));

    let next = registered(Arc::new(FileWal::open(dir.path()).await?)).await?;
    let mut inbox = next.subscribe("a").await?;
    assert_eq!(next.hydrate().await?, 3);
    assert_eq!(next.hydrate().await?, 0);
    assert!(inbox.try_recv().is_err());
    let channel = next.channel(active_id).await?.typed::<Workflow>().await?;
    assert_eq!(channel.state().await, state);
    assert_eq!(channel.read_wal(0).await, log);
    channel.send("b", "looks good").await?;
    assert_eq!(
        channel.info().await.close_reason.as_deref(),
        Some("sequence_complete")
    );
    next.channel(pending_id).await?.accept("b").await?;
    assert_eq!(
        next.channel(pending_id).await?.info().await.state,
        ChannelState::Active
    );
    assert!(
        next.channel(closed_id)
            .await?
            .send("a", "late")
            .await
            .is_err()
    );
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
struct Counter {
    target: u64,
}

impl ChannelProtocol for Counter {
    const NAME: &'static str = "example.counter";
    const VERSION: u32 = 3;
    type State = u64;
    type Message = u64;
    fn initial(&self, _: &ChannelManifest) -> Result<u64> {
        Ok(0)
    }
    fn encode(value: u64) -> Event {
        Event::Custom {
            name: "increment".into(),
            data: json!(value),
        }
    }
    fn apply(
        &self,
        _: &ChannelManifest,
        count: &mut u64,
        event: &Envelope,
    ) -> Result<Option<String>> {
        let Event::Custom { name, data } = &event.event else {
            return Err(NetworkError::Protocol("expected increment".into()));
        };
        if name != "increment" {
            return Err(NetworkError::Protocol(name.into()));
        }
        *count += serde_json::from_value::<u64>(data.clone())?;
        Ok((*count >= self.target).then(|| "target reached".into()))
    }
}

#[tokio::test]
async fn custom_protocol_round_trips_and_dynamic_open_checks_version() -> Result<()> {
    let wal = Arc::new(MemoryWal::default());
    let hub = registered(wal.clone()).await?;
    let counter = hub.open(Counter { target: 5 }, ["a", "b"]).await?;
    counter.post("a", 3).await?;
    assert!(counter.dynamic().send("a", "ignored").await.is_err());
    let next = registered(wal).await?;
    assert!(next.hydrate().await.is_err());
    next.register_protocol::<Counter>().await?;
    assert_eq!(next.hydrate().await?, 1);
    let restored = next.channel(counter.id()).await?.typed::<Counter>().await?;
    assert_eq!(restored.state().await, 3);
    restored.post("b", 2).await?;
    assert_eq!(restored.info().await.state, ChannelState::Closed);
    assert!(matches!(
        counter.post("a", 1).await,
        Err(NetworkError::Conflict)
    ));
    let mut manifest = counter.info().await.manifest;
    let runtime = next.open_dynamic(manifest.clone(), true).await?;
    runtime
        .post("b", Counter::encode(1), Address::default())
        .await?;
    assert_eq!(runtime.typed::<Counter>().await?.state().await, 1);
    manifest.version += 1;
    assert!(next.open_dynamic(manifest, true).await.is_err());
    Ok(())
}

#[derive(Default)]
struct Unreliable {
    inner: MemoryWal,
    fail: AtomicBool,
}

#[async_trait]
impl Wal for Unreliable {
    async fn channels(&self) -> Result<Vec<Uuid>> {
        self.inner.channels().await
    }
    async fn read(&self, id: Uuid) -> Result<Vec<Envelope>> {
        self.inner.read(id).await
    }
    async fn append(&self, id: Uuid, expected: usize, batch: &[Envelope]) -> Result<()> {
        if self.fail.swap(false, Ordering::SeqCst) {
            return Err(NetworkError::Log("simulated failure".into()));
        }
        self.inner.append(id, expected, batch).await
    }
}

#[tokio::test]
async fn failed_append_rolls_back_reply_and_auto_close_together() -> Result<()> {
    let wal = Arc::new(Unreliable::default());
    let hub = registered(wal.clone()).await?;
    let c = hub.open(Consulting, ["a", "b"]).await?;
    c.send("a", "question").await?;
    let mut inbox = hub.subscribe("a").await?;
    let before = c.read_wal(0).await;
    wal.fail.store(true, Ordering::SeqCst);
    assert!(matches!(
        c.send("b", "answer").await,
        Err(NetworkError::Log(_))
    ));
    assert!(inbox.try_recv().is_err());
    assert_eq!(c.read_wal(0).await, before);
    assert_eq!(wal.read(c.id()).await?, before);
    assert_eq!(c.expected().await.as_deref(), Some("b"));
    c.send("b", "retry").await?;
    assert_eq!(c.info().await.state, ChannelState::Closed);
    assert_eq!(wal.read(c.id()).await?.len(), before.len() + 2);
    Ok(())
}
