use futures::future::BoxFuture;
use std::{
    any::TypeId,
    collections::{BTreeMap, BTreeSet},
    future::Future,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, RwLock, broadcast};
use uuid::Uuid;

use crate::{
    Channel, ChannelManifest, ChannelMetadata, ChannelOptions, ChannelProtocol, Consulting,
    ConversationProtocol, Discussion, DynChannel, Envelope, MemoryWal, NetworkError, Profile,
    Reply, Result, Rule, Turn, Wal, Workflow,
    channel::Room,
    protocol::{Engine, restore},
};

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) type Handler = Arc<dyn Fn(Turn) -> BoxFuture<'static, Result<Reply>> + Send + Sync>;
struct Agent {
    profile: Profile,
    handler: Option<Handler>,
    connection: Option<Uuid>,
    inbox: broadcast::Sender<Envelope>,
}

type Factory = fn(&ChannelManifest) -> Result<Box<dyn Engine>>;

#[derive(Default)]
pub(crate) struct Registry {
    agents: BTreeMap<String, Agent>,
    channels: BTreeMap<Uuid, Arc<Mutex<Room>>>,
    protocols: BTreeMap<(String, u32), (TypeId, Factory)>,
}

fn allow(list: &Option<BTreeSet<String>>, value: &str) -> Result<()> {
    if list.as_ref().is_some_and(|names| !names.contains(value)) {
        Err(NetworkError::Denied(value.to_owned()))
    } else {
        Ok(())
    }
}

impl Registry {
    fn install<P: ChannelProtocol>(&mut self) -> Result<()> {
        let key = (P::NAME.to_owned(), P::VERSION);
        let id = TypeId::of::<P>();
        if let Some((old, _)) = self.protocols.get(&key)
            && id != *old
        {
            return Err(NetworkError::Duplicate(format!("{}@{}", key.0, key.1)));
        }
        self.protocols.insert(key, (id, restore::<P>));
        Ok(())
    }

    pub(crate) fn engine(&self, manifest: &ChannelManifest) -> Result<Box<dyn Engine>> {
        let members = &manifest.participants;
        if members.len() < 2
            || members.iter().any(|name| name.trim().is_empty())
            || members.iter().collect::<BTreeSet<_>>().len() != members.len()
        {
            return Err(NetworkError::Protocol(
                "need at least two unique, named participants".into(),
            ));
        }
        let (_, factory) = self
            .protocols
            .get(&(manifest.protocol.clone(), manifest.version))
            .ok_or_else(|| {
                NetworkError::NotFound(format!("{}@{}", manifest.protocol, manifest.version))
            })?;
        let engine = factory(manifest)?;
        if let Some(speaker) = engine.expected() {
            manifest.require_member(&speaker)?;
        }
        Ok(engine)
    }

    fn agent(&self, name: &str) -> Result<&Agent> {
        self.agents
            .get(name)
            .ok_or_else(|| NetworkError::NotFound(name.into()))
    }

    pub(crate) fn connection(&self, name: &str) -> Result<Uuid> {
        self.agent(name)?
            .connection
            .ok_or_else(|| NetworkError::Disconnected(name.into()))
    }

    pub(crate) fn handler(&self, name: &str) -> Result<(Uuid, Handler)> {
        Ok((
            self.connection(name)?,
            self.agent(name)?
                .handler
                .clone()
                .ok_or_else(|| NetworkError::Passive(name.into()))?,
        ))
    }

    async fn authorize_open(&self, manifest: &ChannelManifest) -> Result<()> {
        let creator = manifest.creator();
        let creator_rule = &self.agent(creator)?.profile.rule;
        allow(&creator_rule.initiate, &manifest.protocol)?;
        for name in &manifest.participants {
            self.connection(name)?;
            let rule = &self.agent(name)?.profile.rule;
            if name != creator {
                allow(&rule.accept, &manifest.protocol)?;
                allow(&creator_rule.outbound_to, name)?;
                allow(&rule.inbound_from, creator)?;
            }
            if let Some(limit) = rule.max_channels {
                let mut count = 0;
                for room in self.channels.values() {
                    let room = room.lock().await;
                    let info = &room.snapshot.meta;
                    if !info.state.is_terminal() && info.manifest.participants.contains(name) {
                        count += 1;
                    }
                }
                if count >= limit {
                    return Err(NetworkError::Denied(format!("{name}: channel limit")));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn authorize_send(
        &self,
        manifest: &ChannelManifest,
        event: &Envelope,
    ) -> Result<()> {
        self.connection(&event.sender_id)?;
        let rule = &self.agent(&event.sender_id)?.profile.rule;
        if rule.delegation_depth.is_some_and(|max| event.depth > max) {
            return Err(NetworkError::Denied("delegation depth exceeded".into()));
        }
        for name in &manifest.participants {
            if name != &event.sender_id && event.visible_to(name) {
                allow(&rule.outbound_to, name)?;
                allow(
                    &self.agent(name)?.profile.rule.inbound_from,
                    &event.sender_id,
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn deliver(&self, manifest: &ChannelManifest, batch: &[Envelope]) {
        for name in &manifest.participants {
            if let Some(agent) = self.agents.get(name)
                && agent.connection.is_some()
            {
                for envelope in batch {
                    if envelope.visible_to(name) && envelope.sender_id != *name {
                        let _ = agent.inbox.send(envelope.clone());
                    }
                }
            }
        }
    }
}

/// Clones share a registry and a log. The registry stores code and local
/// connections. Channel metadata, protocol config and messages live in the WAL.
#[derive(Clone)]
pub struct Hub {
    pub(crate) wal: Arc<dyn Wal>,
    pub(crate) registry: Arc<RwLock<Registry>>,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    pub fn new() -> Self {
        Self::with_wal(Arc::new(MemoryWal::default()))
    }

    pub fn with_wal(wal: Arc<dyn Wal>) -> Self {
        let mut registry = Registry::default();
        registry.install::<Consulting>().unwrap();
        registry.install::<ConversationProtocol>().unwrap();
        registry.install::<Discussion>().unwrap();
        registry.install::<Workflow>().unwrap();
        Self {
            wal,
            registry: Arc::new(RwLock::new(registry)),
        }
    }

    /// Register a custom implementation before replay or dynamic creation.
    /// Typed opens register their implementation automatically.
    pub async fn register_protocol<P: ChannelProtocol>(&self) -> Result<()> {
        self.registry.write().await.install::<P>()
    }

    pub async fn register<F, Fut>(&self, name: impl Into<String>, handler: F) -> Result<()>
    where
        F: Fn(Turn) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Reply>> + Send + 'static,
    {
        self.register_with(Profile::new(name), handler).await
    }

    pub async fn register_with<F, Fut>(&self, profile: Profile, handler: F) -> Result<()>
    where
        F: Fn(Turn) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Reply>> + Send + 'static,
    {
        self.insert(profile, Some(Arc::new(move |turn| Box::pin(handler(turn)))))
            .await
    }

    /// Register a human or external participant whose turns are posted manually.
    pub async fn register_passive(&self, name: impl Into<String>) -> Result<()> {
        self.insert(Profile::new(name), None).await
    }

    async fn insert(&self, profile: Profile, handler: Option<Handler>) -> Result<()> {
        let mut registry = self.registry.write().await;
        if profile.name.trim().is_empty() {
            return Err(NetworkError::Protocol("empty agent name".into()));
        }
        if registry.agents.contains_key(&profile.name) {
            return Err(NetworkError::Duplicate(profile.name));
        }
        registry.agents.insert(
            profile.name.clone(),
            Agent {
                profile,
                handler,
                connection: Some(Uuid::new_v4()),
                inbox: broadcast::channel(256).0,
            },
        );
        Ok(())
    }

    pub async fn agents(&self, capability: Option<&str>) -> Vec<Profile> {
        self.registry
            .read()
            .await
            .agents
            .values()
            .filter(|a| capability.is_none_or(|cap| a.profile.capabilities.contains(cap)))
            .map(|a| a.profile.clone())
            .collect()
    }

    pub async fn set_rule(&self, name: &str, rule: Rule) -> Result<()> {
        self.registry
            .write()
            .await
            .agents
            .get_mut(name)
            .ok_or_else(|| NetworkError::NotFound(name.into()))?
            .profile
            .rule = rule;
        Ok(())
    }

    /// Live delivery is bounded. On lag or reconnect, use [DynChannel::history]
    /// to catch up from a channel's last seen sequence number.
    pub async fn subscribe(&self, name: &str) -> Result<broadcast::Receiver<Envelope>> {
        let registry = self.registry.read().await;
        registry.connection(name)?;
        Ok(registry.agent(name)?.inbox.subscribe())
    }

    pub async fn disconnect(&self, name: &str) -> Result<()> {
        let mut registry = self.registry.write().await;
        let agent = registry
            .agents
            .get_mut(name)
            .ok_or_else(|| NetworkError::NotFound(name.into()))?;
        agent.connection = None;
        agent.inbox = broadcast::channel(256).0;
        Ok(())
    }

    pub async fn reconnect(&self, name: &str) -> Result<()> {
        let mut registry = self.registry.write().await;
        let agent = registry
            .agents
            .get_mut(name)
            .ok_or_else(|| NetworkError::NotFound(name.into()))?;
        agent.connection.get_or_insert_with(Uuid::new_v4);
        Ok(())
    }

    pub async fn open<P: ChannelProtocol>(
        &self,
        protocol: P,
        participants: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Channel<P>> {
        self.open_with(protocol, participants, ChannelOptions::default())
            .await
    }

    pub async fn open_with<P: ChannelProtocol>(
        &self,
        protocol: P,
        participants: impl IntoIterator<Item = impl Into<String>>,
        options: ChannelOptions,
    ) -> Result<Channel<P>> {
        self.create(protocol, participants, options, true).await
    }

    /// Leave the channel pending until each invitee accepts explicitly.
    pub async fn invite<P: ChannelProtocol>(
        &self,
        protocol: P,
        participants: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Channel<P>> {
        self.create(protocol, participants, ChannelOptions::default(), false)
            .await
    }

    async fn create<P: ChannelProtocol>(
        &self,
        protocol: P,
        participants: impl IntoIterator<Item = impl Into<String>>,
        options: ChannelOptions,
        accept: bool,
    ) -> Result<Channel<P>> {
        let manifest = ChannelManifest {
            protocol: P::NAME.into(),
            version: P::VERSION,
            config: serde_json::to_value(protocol)?,
            participants: participants.into_iter().map(Into::into).collect(),
            options,
        };
        self.register_protocol::<P>().await?;
        self.open_dynamic(manifest, accept)
            .await?
            .typed::<P>()
            .await
    }

    /// Resolve a manifest at runtime using its exact protocol name and version.
    pub async fn open_dynamic(
        &self,
        manifest: ChannelManifest,
        auto_accept: bool,
    ) -> Result<DynChannel> {
        let hub = self.clone();
        // Keep the append and cache update together even if the caller cancels.
        tokio::spawn(async move {
            let mut registry = hub.registry.write().await;
            let id = Uuid::new_v4();
            let room = Room::new(id, &registry, manifest, auto_accept)?;
            let manifest = &room.snapshot.meta.manifest;
            registry.authorize_open(manifest).await?;
            hub.wal.append(id, 0, &room.log).await?;
            registry.deliver(manifest, &room.log);
            let room = Arc::new(Mutex::new(room));
            registry.channels.insert(id, room.clone());
            Ok(DynChannel::new(hub.clone(), id, room))
        })
        .await?
    }

    /// Rebuild missing channels by replaying the log without running handlers
    /// or redelivering messages. Register identities separately before use.
    pub async fn hydrate(&self) -> Result<usize> {
        let mut registry = self.registry.write().await;
        let mut restored = BTreeMap::new();
        for id in self.wal.channels().await? {
            if !registry.channels.contains_key(&id) {
                let room = Room::replay(id, &registry, self.wal.read(id).await?)?;
                restored.insert(id, Arc::new(Mutex::new(room)));
            }
        }
        let count = restored.len();
        registry.channels.extend(restored);
        Ok(count)
    }

    pub async fn channel(&self, id: Uuid) -> Result<DynChannel> {
        let room = self
            .registry
            .read()
            .await
            .channels
            .get(&id)
            .cloned()
            .ok_or_else(|| NetworkError::NotFound(id.to_string()))?;
        Ok(DynChannel::new(self.clone(), id, room))
    }

    pub async fn channels(&self) -> Vec<ChannelMetadata> {
        let registry = self.registry.read().await;
        let mut result = Vec::new();
        for room in registry.channels.values() {
            result.push(room.lock().await.snapshot.meta.clone());
        }
        result
    }

    pub async fn expire_due(&self) -> Result<usize> {
        let mut count = 0;
        for info in self.channels().await {
            if !info.state.is_terminal()
                && info
                    .manifest
                    .options
                    .expires_at
                    .is_some_and(|at| at <= now())
                && self.channel(info.channel_id).await?.expire().await?
            {
                count += 1;
            }
        }
        Ok(count)
    }
}

impl Hub {
    /// Register a text agent. History is partitioned by channel and participant.
    pub async fn register_agent<P: ag2_core::Provider>(
        &self,
        agent: ag2_core::Agent<String, P>,
    ) -> Result<()> {
        self.register(agent.name().to_owned(), move |turn| {
            let agent = agent.clone();
            async move {
                let id = format!("network-{}-{}", turn.channel_id, turn.speaker);
                let conversation = agent
                    .conversation_with_id(id)
                    .map_err(|e| NetworkError::Handler(e.to_string()))?;
                let reply = conversation
                    .ask(turn.input)
                    .await
                    .map_err(|e| NetworkError::Handler(e.to_string()))?;
                Ok(crate::Reply::text(reply.body))
            }
        })
        .await
    }
}
