use serde::Serialize;
use std::{collections::HashMap, marker::PhantomData, sync::Arc};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::{
    Address, ChannelManifest, ChannelMetadata, ChannelProtocol, ChannelState, Consulting,
    ContextUpdates, ConversationProtocol, Envelope, Event, Hub, NetworkError, OrderedProtocol,
    Packet, Reply, Result, TextProtocol, Turn, Workflow,
    hub::{Registry, now},
    protocol::Engine,
};

pub(crate) struct Snapshot {
    pub(crate) meta: ChannelMetadata,
    engine: Box<dyn Engine>,
}

impl Snapshot {
    fn new(
        id: Uuid,
        registry: &Registry,
        manifest: ChannelManifest,
        created_at: u64,
    ) -> Result<Self> {
        let engine = registry.engine(&manifest)?;
        let pending_acks = manifest.participants.iter().skip(1).cloned().collect();
        let meta = ChannelMetadata {
            channel_id: id,
            manifest,
            state: ChannelState::Pending,
            pending_acks,
            rejected_by: None,
            created_at,
            closed_at: None,
            close_reason: None,
        };
        Ok(Self { meta, engine })
    }

    fn expected(&self) -> Option<String> {
        if self.meta.state == ChannelState::Active {
            self.engine.expected()
        } else {
            None
        }
    }

    fn check_address(&self, address: &Address) -> Result<()> {
        if let Some(audience) = &address.audience {
            if audience.is_empty() {
                return Err(NetworkError::Protocol("empty audience".into()));
            }
            for who in audience {
                self.meta.manifest.require_member(who)?;
            }
        }
        Ok(())
    }

    /// The reducer returns a required follow-up lifecycle event. New writes
    /// append both events together, replay checks that both were present.
    fn apply(&mut self, envelope: &Envelope) -> Result<Option<Event>> {
        let meta = &mut self.meta;
        let sender = &envelope.sender_id;
        meta.manifest.require_member(sender)?;
        if meta.state.is_terminal() {
            return Err(NetworkError::Inactive(meta.state));
        }
        match &envelope.event {
            Event::Accept | Event::Reject(_) => {
                if meta.state != ChannelState::Pending || !meta.pending_acks.remove(sender) {
                    return Err(NetworkError::Protocol("no pending invitation".into()));
                }
                if let Event::Reject(reason) = &envelope.event {
                    meta.rejected_by = Some(sender.clone());
                    return Ok(Some(Event::Closed(reason.clone())));
                }
                if meta.pending_acks.is_empty() {
                    return Ok(Some(Event::Opened));
                }
            }
            Event::Opened
                if meta.state == ChannelState::Pending && meta.pending_acks.is_empty() =>
            {
                meta.state = ChannelState::Active;
            }
            Event::Closed(_) | Event::Expired => {
                meta.closed_at = Some(envelope.created_at);
                if let Event::Closed(reason) = &envelope.event {
                    meta.state = ChannelState::Closed;
                    meta.close_reason = Some(reason.clone());
                } else {
                    meta.state = ChannelState::Expired;
                    meta.close_reason = Some("expired".into());
                }
            }
            Event::Invite(_) | Event::Opened => {
                return Err(NetworkError::Protocol(
                    "invalid lifecycle transition".into(),
                ));
            }
            _ => {
                if meta.state != ChannelState::Active {
                    return Err(NetworkError::Inactive(meta.state));
                }
                if let Event::Custom { name, .. } = &envelope.event
                    && (name.trim().is_empty() || name.starts_with("ag2.channel."))
                {
                    return Err(NetworkError::Protocol(
                        "empty or reserved event name".into(),
                    ));
                }
                if envelope.address.audience.is_some()
                    && matches!(envelope.event, Event::Context(_) | Event::Packet(_))
                {
                    return Err(NetworkError::Protocol(
                        "workflow packets and context are channel-wide".into(),
                    ));
                }
                let close = self.engine.apply(&meta.manifest, envelope)?;
                if close.is_none()
                    && let Some(speaker) = self.engine.expected()
                {
                    meta.manifest.require_member(&speaker)?;
                    if envelope.event.body().is_some() && !envelope.visible_to(&speaker) {
                        return Err(NetworkError::Protocol(
                            "next speaker must see the turn".into(),
                        ));
                    }
                }
                return Ok(close.map(Event::Closed));
            }
        }
        Ok(None)
    }
}

pub(crate) struct Room {
    pub(crate) snapshot: Snapshot,
    pub(crate) log: Vec<Envelope>,
    offsets: HashMap<Uuid, usize>,
    handler_slot: Arc<Mutex<()>>,
}

impl Room {
    pub(crate) fn new(
        id: Uuid,
        registry: &Registry,
        manifest: ChannelManifest,
        auto_accept: bool,
    ) -> Result<Self> {
        let at = now();
        if manifest.options.expires_at.is_some_and(|time| time <= at) {
            return Err(NetworkError::Inactive(ChannelState::Expired));
        }
        let snapshot = Snapshot::new(id, registry, manifest.clone(), at)?;
        let mut room = Self {
            snapshot,
            log: vec![],
            offsets: HashMap::new(),
            handler_slot: Arc::default(),
        };
        let invite = room.stamp(
            manifest.creator(),
            Event::Invite(manifest.clone()),
            Address::default(),
            at,
        )?;
        room.push(invite)?;
        if auto_accept {
            for member in manifest.participants.iter().skip(1) {
                let ack = room.stamp(member, Event::Accept, Address::default(), at)?;
                let follow_up = room.snapshot.apply(&ack)?;
                room.push(ack)?;
                if let Some(event) = follow_up {
                    let opened = room.stamp(manifest.creator(), event, Address::default(), at)?;
                    room.snapshot.apply(&opened)?;
                    room.push(opened)?;
                }
            }
        }
        Ok(room)
    }

    pub(crate) fn replay(id: Uuid, registry: &Registry, log: Vec<Envelope>) -> Result<Self> {
        let mut entries = log.into_iter();
        let first = entries
            .next()
            .ok_or_else(|| NetworkError::Log("empty log".into()))?;
        let Event::Invite(manifest) = &first.event else {
            return Err(NetworkError::Log("missing invite".into()));
        };
        let snapshot = Snapshot::new(id, registry, manifest.clone(), first.created_at)?;
        if first.sender_id != manifest.creator() {
            return Err(NetworkError::Log("invalid invite creator".into()));
        }
        let mut room = Self {
            snapshot,
            log: vec![],
            offsets: HashMap::new(),
            handler_slot: Arc::default(),
        };
        room.push(first)?;
        let mut required = None;
        for entry in entries {
            if required.as_ref().is_some_and(|event| event != &entry.event) {
                return Err(NetworkError::Log("missing lifecycle event".into()));
            }
            required = room.snapshot.apply(&entry)?;
            room.push(entry)?;
        }
        if required.is_some() {
            return Err(NetworkError::Log("incomplete transaction".into()));
        }
        Ok(room)
    }

    fn push(&mut self, envelope: Envelope) -> Result<()> {
        if envelope.channel_id != self.snapshot.meta.channel_id
            || envelope.sequence != self.log.len()
            || envelope.depth != self.depth(&envelope.sender_id, &envelope.address)?
            || self
                .offsets
                .insert(envelope.envelope_id, envelope.sequence)
                .is_some()
        {
            return Err(NetworkError::Log("invalid envelope stamp".into()));
        }
        self.log.push(envelope);
        Ok(())
    }

    fn depth(&self, sender: &str, address: &Address) -> Result<usize> {
        self.snapshot.check_address(address)?;
        let Some(id) = address.causation_id else {
            return Ok(0);
        };
        let index = self
            .offsets
            .get(&id)
            .ok_or_else(|| NetworkError::NotFound(id.to_string()))?;
        let parent = &self.log[*index];
        if !parent.visible_to(sender) {
            return Err(NetworkError::Denied("invisible causation".into()));
        }
        Ok(parent.depth + 1)
    }

    fn stamp(&self, sender: &str, event: Event, address: Address, at: u64) -> Result<Envelope> {
        Ok(Envelope {
            channel_id: self.snapshot.meta.channel_id,
            envelope_id: Uuid::new_v4(),
            sequence: self.log.len(),
            created_at: at,
            sender_id: sender.into(),
            depth: self.depth(sender, &address)?,
            address,
            event,
        })
    }

    fn history(&self, viewer: &str, since: usize) -> Result<Vec<Envelope>> {
        self.snapshot.meta.manifest.require_member(viewer)?;
        Ok(self
            .log
            .iter()
            .skip(since)
            .filter(|e| e.visible_to(viewer))
            .cloned()
            .collect())
    }

    async fn commit(&mut self, hub: &Hub, registry: &Registry, envelope: Envelope) -> Result<()> {
        // Stage changes against a private copy. Protocol errors or failed
        // appends cannot consume a turn, leak context, or emit notifications.
        let mut staged = Snapshot {
            meta: self.snapshot.meta.clone(),
            engine: self.snapshot.engine.copy(),
        };
        let follow_up = staged.apply(&envelope)?;
        let mut batch = vec![envelope];
        if let Some(event) = follow_up {
            let mut next = self.stamp(
                staged.meta.manifest.creator(),
                event,
                Address::default(),
                batch[0].created_at,
            )?;
            next.sequence += 1;
            staged.apply(&next)?;
            batch.push(next);
        }
        hub.wal
            .append(staged.meta.channel_id, self.log.len(), &batch)
            .await?;
        self.snapshot = staged;
        for entry in &batch {
            self.push(entry.clone())?;
        }
        registry.deliver(&self.snapshot.meta.manifest, &batch);
        Ok(())
    }
}

/// Runtime handle for protocol discovery, storage and dynamic clients.
#[derive(Clone)]
pub struct DynChannel {
    id: Uuid,
    hub: Hub,
    room: Arc<Mutex<Room>>,
}

impl DynChannel {
    pub(crate) fn new(hub: Hub, id: Uuid, room: Arc<Mutex<Room>>) -> Self {
        Self { id, hub, room }
    }

    pub fn id(&self) -> Uuid {
        self.id
    }

    pub async fn typed<P: ChannelProtocol>(&self) -> Result<Channel<P>> {
        if !self
            .room
            .lock()
            .await
            .snapshot
            .engine
            .as_any()
            .is::<(P, P::State)>()
        {
            return Err(NetworkError::Protocol(format!("not a {} channel", P::NAME)));
        }
        Ok(Channel {
            inner: self.clone(),
            marker: PhantomData,
        })
    }

    pub async fn info(&self) -> ChannelMetadata {
        self.room.lock().await.snapshot.meta.clone()
    }

    pub async fn expected(&self) -> Option<String> {
        self.room.lock().await.snapshot.expected()
    }

    /// Full audit log, including private and lifecycle envelopes.
    pub async fn read_wal(&self, since: usize) -> Vec<Envelope> {
        self.room
            .lock()
            .await
            .log
            .iter()
            .skip(since)
            .cloned()
            .collect()
    }

    /// Return all envelopes visible to this participant starting at `since`.
    pub async fn history(&self, viewer: &str, since: usize) -> Result<Vec<Envelope>> {
        self.room.lock().await.history(viewer, since)
    }

    pub async fn accept(&self, name: &str) -> Result<()> {
        self.write(name, Event::Accept, Address::default(), None)
            .await
            .map(drop)
    }

    pub async fn reject(&self, name: &str, reason: impl Into<String>) -> Result<()> {
        self.write(name, Event::Reject(reason.into()), Address::default(), None)
            .await
            .map(drop)
    }

    pub async fn close(&self, reason: impl Into<String>) -> Result<()> {
        let creator = self.info().await.manifest.creator().to_owned();
        self.write(
            &creator,
            Event::Closed(reason.into()),
            Address::default(),
            None,
        )
        .await
        .map(drop)
    }

    pub(crate) async fn expire(&self) -> Result<bool> {
        let creator = self.info().await.manifest.creator().to_owned();
        match self
            .write(&creator, Event::Expired, Address::default(), None)
            .await
        {
            Ok(_) => Ok(true),
            Err(NetworkError::Inactive(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub async fn post(&self, sender: &str, event: Event, address: Address) -> Result<Envelope> {
        if event.lifecycle() {
            return Err(NetworkError::Denied("reserved lifecycle event".into()));
        }
        self.write(sender, event, address, None).await
    }

    pub async fn send(&self, sender: &str, text: impl Into<String>) -> Result<Envelope> {
        self.post(sender, Event::Text(text.into()), Address::default())
            .await
    }

    async fn write(
        &self,
        sender: &str,
        event: Event,
        address: Address,
        guard: Option<(usize, Uuid)>,
    ) -> Result<Envelope> {
        let channel = self.clone();
        let sender = sender.to_owned();
        // Keep a started commit alive through cancellation. Always acquire
        // registry before room. Agent code runs entirely outside both locks.
        tokio::spawn(async move {
            let registry = channel.hub.registry.read().await;
            let mut room = channel.room.lock().await;
            let meta = &room.snapshot.meta;
            if meta.state.is_terminal() {
                return Err(NetworkError::Inactive(meta.state));
            }
            let at = now();
            let due = meta
                .manifest
                .options
                .expires_at
                .is_some_and(|expiry| at >= expiry);
            if due || event == Event::Expired {
                if !due {
                    return Err(NetworkError::Conflict);
                }
                let expired = room.stamp(
                    meta.manifest.creator(),
                    Event::Expired,
                    Address::default(),
                    at,
                )?;
                room.commit(&channel.hub, &registry, expired.clone())
                    .await?;
                return if event == Event::Expired {
                    Ok(expired)
                } else {
                    Err(NetworkError::Inactive(ChannelState::Expired))
                };
            }
            if let Some((revision, connection)) = guard
                && (revision != room.log.len() || registry.connection(&sender)? != connection)
            {
                return Err(NetworkError::Conflict);
            }
            meta.manifest.require_member(&sender)?;
            let envelope = room.stamp(&sender, event, address, at)?;
            match &envelope.event {
                Event::Closed(_) => {}
                Event::Accept | Event::Reject(_) => {
                    registry.connection(&sender)?;
                }
                _ => registry.authorize_send(&meta.manifest, &envelope)?,
            }
            room.commit(&channel.hub, &registry, envelope.clone())
                .await?;
            Ok(envelope)
        })
        .await?
    }

    // Reserve the model call independently of room and registry locks. Check
    // before posting a question so a competing exchange cannot orphan it.
    async fn reserve_handler(&self) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        self.room
            .lock()
            .await
            .handler_slot
            .clone()
            .try_lock_owned()
            .map_err(|_| NetworkError::Conflict)
    }

    // A turn observes one revision and connection. If another writer moves
    // either before completion, discard the stale result.
    async fn invoke(
        &self,
        speaker: &str,
        seed: Option<String>,
        cause: Option<Uuid>,
    ) -> Result<Envelope> {
        let (connection, handler, turn, revision, address) = {
            let registry = self.hub.registry.read().await;
            let room = self.room.lock().await;
            let meta = &room.snapshot.meta;
            if meta.state != ChannelState::Active {
                return Err(NetworkError::Inactive(meta.state));
            }
            if room
                .snapshot
                .expected()
                .is_some_and(|expected| expected != speaker)
            {
                return Err(NetworkError::Conflict);
            }
            if meta
                .manifest
                .options
                .expires_at
                .is_some_and(|expiry| now() >= expiry)
            {
                drop(room);
                drop(registry);
                self.expire().await?;
                return Err(NetworkError::Inactive(ChannelState::Expired));
            }
            let history = room.history(speaker, 0)?;
            let (connection, handler) = registry.handler(speaker)?;
            let last = history.iter().rev().find(|e| e.event.body().is_some());
            if cause.is_some() && last.map(|e| e.envelope_id) != cause {
                return Err(NetworkError::Conflict);
            }
            let input = seed
                .unwrap_or_else(|| last.and_then(|e| e.event.body()).unwrap_or_default().into());
            let address = last
                .map(|e| Address::reply_to(e.envelope_id))
                .unwrap_or_default();
            let turn = Turn {
                channel_id: self.id,
                speaker: speaker.into(),
                input,
                history,
                context: room.snapshot.engine.context(),
            };
            (connection, handler, turn, room.log.len(), address)
        };
        let response = match handler(turn).await? {
            Reply::Text(text) => Event::Text(text),
            Reply::Packet(packet) => Event::Packet(packet),
        };
        self.write(speaker, response, address, Some((revision, connection)))
            .await
    }
}

/// A protocol-specific handle. Runtime conversion checks the concrete protocol,
/// even if two protocols share the same state and message types.
#[derive(Clone)]
pub struct Channel<P: ChannelProtocol> {
    inner: DynChannel,
    marker: PhantomData<P>,
}

impl<P: ChannelProtocol> Channel<P> {
    pub fn id(&self) -> Uuid {
        self.inner.id()
    }

    pub fn dynamic(&self) -> DynChannel {
        self.inner.clone()
    }

    pub async fn info(&self) -> ChannelMetadata {
        self.inner.info().await
    }

    pub async fn expected(&self) -> Option<String> {
        self.inner.expected().await
    }

    /// The protocol state. Use [Self::info] for lifecycle and membership.
    pub async fn state(&self) -> P::State {
        self.inner
            .room
            .lock()
            .await
            .snapshot
            .engine
            .as_any()
            .downcast_ref::<(P, P::State)>()
            .expect("typed channel invariant")
            .1
            .clone()
    }

    pub async fn read_wal(&self, since: usize) -> Vec<Envelope> {
        self.inner.read_wal(since).await
    }

    pub async fn history(&self, viewer: &str, since: usize) -> Result<Vec<Envelope>> {
        self.inner.history(viewer, since).await
    }

    pub async fn close(&self, reason: impl Into<String>) -> Result<()> {
        self.inner.close(reason).await
    }

    pub async fn accept(&self, name: &str) -> Result<()> {
        self.inner.accept(name).await
    }

    pub async fn reject(&self, name: &str, reason: impl Into<String>) -> Result<()> {
        self.inner.reject(name, reason).await
    }

    pub async fn post(&self, sender: &str, message: P::Message) -> Result<Envelope> {
        self.inner
            .post(sender, P::encode(message), Address::default())
            .await
    }

    pub async fn custom(
        &self,
        sender: &str,
        name: impl Into<String>,
        data: impl Serialize,
        address: Address,
    ) -> Result<Envelope> {
        let event = Event::Custom {
            name: name.into(),
            data: serde_json::to_value(data)?,
        };
        self.inner.post(sender, event, address).await
    }
}

impl<P: TextProtocol> Channel<P> {
    pub async fn send(&self, sender: &str, text: impl Into<String>) -> Result<Envelope> {
        self.inner.send(sender, text).await
    }

    pub async fn send_to(
        &self,
        sender: &str,
        text: impl Into<String>,
        address: Address,
    ) -> Result<Envelope> {
        self.inner
            .post(sender, Event::Text(text.into()), address)
            .await
    }

    async fn request(&self, sender: &str, text: String) -> Result<String> {
        let _slot = self.inner.reserve_handler().await?;
        let manifest = self.info().await.manifest;
        manifest.require_member(sender)?;
        let target = manifest.next(sender);
        let sent = self.send(sender, text).await?;
        let reply = self
            .inner
            .invoke(target, None, Some(sent.envelope_id))
            .await?;
        Ok(reply.event.body().unwrap_or_default().into())
    }
}

impl Channel<Consulting> {
    /// Commit the creator's question and invoke the respondent once. On handler
    /// failure the question remains committed and [Self::step] can retry.
    pub async fn ask(&self, question: impl Into<String>) -> Result<String> {
        self.request(self.info().await.manifest.creator(), question.into())
            .await
    }
}

impl Channel<ConversationProtocol> {
    pub async fn exchange(&self, sender: &str, text: impl Into<String>) -> Result<String> {
        self.request(sender, text.into()).await
    }
}

impl Channel<Workflow> {
    pub async fn packet(&self, sender: &str, packet: Packet) -> Result<Envelope> {
        self.post(sender, packet).await
    }

    pub async fn update_context(&self, sender: &str, updates: ContextUpdates) -> Result<Envelope> {
        self.inner
            .post(sender, Event::Context(updates), Address::default())
            .await
    }
}

impl<P: OrderedProtocol> Channel<P> {
    /// Invoke the expected speaker. Absent a seed, use the last visible turn.
    pub async fn step(&self, seed: Option<String>) -> Result<Envelope> {
        let _slot = self.inner.reserve_handler().await?;
        let speaker = self
            .expected()
            .await
            .ok_or_else(|| NetworkError::Protocol("no expected speaker".into()))?;
        self.inner.invoke(&speaker, seed, None).await
    }

    /// Run at most `limit` model calls. The seed is input to the first
    /// speaker. Reaching the caller's budget leaves unfinished channels open.
    pub async fn run(&self, seed: impl Into<String>, limit: usize) -> Result<Vec<Envelope>> {
        let mut turns = vec![];
        let mut input = Some(seed.into());
        for _ in 0..limit {
            if self.info().await.state.is_terminal() {
                break;
            }
            turns.push(self.step(input.take()).await?);
        }
        Ok(turns)
    }
}
