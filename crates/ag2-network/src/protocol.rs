use std::any::Any;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{ChannelManifest, Context, Envelope, Event, NetworkError, Result};

/// A deterministic, versioned channel protocol. Protocol configuration is
/// serialized with the invite. Replay rebuilds the state by calling `initial`
/// and `apply` on accepted data events. Keep both functions free of I/O.
///
/// The hub checks participants, addressing, lifecycle and permissions first.
/// Check event shape and turn order in `apply`, including for dynamically
/// submitted events that did not pass through `encode`.
pub trait ChannelProtocol: Clone + Send + Sync + Serialize + DeserializeOwned + 'static {
    const NAME: &'static str;
    const VERSION: u32 = 1;
    type State: Clone + Send + Sync + 'static;
    type Message;

    fn initial(&self, manifest: &ChannelManifest) -> Result<Self::State>;
    fn encode(message: Self::Message) -> Event;

    /// Return a close reason to commit a terminal event in the same log batch.
    fn apply(
        &self,
        manifest: &ChannelManifest,
        state: &mut Self::State,
        envelope: &Envelope,
    ) -> Result<Option<String>>;

    fn expected(&self, _state: &Self::State) -> Option<String> {
        None
    }

    fn context(&self, _state: &Self::State) -> Context {
        Context::new()
    }
}

/// Protocols supporting ordinary text turns.
pub trait TextProtocol: ChannelProtocol {}

/// Protocols which determine a single next speaker for [crate::Channel::run].
pub trait OrderedProtocol: TextProtocol {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnState {
    pub turn_count: usize,
    pub last_speaker: Option<String>,
    pub last_envelope: Option<uuid::Uuid>,
    pub expected_next_speaker: Option<String>,
}

impl TurnState {
    pub(crate) fn starting_with(name: &str) -> Self {
        Self {
            expected_next_speaker: Some(name.into()),
            ..Self::default()
        }
    }

    pub(crate) fn advance(&mut self, envelope: &Envelope) -> Result<()> {
        if let Some(expected) = &self.expected_next_speaker
            && expected != &envelope.sender_id
        {
            return Err(NetworkError::OutOfTurn {
                expected: expected.clone(),
                actual: envelope.sender_id.clone(),
            });
        }
        self.turn_count += 1;
        self.last_speaker = Some(envelope.sender_id.clone());
        self.last_envelope = Some(envelope.envelope_id);
        Ok(())
    }
}

fn pair(manifest: &ChannelManifest) -> Result<()> {
    if manifest.participants.len() != 2 {
        return Err(NetworkError::Protocol(format!(
            "{} requires exactly two participants",
            manifest.protocol
        )));
    }
    Ok(())
}

fn text_turn(state: &mut TurnState, envelope: &Envelope) -> Result<bool> {
    match &envelope.event {
        Event::Text(_) => {
            state.advance(envelope)?;
            Ok(true)
        }
        Event::Custom { .. } => Ok(false),
        _ => Err(NetworkError::Protocol(
            "expected text or custom event".into(),
        )),
    }
}

/// Exactly one question from the creator followed by one response.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Consulting;

impl TextProtocol for Consulting {}
impl OrderedProtocol for Consulting {}

impl ChannelProtocol for Consulting {
    const NAME: &'static str = "consulting";
    type State = TurnState;
    type Message = String;

    fn initial(&self, manifest: &ChannelManifest) -> Result<Self::State> {
        pair(manifest)?;
        Ok(TurnState::starting_with(manifest.creator()))
    }

    fn encode(text: String) -> Event {
        Event::Text(text)
    }

    fn apply(
        &self,
        manifest: &ChannelManifest,
        state: &mut TurnState,
        envelope: &Envelope,
    ) -> Result<Option<String>> {
        if text_turn(state, envelope)? {
            if state.turn_count == 2 {
                state.expected_next_speaker = None;
                return Ok(Some("consulting_complete".into()));
            }
            state.expected_next_speaker = Some(manifest.participants[1].clone());
        }
        Ok(None)
    }

    fn expected(&self, state: &TurnState) -> Option<String> {
        state.expected_next_speaker.clone()
    }
}

/// Both participants can speak freely until the channel closes.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct ConversationProtocol;

impl TextProtocol for ConversationProtocol {}

impl ChannelProtocol for ConversationProtocol {
    const NAME: &'static str = "conversation";
    type State = TurnState;
    type Message = String;

    fn initial(&self, manifest: &ChannelManifest) -> Result<Self::State> {
        pair(manifest)?;
        Ok(TurnState::default())
    }

    fn encode(text: String) -> Event {
        Event::Text(text)
    }

    fn apply(
        &self,
        _: &ChannelManifest,
        state: &mut TurnState,
        envelope: &Envelope,
    ) -> Result<Option<String>> {
        text_turn(state, envelope)?;
        Ok(None)
    }
}

/// Participants speak in channel order, wrapping back to the creator.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Discussion;

impl TextProtocol for Discussion {}
impl OrderedProtocol for Discussion {}

impl ChannelProtocol for Discussion {
    const NAME: &'static str = "discussion";
    type State = TurnState;
    type Message = String;

    fn initial(&self, manifest: &ChannelManifest) -> Result<Self::State> {
        Ok(TurnState::starting_with(manifest.creator()))
    }

    fn encode(text: String) -> Event {
        Event::Text(text)
    }

    fn apply(
        &self,
        manifest: &ChannelManifest,
        state: &mut TurnState,
        envelope: &Envelope,
    ) -> Result<Option<String>> {
        if text_turn(state, envelope)? {
            state.expected_next_speaker = Some(manifest.next(&envelope.sender_id).into());
        }
        Ok(None)
    }

    fn expected(&self, state: &TurnState) -> Option<String> {
        state.expected_next_speaker.clone()
    }
}

// Erase the protocol and its state together. Only the matching factory
// constructs this pair. Typed handles check the protocol on conversion.
pub(crate) trait Engine: Send + Sync {
    fn as_any(&self) -> &dyn Any;
    fn copy(&self) -> Box<dyn Engine>;
    fn apply(&mut self, manifest: &ChannelManifest, envelope: &Envelope) -> Result<Option<String>>;
    fn expected(&self) -> Option<String>;
    fn context(&self) -> Context;
}

pub(crate) fn restore<P: ChannelProtocol>(manifest: &ChannelManifest) -> Result<Box<dyn Engine>> {
    let protocol: P = serde_json::from_value(manifest.config.clone())?;
    let state = protocol.initial(manifest)?;
    Ok(Box::new((protocol, state)))
}

impl<P: ChannelProtocol> Engine for (P, P::State) {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn copy(&self) -> Box<dyn Engine> {
        Box::new(self.clone())
    }

    fn apply(&mut self, manifest: &ChannelManifest, envelope: &Envelope) -> Result<Option<String>> {
        self.0.apply(manifest, &mut self.1, envelope)
    }

    fn expected(&self) -> Option<String> {
        self.0.expected(&self.1)
    }

    fn context(&self) -> Context {
        self.0.context(&self.1)
    }
}
