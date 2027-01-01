use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    ChannelManifest, ChannelProtocol, Context, Envelope, Event, NetworkError, OrderedProtocol,
    Result, TextProtocol, TurnState,
};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextUpdates {
    pub set: Context,
    pub delete: Vec<String>,
}

impl ContextUpdates {
    pub fn set(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.set.insert(key.into(), value.into());
        self
    }

    pub fn delete(mut self, key: impl Into<String>) -> Self {
        self.delete.push(key.into());
        self
    }

    fn apply(&self, context: &mut Context) {
        context.extend(self.set.clone());
        for key in &self.delete {
            context.remove(key);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Routing {
    #[default]
    Text,
    /// Route using a matching [Condition::ToolCalled] transition.
    Tool {
        tool: String,
    },
    /// A resolved handoff takes precedence over static graph routing.
    Handoff {
        target: String,
        reason: String,
    },
    Finish {
        reason: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Packet {
    pub body: String,
    pub routing: Routing,
    pub context_updates: ContextUpdates,
}

impl Packet {
    pub fn new(body: impl Into<String>) -> Self {
        Self {
            body: body.into(),
            ..Self::default()
        }
    }

    pub fn route(mut self, routing: Routing) -> Self {
        self.routing = routing;
        self
    }

    pub fn updates(mut self, updates: ContextUpdates) -> Self {
        self.context_updates = updates;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    Always,
    FromSpeaker(String),
    ToolCalled(String),
    ContextEquals {
        key: String,
        value: Value,
    },
    /// One-based turn number. This lets a sequence revisit the same speaker.
    Turn(usize),
}

impl Condition {
    fn matches(&self, state: &WorkflowState, routing: &Routing) -> bool {
        match self {
            Self::Always => true,
            Self::FromSpeaker(name) => state.turns.last_speaker.as_ref() == Some(name),
            Self::ToolCalled(name) => matches!(routing, Routing::Tool { tool } if tool == name),
            Self::ContextEquals { key, value } => {
                state.context.get(key).unwrap_or(&Value::Null) == value
            }
            Self::Turn(turn) => state.turns.turn_count == *turn,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Agent(String),
    RoundRobin,
    Stay,
    RevertToInitiator,
    Terminate(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Transition {
    pub when: Condition,
    pub then: Target,
    pub priority: i32,
}

impl Transition {
    pub fn new(when: Condition, then: Target) -> Self {
        Self {
            when,
            then,
            priority: 0,
        }
    }

    pub fn priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }
}

/// Rules are evaluated by ascending priority and then insertion order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransitionGraph {
    pub initial_speaker: String,
    pub transitions: Vec<Transition>,
    pub default_target: Target,
    pub max_turns: Option<usize>,
}

impl TransitionGraph {
    pub fn new(initial_speaker: impl Into<String>) -> Self {
        Self {
            initial_speaker: initial_speaker.into(),
            transitions: vec![],
            default_target: Target::Terminate("after_work".into()),
            max_turns: None,
        }
    }

    pub fn sequence(steps: impl IntoIterator<Item = impl Into<String>>) -> Result<Self> {
        let mut steps = steps.into_iter().map(Into::into);
        let first = steps
            .next()
            .ok_or_else(|| NetworkError::Protocol("empty workflow sequence".into()))?;
        let mut graph = Self::new(first).otherwise(Target::Terminate("sequence_complete".into()));
        for (i, step) in steps.enumerate() {
            graph
                .transitions
                .push(Transition::new(Condition::Turn(i + 1), Target::Agent(step)));
        }
        graph.max_turns = Some(graph.transitions.len() + 1);
        Ok(graph)
    }

    /// The rotation follows channel participant order.
    pub fn round_robin(initial_speaker: impl Into<String>) -> Self {
        Self::new(initial_speaker).otherwise(Target::RoundRobin)
    }

    pub fn transition(mut self, transition: Transition) -> Self {
        self.transitions.push(transition);
        self
    }

    pub fn otherwise(mut self, target: Target) -> Self {
        self.default_target = target;
        self
    }

    pub fn max_turns(mut self, count: usize) -> Self {
        self.max_turns = Some(count);
        self
    }

    fn validate(&self, manifest: &ChannelManifest) -> Result<()> {
        manifest.require_member(&self.initial_speaker)?;
        if self.max_turns == Some(0) {
            return Err(NetworkError::Protocol("max_turns must be positive".into()));
        }
        for rule in &self.transitions {
            if let Condition::FromSpeaker(name) = &rule.when {
                manifest.require_member(name)?;
            }
        }
        for target in self
            .transitions
            .iter()
            .map(|t| &t.then)
            .chain([&self.default_target])
        {
            if let Target::Agent(name) = target {
                manifest.require_member(name)?;
            }
        }
        Ok(())
    }

    fn select(&self, state: &WorkflowState, routing: &Routing) -> Target {
        match routing {
            Routing::Handoff { target, .. } => Target::Agent(target.clone()),
            Routing::Finish { reason } => Target::Terminate(reason.clone()),
            _ => self
                .transitions
                .iter()
                .filter(|rule| rule.when.matches(state, routing))
                .min_by_key(|rule| rule.priority)
                .map_or(&self.default_target, |rule| &rule.then)
                .clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkflowState {
    pub turns: TurnState,
    pub context: Context,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Workflow {
    pub graph: TransitionGraph,
    #[serde(default)]
    pub context: Context,
}

impl Workflow {
    pub fn new(graph: TransitionGraph) -> Self {
        Self {
            graph,
            context: Context::new(),
        }
    }

    pub fn with_context(mut self, context: Context) -> Self {
        self.context = context;
        self
    }
}

impl TextProtocol for Workflow {}
impl OrderedProtocol for Workflow {}

impl ChannelProtocol for Workflow {
    const NAME: &'static str = "workflow";
    type State = WorkflowState;
    type Message = Packet;

    fn initial(&self, manifest: &ChannelManifest) -> Result<Self::State> {
        self.graph.validate(manifest)?;
        Ok(WorkflowState {
            turns: TurnState::starting_with(&self.graph.initial_speaker),
            context: self.context.clone(),
        })
    }

    fn encode(packet: Packet) -> Event {
        Event::Packet(packet)
    }

    fn apply(
        &self,
        manifest: &ChannelManifest,
        state: &mut WorkflowState,
        envelope: &Envelope,
    ) -> Result<Option<String>> {
        let routing = match &envelope.event {
            Event::Context(updates) => {
                updates.apply(&mut state.context);
                return Ok(None);
            }
            Event::Custom { .. } => return Ok(None),
            Event::Text(_) => &Routing::Text,
            Event::Packet(packet) => {
                packet.context_updates.apply(&mut state.context);
                &packet.routing
            }
            _ => return Err(NetworkError::Protocol("invalid workflow event".into())),
        };
        state.turns.advance(envelope)?;
        let speaker = &envelope.sender_id;
        let next = match self.graph.select(state, routing) {
            Target::Terminate(reason) => {
                state.turns.expected_next_speaker = None;
                return Ok(Some(reason));
            }
            Target::Agent(name) => {
                manifest.require_member(&name)?;
                name
            }
            Target::RevertToInitiator => manifest.creator().into(),
            Target::Stay => speaker.clone(),
            Target::RoundRobin => manifest.next(speaker).into(),
        };
        if self
            .graph
            .max_turns
            .is_some_and(|max| state.turns.turn_count >= max)
        {
            state.turns.expected_next_speaker = None;
            return Ok(Some("max_turns".into()));
        }
        state.turns.expected_next_speaker = Some(next);
        Ok(None)
    }

    fn expected(&self, state: &WorkflowState) -> Option<String> {
        state.turns.expected_next_speaker.clone()
    }

    fn context(&self, state: &WorkflowState) -> Context {
        state.context.clone()
    }
}
