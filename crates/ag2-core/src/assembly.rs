//! Build a model view from a copy of the conversation before each model call.
use crate::{Error, Event, Message, Replay, ReplayPoint, Role, Scope};
use async_trait::async_trait;
use std::{num::NonZeroUsize, sync::Arc};

/// An ephemeral copy. No policy receives write access to the transcript.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Assembly {
    pub prompts: Vec<String>,
    pub events: Vec<Event>,
}
impl Assembly {
    /// Render exactly the messages sent to the model service, including system
    /// instructions. Reject partial tool rounds even after a custom policy.
    pub fn messages(&self) -> Result<Vec<Message>, Error> {
        self.clone().into_messages()
    }
    pub(crate) fn into_messages(self) -> Result<Vec<Message>, Error> {
        let mut messages = if self.events.is_empty() {
            vec![]
        } else {
            let replay = Replay::try_from(self.events)?;
            if matches!(
                replay.point(),
                ReplayPoint::Tools { .. } | ReplayPoint::PendingApproval { .. }
            ) {
                return Err(Error::Config("incomplete tool round in model view".into()));
            }
            Event::messages(replay.events())?
        };
        instructions(&mut messages, &self.prompts);
        Ok(messages)
    }
}

pub(crate) fn instructions(messages: &mut Vec<Message>, prompts: &[String]) {
    let prompt = prompts.join("\n");
    if !prompt.is_empty() {
        messages.insert(0, Message::new(Role::System, prompt));
    }
}

/// Access to the current Froodi request. Standalone previews have no scope.
#[derive(Default)]
pub struct AssemblyContext<'a> {
    pub conversation_id: Option<&'a str>,
    pub agent: Option<&'a str>,
    scope: Option<&'a Scope>,
}
impl<'a> AssemblyContext<'a> {
    pub(crate) fn new(id: &'a str, agent: &'a str, scope: &'a Scope) -> Self {
        Self {
            conversation_id: Some(id),
            agent: Some(agent),
            scope: Some(scope),
        }
    }
    pub async fn get<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        self.scope
            .ok_or_else(|| Error::Dependency("a preview has no request scope".into()))?
            .container
            .get::<T>()
            .await
            .map_err(|e| Error::Dependency(e.to_string()))
    }
}

#[async_trait]
pub trait AssemblyPolicy: Send + Sync + 'static {
    fn name(&self) -> &str;
    async fn apply(&self, view: &mut Assembly, context: &AssemblyContext<'_>) -> Result<(), Error>;
}

#[derive(Clone, Default)]
pub struct Assembler(Vec<Arc<dyn AssemblyPolicy>>);
impl Assembler {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn policy(mut self, policy: impl AssemblyPolicy) -> Self {
        self.push(policy);
        self
    }
    pub(crate) fn push(&mut self, policy: impl AssemblyPolicy) {
        self.0.push(Arc::new(policy));
    }
    pub(crate) fn extend(&mut self, other: &Self) {
        self.0.extend(other.0.iter().cloned());
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// Report potentially unbudgeted injections without reordering policies.
    pub fn validate_order(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for (i, p) in self.0.iter().enumerate() {
            if matches!(p.name(), "sliding_window" | "token_budget") {
                for (j, later) in self.0.iter().enumerate().skip(i + 1) {
                    if matches!(
                        later.name(),
                        "working_memory" | "episodic_memory" | "topic_inbox" | "alert"
                    ) {
                        warnings.push(format!("{} at index {i} runs before {} at index {j}. Later inputs may exceed the budget.",p.name(),later.name()));
                    }
                }
            }
        }
        warnings
    }
    /// Run a standalone preview, without calling a model or executing tools.
    pub async fn assemble(&self, prompts: &[String], events: &[Event]) -> Result<Assembly, Error> {
        self.apply(
            Assembly {
                prompts: prompts.to_vec(),
                events: events.to_vec(),
            },
            &AssemblyContext::default(),
        )
        .await
    }
    pub(crate) async fn apply(
        &self,
        mut view: Assembly,
        context: &AssemblyContext<'_>,
    ) -> Result<Assembly, Error> {
        for policy in &self.0 {
            policy.apply(&mut view, context).await?;
        }
        Ok(view)
    }
}

/// Select conversational events and the tool dispatch records they belong to.
#[derive(Clone, Copy, Default, Debug)]
pub struct ConversationPolicy;
pub(crate) fn conversational(event: &Event) -> bool {
    matches!(
        event,
        Event::ModelRequest(_)
            | Event::CompactionSummary(_)
            | Event::ModelResponse(_)
            | Event::ToolCalls(_)
            | Event::ToolCall(_)
            | Event::ToolResults(_)
            | Event::ToolResult(_)
    )
}
#[async_trait]
impl AssemblyPolicy for ConversationPolicy {
    fn name(&self) -> &str {
        "conversation"
    }
    async fn apply(&self, view: &mut Assembly, _: &AssemblyContext<'_>) -> Result<(), Error> {
        view.events.retain(conversational);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SlidingWindowPolicy {
    max_events: usize,
    transparent: bool,
}
impl SlidingWindowPolicy {
    pub fn new(max_events: usize) -> Self {
        Self {
            max_events,
            transparent: false,
        }
    }
    pub fn transparent(mut self, enabled: bool) -> Self {
        self.transparent = enabled;
        self
    }
}
#[async_trait]
impl AssemblyPolicy for SlidingWindowPolicy {
    fn name(&self) -> &str {
        "sliding_window"
    }
    async fn apply(&self, view: &mut Assembly, _: &AssemblyContext<'_>) -> Result<(), Error> {
        let total = view.events.len();
        if total > self.max_events {
            trim(&mut view.events, total - self.max_events, true);
            if self.transparent {
                view.prompts.push(format!(
                    "[sliding_window] Showing last {} of {total} events.",
                    view.events.len()
                ));
            }
        }
        Ok(())
    }
}

/// Budget for historical events only. An oversized latest message or tool
/// round survives. Use Limits for admission control over actual provider calls.
#[derive(Clone, Copy, Debug)]
pub struct TokenBudgetPolicy {
    max_tokens: usize,
    chars_per_token: NonZeroUsize,
    transparent: bool,
}
impl TokenBudgetPolicy {
    pub fn new(max_tokens: usize) -> Self {
        Self {
            max_tokens,
            chars_per_token: NonZeroUsize::new(4).unwrap(),
            transparent: false,
        }
    }
    pub fn chars_per_token(mut self, n: usize) -> Result<Self, Error> {
        self.chars_per_token = NonZeroUsize::new(n)
            .ok_or_else(|| Error::Config("chars per token must be positive".into()))?;
        Ok(self)
    }
    pub fn transparent(mut self, enabled: bool) -> Self {
        self.transparent = enabled;
        self
    }
    pub fn estimate(&self, event: &Event) -> Result<usize, Error> {
        crate::sizing::estimate(event, self.chars_per_token)
    }
}
#[async_trait]
impl AssemblyPolicy for TokenBudgetPolicy {
    fn name(&self) -> &str {
        "token_budget"
    }
    async fn apply(&self, view: &mut Assembly, _: &AssemblyContext<'_>) -> Result<(), Error> {
        let total = view.events.len();
        let mut remaining = self.max_tokens;
        for (i, event) in view.events.iter().enumerate().rev() {
            let cost = self.estimate(event)?;
            if cost > remaining {
                trim(&mut view.events, (i + 1).min(total - 1), false);
                if self.transparent {
                    view.prompts.push(format!(
                        "[token_budget] Showing {} of {total} events (token budget).",
                        view.events.len()
                    ));
                }
                break;
            }
            remaining -= cost;
        }
        Ok(())
    }
}

pub(crate) fn message(event: &Event) -> bool {
    matches!(
        event,
        Event::ModelRequest(_) | Event::ModelResponse(_) | Event::CompactionSummary(_)
    )
}
fn split_round(events: &[Event]) -> Option<usize> {
    let mut groups = 0;
    for (i, event) in events.iter().enumerate().rev() {
        match event {
            Event::ToolResults(v) => groups += if v["ag2_rs_split"] == true { 2 } else { 1 },
            Event::ModelRequest(v)
                if v["__event__"] == "ag2.events.input_events.DrainedModelRequest" => {}
            Event::ModelRequest(_) => break,
            Event::ModelResponse(_) => return (groups >= 2).then_some(i),
            _ => (),
        }
    }
    None
}

// A prefix cut can orphan only the first retained tool round. The response
// owns the calls (and provider replay metadata). Never count matching IDs
// from a different round as the owner. Widen only if no message survives.
fn trim(events: &mut Vec<Event>, mut cut: usize, keep_split: bool) {
    if keep_split && let Some(start) = split_round(events) {
        cut = cut.min(start);
    }
    if !events[cut..].iter().any(message) {
        cut = events[..cut].iter().rposition(message).unwrap_or_default();
    }
    events.drain(..cut);
    let mut announced = false;
    events.retain(|event| {
        if matches!(event, Event::ModelResponse(_)) {
            announced = true;
        }
        announced || message(event) || !conversational(event)
    });
}
