//! AG2 audit records are data, never instructions to the local model or tools.
use crate::{Error, Event, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Common task identity and lossless provider- or phase-specific fields.
/// `fields.get("result")` distinguishes a missing result from JSON null.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskInfo {
    pub task_id: String,
    pub agent_name: String,
    pub objective: String,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

impl std::fmt::Debug for TaskInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskInfo")
            .field("task_id", &self.task_id)
            .field("agent_name", &self.agent_name)
            .finish_non_exhaustive()
    }
}

/// A routed record. The original envelope is retained without dispatching
/// its contents or attempting to resolve Python class names.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Delegation {
    pub task_id: String,
    pub path: Vec<String>,
    pub agent_name: String,
    pub inner: Value,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}
impl Delegation {
    pub fn source_event(&self) -> Result<Event, Error> {
        Ok(Event::deserialize(&self.inner)?)
    }
}
impl std::fmt::Debug for Delegation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Delegation")
            .field("task_id", &self.task_id)
            .field("path", &self.path)
            .field("agent_name", &self.agent_name)
            .finish_non_exhaustive()
    }
}

/// Lifecycle notifications for history, knowledge and logging.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct MaintenanceInfo {
    pub agent: String,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}
impl std::fmt::Debug for MaintenanceInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaintenanceInfo")
            .field("agent", &self.agent)
            .finish_non_exhaustive()
    }
}

/// Provider-executed call with lossless AG2 event fields.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct BuiltinCallInfo {
    pub id: String,
    pub name: String,
    pub arguments: String,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}
impl std::fmt::Debug for BuiltinCallInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltinCallInfo")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Provider-executed result with lossless AG2 event fields.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct BuiltinResultInfo {
    pub parent_id: String,
    pub result: Value,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}
impl std::fmt::Debug for BuiltinResultInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltinResultInfo")
            .field("id", &self.parent_id)
            .finish_non_exhaustive()
    }
}

/// Ephemeral output of a hosted shell. The same indices group chunks with
/// the corresponding command in the terminal response.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ShellChunk {
    pub output_index: u64,
    pub command_index: u64,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}
impl ShellChunk {
    pub fn new(output_index: u64, command_index: u64) -> Self {
        let mut fields = Map::new();
        fields.insert("created_at".into(), json!(crate::event::now()));
        Self {
            output_index,
            command_index,
            fields,
        }
    }
}
impl std::fmt::Debug for ShellChunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellChunk")
            .field("output_index", &self.output_index)
            .field("command_index", &self.command_index)
            .finish_non_exhaustive()
    }
}

/// Model-run, maintenance and delegation observations in AG2 1.4.5.
/// Archive fields may contain private Python exception messages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "__event__")]
pub enum Observation {
    #[serde(rename = "ag2.config.openai.events.OpenAIShellCommandChunk")]
    ShellCommandChunk(ShellChunk),
    #[serde(rename = "ag2.config.openai.events.OpenAIShellOutputChunk")]
    ShellOutputChunk(ShellChunk),
    #[serde(rename = "ag2.events.tool_events.BuiltinToolCallEvent")]
    BuiltinToolCall(BuiltinCallInfo),
    #[serde(rename = "ag2.events.tool_events.BuiltinToolResultEvent")]
    BuiltinToolResult(BuiltinResultInfo),
    #[serde(rename = "ag2.config.openai.events.OpenAIServerToolCallEvent")]
    OpenAIServerToolCall(BuiltinCallInfo),
    #[serde(rename = "ag2.config.openai.events.OpenAIServerToolResultEvent")]
    OpenAIServerToolResult(BuiltinResultInfo),
    #[serde(rename = "ag2.config.gemini.events.GeminiServerToolCallEvent")]
    GeminiServerToolCall(BuiltinCallInfo),
    #[serde(rename = "ag2.config.gemini.events.GeminiServerToolResultEvent")]
    GeminiServerToolResult(BuiltinResultInfo),
    #[serde(rename = "ag2.config.anthropic.events.AnthropicServerToolCallEvent")]
    AnthropicServerToolCall(BuiltinCallInfo),
    #[serde(rename = "ag2.config.anthropic.events.AnthropicServerToolResultEvent")]
    AnthropicServerToolResult(BuiltinResultInfo),
    #[serde(rename = "ag2.config.anthropic.events.AnthropicServerToolCallObservation")]
    AnthropicServerToolCallObservation(BuiltinCallInfo),
    #[serde(rename = "ag2.config.anthropic.events.AnthropicServerToolResultObservation")]
    AnthropicServerToolResultObservation(BuiltinResultInfo),
    #[serde(rename = "ag2.events.lifecycle.ObserverStarted")]
    ObserverStarted {
        name: String,
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
    #[serde(rename = "ag2.events.lifecycle.ObserverCompleted")]
    ObserverCompleted {
        name: String,
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
    #[serde(rename = "ag2.events.lifecycle.CompactionStarted")]
    CompactionStarted(MaintenanceInfo),
    #[serde(rename = "ag2.events.lifecycle.CompactionCompleted")]
    CompactionCompleted(MaintenanceInfo),
    #[serde(rename = "ag2.events.lifecycle.CompactionFailed")]
    CompactionFailed(MaintenanceInfo),
    #[serde(rename = "ag2.events.lifecycle.AggregationStarted")]
    AggregationStarted(MaintenanceInfo),
    #[serde(rename = "ag2.events.lifecycle.AggregationCompleted")]
    AggregationCompleted(MaintenanceInfo),
    #[serde(rename = "ag2.events.lifecycle.AggregationFailed")]
    AggregationFailed(MaintenanceInfo),
    #[serde(rename = "ag2.events.lifecycle.AggregationCheckpoint")]
    AggregationCheckpoint {
        pending_call_ids: Vec<String>,
        work_events_before: u64,
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
    #[serde(rename = "ag2.events.lifecycle.EventLogFailed")]
    EventLogFailed(MaintenanceInfo),
    #[serde(rename = "ag2.events.task_events.TaskStarted")]
    TaskStarted(TaskInfo),
    #[serde(rename = "ag2.events.task_events.TaskProgress")]
    TaskProgress(TaskInfo),
    #[serde(rename = "ag2.events.task_events.TaskCompleted")]
    TaskCompleted(TaskInfo),
    #[serde(rename = "ag2.events.task_events.TaskFailed")]
    TaskFailed(TaskInfo),
    #[serde(rename = "ag2.events.task_events.TaskExpired")]
    TaskExpired(TaskInfo),
    #[serde(rename = "ag2.events.task_events.TaskCancelled")]
    TaskCancelled(TaskInfo),
    #[serde(rename = "ag2.events.delegation.ChildEvent")]
    Child(Delegation),
    #[serde(rename = "ag2.events.delegation.TransientChildEvent")]
    TransientChild(Delegation),
    #[serde(rename = "ag2.events.delegation.DownEvent")]
    Down(Delegation),
    #[serde(rename = "ag2.events.delegation.TransientDownEvent")]
    TransientDown(Delegation),
    #[serde(rename = "ag2.events.delegation.DeliveryFailed")]
    DeliveryFailed {
        reason: String,
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
}

impl Observation {
    /// Read a server result without interpreting it as local work.
    pub fn builtin_result(&self) -> Option<&BuiltinResultInfo> {
        match self {
            Self::BuiltinToolResult(info)
            | Self::OpenAIServerToolResult(info)
            | Self::GeminiServerToolResult(info)
            | Self::AnthropicServerToolResult(info)
            | Self::AnthropicServerToolResultObservation(info) => Some(info),
            _ => None,
        }
    }
}

impl From<Observation> for Event {
    fn from(value: Observation) -> Self {
        Self::Observation(Box::new(value))
    }
}

impl TaskInfo {
    pub(crate) fn for_run(agent_name: &str, task_id: &str) -> Self {
        let mut fields = Map::new();
        fields.insert("created_at".into(), json!(crate::event::now()));
        fields.insert("path".into(), json!([]));
        Self {
            task_id: task_id.into(),
            agent_name: agent_name.into(),
            objective: agent_name.into(),
            fields,
        }
    }
    pub(crate) fn started(mut self, task: &crate::TaskMetadata) -> Observation {
        self.fields.insert(
            "spec".into(),
            json!({
                "__dataclass__":"ag2.task.TaskSpec","data":task.spec
            }),
        );
        self.fields.insert(
            "parent_tool_call_id".into(),
            json!(task.parent_tool_call_id),
        );
        self.fields
            .insert("expires_at".into(), json!(task.expires_at));
        Observation::TaskStarted(self)
    }
    pub(crate) fn completed(
        mut self,
        stream: uuid::Uuid,
        body: Value,
        usage: Usage,
    ) -> Observation {
        self.fields.insert("result".into(), body);
        self.fields
            .insert("task_stream".into(), json!({"__uuid__":stream}));
        self.fields
            .insert("usage".into(), crate::event::usage_record(usage));
        Observation::TaskCompleted(self)
    }
    pub(crate) fn ended(mut self, error: &Error) -> Observation {
        if matches!(error, Error::Cancelled) {
            self.fields.insert("reason".into(), json!("cancelled"));
            return Observation::TaskCancelled(self);
        }
        if matches!(error, Error::Limit(crate::Limit::Time)) {
            return Observation::TaskExpired(self);
        }
        let message = match error {
            _ if crate::human::input_failure(error).is_some() => {
                "Required human input was unavailable."
            }
            Error::Provider(_) => "Model request failed",
            Error::Limit(_) => "Run limit reached",
            _ => "Agent run failed",
        };
        self.fields.insert(
            "error".into(),
            json!({"__exception__":"RuntimeError","message":message}),
        );
        Observation::TaskFailed(self)
    }
}
