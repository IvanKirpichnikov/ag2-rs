use crate::{Event, EventBus};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("model provider: {0}")]
    Provider(String),
    #[error("storage: {0}")]
    Storage(String),
    #[error("invalid configuration: {0}")]
    Config(String),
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
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    pub metadata: Value,
}

impl ModelResponse {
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
    pub fn for_stream(bus: Arc<dyn EventBus>, id: impl Into<String>) -> Self {
        Self(Some(Destination::Stream(bus, id.into())))
    }
    pub async fn text(&self, delta: impl Into<String>) -> Result<(), Error> {
        match &self.0 {
            None => Ok(()),
            Some(Destination::Channel(tx)) => {
                tx.send(delta.into()).await.map_err(|_| Error::Cancelled)
            }
            Some(Destination::Stream(bus, id)) => {
                bus.publish(id, Event::TextDelta(delta.into())).await
            }
        }
    }
}

#[async_trait]
pub trait Provider: Send + Sync + 'static {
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
