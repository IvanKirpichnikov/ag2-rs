use crate::{Event, EventBus, Input, Part, Prompt};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("human input: {0}")]
    HumanInput(#[from] crate::HumanInputError),
    #[error("model provider: {0}")]
    Provider(String),
    #[error("storage: {0}")]
    Storage(String),
    #[error("invalid configuration: {0}")]
    Config(String),
    #[error(transparent)]
    Response(#[from] crate::ResponseError),
    #[error("invalid data: {0}")]
    Data(#[from] serde_json::Error),
    #[error("dependency: {0}")]
    Dependency(String),
    #[error("tool {name} failed: {source}")]
    Tool {
        name: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    #[error("task cancelled")]
    Cancelled,
    #[error("task failed: {0}")]
    Task(String),
    #[error("event delivery: {0}")]
    Delivery(String),
    #[error("unhandled event: {0}")]
    UnsupportedEvent(String),
    #[error("execution limit exceeded: {0:?}")]
    Limit(Limit),
    #[error("approval is required before invoking the tool")]
    ApprovalRequired(Box<crate::PendingApproval>),
    /// A client must supply the results for these calls before this turn can continue.
    #[error("client tool results required")]
    ClientToolsRequired(Vec<ToolCall>),
    #[error("conversation closed")]
    Closed,
    #[error("tool call {0} has no recorded outcome")]
    Unresolved(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Depth,
    ModelCalls,
    ToolCalls,
    Tokens,
    Time,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    #[default]
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Message {
    pub role: Role,
    /// Text projection. For multipart messages providers consume `parts`.
    pub content: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<crate::Input>,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
    pub name: Option<String>,
    pub metadata: Value,
}
impl Message {
    pub fn new(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            content: text.into(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}
impl ToolCall {
    pub fn new(name: impl Into<String>, arguments: Value) -> Self {
        Self {
            id: uuid::Uuid::new_v4().simple().to_string(),
            name: name.into(),
            arguments,
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub output_schema: Option<Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSchema>,
    pub response_schema: Option<Value>,
    pub max_output_tokens: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelResponse {
    /// Text projection, concatenated without separators.
    pub content: String,
    /// Ordered output using the same media types as requests. Empty for
    /// providers that only return the legacy text field.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Input>,
    pub tool_calls: Vec<ToolCall>,
    /// Already executed remotely, never part of the local dispatch queue.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub builtin_results: Vec<crate::builtin::BuiltinResult>,
    pub usage: Usage,
    /// Optional provider counters. Use set_usage to keep the basic counters in sync.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_details: Option<Box<crate::UsageDetails>>,
    pub metadata: Value,
}

impl ModelResponse {
    pub fn from_parts(parts: impl Into<Prompt>) -> Self {
        let parts = parts.into().0;
        Self {
            content: Self::text_of(&parts),
            parts,
            ..Self::default()
        }
    }
    pub fn text_of(parts: &[Input]) -> String {
        parts.iter().filter_map(Input::as_text).collect()
    }
    /// Preserve any plain text received before the first attachment.
    pub fn push_part(&mut self, part: Input) {
        if self.parts.is_empty() && !self.content.is_empty() {
            self.parts.push(Input::text(&self.content));
        }
        if let Some(text) = part.as_text() {
            self.content.push_str(&text);
        }
        self.parts.push(part);
    }
    pub fn into_parts(self) -> Vec<Input> {
        if self.parts.is_empty() && !self.content.is_empty() {
            vec![Input::text(self.content)]
        } else {
            self.parts
        }
    }
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: text.into(),
            ..Self::default()
        }
    }
    pub fn calls(calls: Vec<ToolCall>) -> Self {
        Self {
            tool_calls: calls,
            ..Self::default()
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}
impl Usage {
    pub fn total(self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}
impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, rhs: Self) {
        self.input_tokens = self.input_tokens.saturating_add(rhs.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(rhs.output_tokens);
    }
}

#[derive(Clone, Default)]
pub struct DeltaSink(Option<Destination>);
#[derive(Clone)]
enum Destination {
    Channel(mpsc::Sender<String>),
    Parts(mpsc::Sender<Input>),
    Stream(Arc<dyn EventBus>, String),
}
impl DeltaSink {
    pub fn conversation_id(&self) -> Option<&str> {
        if let Some(Destination::Stream(_, id)) = &self.0 {
            Some(id)
        } else {
            None
        }
    }
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel(capacity);
        (Self(Some(Destination::Channel(tx))), rx)
    }
    /// Receive both text deltas and complete media parts in delivery order.
    /// The original string channel deliberately projects only text.
    pub fn parts_channel(capacity: usize) -> (Self, mpsc::Receiver<Input>) {
        let (tx, rx) = mpsc::channel(capacity);
        (Self(Some(Destination::Parts(tx))), rx)
    }
    pub async fn part(&self, part: Input) -> Result<(), Error> {
        if let Part::Text { content } = &part.part
            && part.metadata.is_empty()
        {
            return self.text(content).await;
        }
        match &self.0 {
            None => Ok(()),
            Some(Destination::Channel(tx)) => {
                if let Some(text) = part.as_text() {
                    tx.send(text.into_owned())
                        .await
                        .map_err(|_| Error::Cancelled)?;
                }
                Ok(())
            }
            Some(Destination::Parts(tx)) => tx.send(part).await.map_err(|_| Error::Cancelled),
            Some(Destination::Stream(bus, id)) => {
                bus.publish(id, Event::PartDelta(Box::new(part))).await
            }
        }
    }
    /// Send a transient server action to event subscribers only.
    pub async fn transient(&self, observation: crate::Observation) -> Result<(), Error> {
        let event = Event::from(observation);
        if !event.is_transient() {
            return Err(Error::Config("expected a transient observation".into()));
        }
        if let Some(Destination::Stream(bus, id)) = &self.0 {
            bus.publish(id, event).await?;
        }
        Ok(())
    }
    pub fn for_stream(bus: Arc<dyn EventBus>, id: impl Into<String>) -> Self {
        Self(Some(Destination::Stream(bus, id.into())))
    }
    pub async fn text(&self, delta: impl Into<String>) -> Result<(), Error> {
        match &self.0 {
            None => Ok(()),
            Some(Destination::Channel(tx)) => {
                tx.send(delta.into()).await.map_err(|_| Error::Cancelled)
            }
            Some(Destination::Parts(tx)) => tx
                .send(Input::text(delta))
                .await
                .map_err(|_| Error::Cancelled),
            Some(Destination::Stream(bus, id)) => {
                bus.publish(id, Event::TextDelta(delta.into())).await
            }
        }
    }
}

#[async_trait]
pub trait Provider: Send + Sync + 'static {
    /// Prepare a model request from the original response contract. Providers
    /// that interpret descriptions as questions can use the separate AG2
    /// description without changing the saved schema or the local decoder.
    fn request_schema(&self, spec: &crate::ResponseSchemaSpec) -> Value {
        spec.json_schema.clone()
    }
    /// Configure a provider-executed tool before wrapping this provider.
    fn builtin(self, tool: impl Into<crate::builtin::BuiltinTool>) -> Result<Self, Error>
    where
        Self: Sized,
    {
        let provider = self
            .model_ref()
            .map_or_else(|| "provider".into(), |m| m.provider);
        Err(Error::Config(format!(
            "{provider} does not support {}",
            tool.into().name()
        )))
    }
    /// Remote files are opt-in. Unsupported operations fail before transport.
    fn files(&self) -> crate::FilesApi {
        crate::FilesApi::unsupported(
            self.model_ref()
                .map_or_else(|| "provider".into(), |m| m.provider),
        )
    }
    /// Public model identity for portable manifests. Omit credentials, URLs
    /// and request parameters. Custom providers can opt out.
    fn model_ref(&self) -> Option<crate::ModelRef> {
        None
    }
    async fn complete(
        &self,
        request: ModelRequest,
        stream: DeltaSink,
    ) -> Result<ModelResponse, Error>;
    /// Certified bound for strict admission, including input and output tokens.
    fn token_bound(&self, _request: &ModelRequest) -> Option<u64> {
        None
    }
}

#[derive(Clone)]
pub struct DynProvider(pub Arc<dyn Provider>);
impl DynProvider {
    pub fn new(provider: impl Provider) -> Self {
        Self(Arc::new(provider))
    }
}
#[async_trait]
impl Provider for DynProvider {
    fn request_schema(&self, spec: &crate::ResponseSchemaSpec) -> Value {
        self.0.request_schema(spec)
    }
    fn files(&self) -> crate::FilesApi {
        self.0.files()
    }
    fn model_ref(&self) -> Option<crate::ModelRef> {
        self.0.model_ref()
    }
    async fn complete(
        &self,
        request: ModelRequest,
        stream: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        self.0.complete(request, stream).await
    }
    fn token_bound(&self, request: &ModelRequest) -> Option<u64> {
        self.0.token_bound(request)
    }
}
