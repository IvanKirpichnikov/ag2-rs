use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use crate::{ContextUpdates, Packet};

pub type Result<T> = std::result::Result<T, NetworkError>;
pub type Context = BTreeMap<String, Value>;

#[derive(Debug, Error)]
pub enum NetworkError {
    #[error("already registered: {0}")]
    Duplicate(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("not connected: {0}")]
    Disconnected(String),
    #[error("no turn handler for {0}")]
    Passive(String),
    #[error("access denied: {0}")]
    Denied(String),
    #[error("channel is {0:?}")]
    Inactive(ChannelState),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("expected {expected} to speak, got {actual}")]
    OutOfTurn { expected: String, actual: String },
    #[error("channel changed during the operation")]
    Conflict,
    #[error("turn failed: {0}")]
    Handler(String),
    #[error("log error: {0}")]
    Log(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
}

/// Agent names are stable, hub-local identifiers. A disconnected registration
/// retains its identity and rules, and may reconnect to its channels.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub description: String,
    pub capabilities: BTreeSet<String>,
    pub rule: Rule,
}

impl Profile {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }
}

/// Allow lists match exact names. `None` allows everyone, an empty set
/// denies everyone. Limits are inclusive.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub inbound_from: Option<BTreeSet<String>>,
    pub outbound_to: Option<BTreeSet<String>>,
    pub initiate: Option<BTreeSet<String>>,
    pub accept: Option<BTreeSet<String>>,
    pub max_channels: Option<usize>,
    pub delegation_depth: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelOptions {
    /// Unix time in milliseconds. Use [crate::Hub::expire_due] to expire idle channels.
    pub expires_at: Option<u64>,
    pub labels: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChannelManifest {
    pub protocol: String,
    pub version: u32,
    pub config: Value,
    /// The creator comes first. This order also determines round-robin routing.
    pub participants: Vec<String>,
    pub options: ChannelOptions,
}

impl ChannelManifest {
    pub fn creator(&self) -> &str {
        &self.participants[0]
    }

    pub(crate) fn require_member(&self, name: &str) -> Result<()> {
        if self.participants.iter().any(|p| p == name) {
            Ok(())
        } else {
            Err(NetworkError::Denied(format!("{name} is not a participant")))
        }
    }

    pub(crate) fn next(&self, speaker: &str) -> &str {
        let i = self
            .participants
            .iter()
            .position(|p| p == speaker)
            .expect("validated participant");
        &self.participants[(i + 1) % self.participants.len()]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelState {
    Pending,
    Active,
    Closed,
    Expired,
}

impl ChannelState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Closed | Self::Expired)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChannelMetadata {
    pub channel_id: Uuid,
    pub manifest: ChannelManifest,
    pub state: ChannelState,
    pub pending_acks: BTreeSet<String>,
    pub rejected_by: Option<String>,
    pub created_at: u64,
    pub closed_at: Option<u64>,
    pub close_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event_type", content = "event_data")]
pub enum Event {
    #[serde(rename = "ag2.channel.invite")]
    Invite(ChannelManifest),
    #[serde(rename = "ag2.channel.invite.ack")]
    Accept,
    #[serde(rename = "ag2.channel.invite.reject")]
    Reject(String),
    #[serde(rename = "ag2.channel.opened")]
    Opened,
    #[serde(rename = "ag2.channel.closed")]
    Closed(String),
    #[serde(rename = "ag2.channel.expired")]
    Expired,
    #[serde(rename = "ag2.msg.text")]
    Text(String),
    #[serde(rename = "ag2.context.set")]
    Context(ContextUpdates),
    #[serde(rename = "ag2.packet")]
    Packet(Packet),
    #[serde(rename = "custom")]
    Custom { name: String, data: Value },
}

impl Event {
    pub fn body(&self) -> Option<&str> {
        match self {
            Self::Text(body) => Some(body),
            Self::Packet(packet) => Some(&packet.body),
            _ => None,
        }
    }

    pub(crate) fn lifecycle(&self) -> bool {
        matches!(
            self,
            Self::Invite(_)
                | Self::Accept
                | Self::Reject(_)
                | Self::Opened
                | Self::Closed(_)
                | Self::Expired
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    /// `None` broadcasts. Senders can always see their own events.
    pub audience: Option<BTreeSet<String>>,
    pub causation_id: Option<Uuid>,
}

impl Address {
    pub fn to(name: impl Into<String>) -> Self {
        Self {
            audience: Some(BTreeSet::from([name.into()])),
            causation_id: None,
        }
    }

    pub fn reply_to(cause: Uuid) -> Self {
        Self {
            audience: None,
            causation_id: Some(cause),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    pub channel_id: Uuid,
    pub envelope_id: Uuid,
    /// Zero-based index in this channel's write-ahead log.
    pub sequence: usize,
    /// Unix time in milliseconds.
    pub created_at: u64,
    pub sender_id: String,
    pub address: Address,
    pub depth: usize,
    #[serde(flatten)]
    pub event: Event,
}

impl Envelope {
    /// Addressing predicate. The caller must separately establish membership.
    pub fn visible_to(&self, name: &str) -> bool {
        self.sender_id == name
            || self
                .address
                .audience
                .as_ref()
                .is_none_or(|a| a.contains(name))
    }
}

/// Snapshot delivered to a registered handler, before the handler's reply.
#[derive(Clone, Debug)]
pub struct Turn {
    pub channel_id: Uuid,
    pub speaker: String,
    pub input: String,
    pub history: Vec<Envelope>,
    pub context: Context,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    Text(String),
    Packet(Packet),
}

impl Reply {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }
}
