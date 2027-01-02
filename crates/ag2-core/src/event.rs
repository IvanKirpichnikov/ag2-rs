//! AG2 1.4.5 JSON event envelopes. Unknown fields and tags survive a round trip.
use crate::{
    BinaryInput, BinaryType, Error, Input, Message, ModelResponse, Observation, Part, Prompt, Role,
    ToolCall, ToolResult, Usage,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "event_output.rs"]
mod output;
pub(crate) use output::output_cost;

pub(crate) fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

pub(crate) fn usage_record(usage: Usage) -> Value {
    crate::UsageDetails::from(usage).wire()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolFailureKind {
    Execution,
    NotFound,
}

fn failure_kind(record: &Value) -> Option<ToolFailureKind> {
    match record["__event__"].as_str()? {
        "ag2.events.tool_events.ToolErrorEvent" => Some(ToolFailureKind::Execution),
        "ag2.events.tool_events.ToolNotFoundEvent" => Some(ToolFailureKind::NotFound),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Value", into = "Value")]
pub enum Event {
    ModelRequest(Value),
    ModelResponse(Value),
    CompactionSummary(Box<crate::CompactionSummary>),
    /// A source-level accounting record. Never forwarded to the model.
    Usage(Value),
    ToolCalls(Value),
    ToolCall(Value),
    ToolResult(Value),
    ToolResults(Value),
    TextDelta(String),
    /// Transient non-text or annotated model output. The durable copy lives in ModelResponse.
    PartDelta(Box<Input>),
    /// A Python text chunk with additional fields that must survive storage.
    TextChunk(Value),
    Observation(Box<Observation>),
    PendingApproval {
        id: String,
        calls: Vec<ToolCall>,
    },
    Unknown(Value),
}
impl TryFrom<Value> for Event {
    type Error = String;
    fn try_from(v: Value) -> Result<Self, String> {
        let kind = v["__event__"].as_str().ok_or("missing __event__ tag")?;
        Ok(match kind {
            "ag2.events.input_events.ModelRequest"
            | "ag2.events.input_events.DrainedModelRequest" => Self::ModelRequest(v),
            "ag2.events.types.ModelResponse" => Self::ModelResponse(v),
            "ag2.compact.CompactionSummary" => {
                let mut data = v.clone();
                data.as_object_mut().unwrap().remove("__event__");
                match serde_json::from_value(data) {
                    Ok(summary) => Self::CompactionSummary(summary),
                    Err(_) => Self::Unknown(v),
                }
            }
            "ag2.events.types.UsageEvent" => Self::Usage(v),
            "ag2.events.tool_events.ToolCallsEvent" => Self::ToolCalls(v),
            "ag2.events.tool_events.ToolCallEvent" => Self::ToolCall(v),
            "ag2.events.tool_events.ToolResultEvent"
            | "ag2.events.tool_events.ToolErrorEvent"
            | "ag2.events.tool_events.ToolNotFoundEvent" => Self::ToolResult(v),
            "ag2.events.tool_events.ToolResultsEvent" => Self::ToolResults(v),
            "ag2_rs.PartDelta" if v.as_object().is_some_and(|o| o.len() == 2) => Self::PartDelta(
                Box::new(Input::from_event(&v["part"]).map_err(|e| e.to_string())?),
            ),
            "ag2.events.types.ModelMessageChunk" => {
                let content = v["content"].as_str().ok_or("expected string delta")?;
                if v.as_object().is_some_and(|obj| {
                    obj.keys()
                        .any(|k| !matches!(k.as_str(), "__event__" | "content" | "created_at"))
                }) {
                    Self::TextChunk(v)
                } else {
                    Self::TextDelta(content.into())
                }
            }
            "ag2_rs.PendingApproval" if v.as_object().is_some_and(|o| o.len() == 3) => {
                let calls: Vec<ToolCall> =
                    serde_json::from_value(v["calls"].clone()).map_err(|e| e.to_string())?;
                if json!(calls) != v["calls"] {
                    // A future approval format must never authorize a reduced set of arguments.
                    return Ok(Self::Unknown(v));
                }
                Self::PendingApproval {
                    id: v["id"].as_str().ok_or("missing approval id")?.into(),
                    calls,
                }
            }
            _ if kind.starts_with("ag2.events.tool_events.Builtin")
                || kind.starts_with("ag2.config.")
                || kind.starts_with("ag2.events.lifecycle.")
                || kind.starts_with("ag2.events.task_events.")
                || kind.starts_with("ag2.events.delegation.") =>
            {
                match Observation::deserialize(&v) {
                    Ok(observation) => observation.into(),
                    Err(_) => Self::Unknown(v),
                }
            }
            _ => Self::Unknown(v),
        })
    }
}
impl From<Event> for Value {
    fn from(event: Event) -> Value {
        match event {
            Event::ModelRequest(v)
            | Event::ModelResponse(v)
            | Event::Usage(v)
            | Event::ToolCalls(v)
            | Event::ToolCall(v)
            | Event::ToolResult(v)
            | Event::ToolResults(v)
            | Event::TextChunk(v)
            | Event::Unknown(v) => v,
            Event::Observation(observation) => json!(observation),
            Event::CompactionSummary(summary) => {
                let mut value = json!(summary);
                value["__event__"] = json!("ag2.compact.CompactionSummary");
                value
            }
            Event::PartDelta(input) => {
                json!({"__event__":"ag2_rs.PartDelta","part":input.to_event()})
            }
            Event::TextDelta(text) => {
                json!({"__event__":"ag2.events.types.ModelMessageChunk","content":text,"created_at":now()})
            }
            Event::PendingApproval { id, calls } => {
                json!({"__event__":"ag2_rs.PendingApproval","id":id,"calls":calls})
            }
        }
    }
}
impl Event {
    /// Stream-only notifications must not be copied into a parent's history.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::TextChunk(_) | Self::TextDelta(_) | Self::PartDelta(_)
        ) || matches!(self,Self::Observation(o) if matches!(o.as_ref(), Observation::ShellCommandChunk(_) | Observation::ShellOutputChunk(_) |
            Observation::TransientChild(_) | Observation::TransientDown(_)))
    }
    pub fn request(inputs: impl Into<Prompt>) -> Self {
        let parts = inputs
            .into()
            .0
            .iter()
            .map(Input::to_event)
            .collect::<Vec<_>>();
        Self::ModelRequest(json!({"__event__":"ag2.events.input_events.ModelRequest",
            "created_at":now(),"origin":"user","starts_turn":true,"parts":parts}))
    }
    pub fn inputs(&self) -> Result<Vec<Input>, Error> {
        match self {
            Self::ModelRequest(v) => inputs(v),
            Self::ToolResult(v) => Ok(tool_result(v)?.parts),
            _ => Ok(Vec::new()),
        }
    }
    /// Get typed parts from a complete response or an individual stream update.
    pub fn output_parts(&self) -> Result<Vec<Input>, Error> {
        match self {
            Self::ModelResponse(v) => output::decode(v),
            Self::PartDelta(part) => Ok(vec![part.as_ref().clone()]),
            Self::TextDelta(text) => Ok(vec![Input::text(text)]),
            Self::TextChunk(raw) => Ok(vec![Input::text(field(raw, "content")?)]),
            _ => Err(Error::Config("expected model output".into())),
        }
    }
    pub fn tool_failure(&self) -> Option<ToolFailureKind> {
        if let Self::ToolResult(v) = self {
            failure_kind(v)
        } else {
            None
        }
    }

    pub fn response(r: &ModelResponse) -> Self {
        let calls:Vec<_>=r.tool_calls.iter().map(|c|json!({
            "__event__":"ag2.events.tool_events.ToolCallEvent", "id":c.id, "name":c.name,"arguments":c.arguments.to_string(),
            "created_at":now(),"vendor_metadata":{},"source":null})).collect();
        let (message, files) = output::encode(r);
        let mut v = json!({"__event__":"ag2.events.types.ModelResponse","created_at":now(),"message":message,
            "tool_calls":{"__event__":"ag2.events.tool_events.ToolCallsEvent","created_at":now(),"calls":calls},
            "usage":r.counters().wire(),
            "response_force":false,"files":files,"model":null,"provider":null,"finish_reason":null,"response_id":null});
        if !r.metadata.is_null() {
            for field in ["provider", "model", "finish_reason", "response_id"] {
                if r.metadata[field].is_string() {
                    v[field] = r.metadata[field].clone();
                }
            }
            v["ag2_rs_metadata"] = r.metadata.clone();
        }
        Self::ModelResponse(v)
    }
    pub fn result(call: &ToolCall, result: impl Into<ToolResult>) -> Self {
        let output = result.into();

        Self::ToolResult(json!({
            "__event__":"ag2.events.tool_events.ToolResultEvent","created_at":now(),
            "parent_id":call.id,"name":call.name,"result":result_data(&output)
        }))
    }
    pub(crate) fn builtin(action: &crate::builtin::BuiltinResult) -> [Event; 2] {
        let call = crate::BuiltinCallInfo {
            id: action.id.clone(),
            name: action.name.clone(),
            arguments: action.arguments.to_string(),
            fields: [
                ("created_at".into(), json!(now())),
                ("vendor_metadata".into(), json!({})),
                ("source".into(), Value::Null),
            ]
            .into_iter()
            .collect(),
        };
        let result = crate::BuiltinResultInfo {
            parent_id: action.id.clone(),
            result: result_data(&action.result),
            fields: [
                ("created_at".into(), json!(now())),
                ("name".into(), json!(action.name)),
            ]
            .into_iter()
            .collect(),
        };
        [
            Observation::BuiltinToolCall(call).into(),
            Observation::BuiltinToolResult(result).into(),
        ]
    }
    /// Read the first final result in model call order, including on recovery.
    pub(crate) fn final_reply(&self) -> Result<Option<(String, Value, Event)>, Error> {
        let Self::ToolResults(v) = self else {
            return Ok(None);
        };
        for entry in v["results"].as_array().into_iter().flatten() {
            if entry["__event__"] != "ag2.events.tool_events.ToolResultEvent"
                || entry["result"]["data"]["final"] != true
            {
                continue;
            }
            let result = tool_result(entry)?;
            if let Some(body) = result.final_body()? {
                let mut event = Self::response(&ModelResponse::text(&body));
                if let Self::ModelResponse(v) = &mut event {
                    v["response_force"] = Value::Bool(true);
                    v["message"]["metadata"] = escape(&Value::Object(result.metadata.clone()));
                }
                return Ok(Some((body, Value::Object(result.metadata), event)));
            }
        }
        Ok(None)
    }
    /// Decode the parts of an individual tool result, including a redacted error.
    pub fn tool_output(&self) -> Result<ToolResult, Error> {
        match self {
            Self::ToolResult(v) => tool_result(v),
            Self::Observation(o) => o
                .builtin_result()
                .ok_or_else(|| Error::Config("expected a tool result".into()))
                .and_then(|info| decode_result(&info.result["data"])),
            _ => Err(Error::Config("expected a tool result".into())),
        }
    }
    pub fn results(events: &[Event]) -> Self {
        Self::ToolResults(
            json!({"__event__":"ag2.events.tool_events.ToolResultsEvent","created_at":now(),"results":events}),
        )
    }
    /// Journal the response and its announcements as one append. Preserve the
    /// timestamps and provider metadata of the original call records.
    pub(crate) fn with_announcements(self) -> Result<Vec<Event>, Error> {
        let Self::ModelResponse(v) = &self else {
            return Err(Error::Config("expected model response".into()));
        };
        let batch = v["tool_calls"].clone();
        let calls = batch["calls"]
            .as_array()
            .ok_or_else(|| Error::Provider("missing tool calls".into()))?
            .clone();
        let mut events = Vec::with_capacity(calls.len() + 2);
        events.push(self);
        events.push(Self::ToolCalls(batch));
        events.extend(calls.into_iter().map(Self::ToolCall));
        Ok(events)
    }

    pub fn calls(&self) -> Result<Vec<ToolCall>, Error> {
        let v = match self {
            Self::ModelResponse(v) => &v["tool_calls"],
            Self::ToolCalls(v) => v,
            _ => return Ok(vec![]),
        };
        if v["__event__"] != "ag2.events.tool_events.ToolCallsEvent" {
            return Err(Error::Config("missing tool call batch".into()));
        }
        v["calls"]
            .as_array()
            .ok_or_else(|| Error::Config("missing tool calls".into()))?
            .iter()
            .map(parse_call)
            .collect()
    }
    /// Basic response counters. Use UsageReport to aggregate a transcript.
    pub fn usage(&self) -> Usage {
        if matches!(self, Self::ModelResponse(_)) {
            self.usage_details()
                .ok()
                .flatten()
                .unwrap_or_default()
                .basic()
        } else {
            Usage::default()
        }
    }
    pub fn messages(events: &[Event]) -> Result<Vec<Message>, Error> {
        let mut messages = vec![];
        for event in events {
            match event {
                Event::CompactionSummary(summary) => {
                    messages.push(Message::new(
                        Role::User,
                        format!("[Summary of earlier conversation]\n{}", summary.summary),
                    ));
                }
                Event::ModelRequest(v) => {
                    messages.push(Message::from_parts(Role::User, inputs(v)?));
                }
                Event::ModelResponse(v) => {
                    let parts = event.output_parts()?;
                    let mut msg = Message::new(Role::Assistant, ModelResponse::text_of(&parts));
                    if !matches!(parts.as_slice(), [Input {part:Part::Text {..},metadata}] if metadata.is_empty())
                    {
                        msg.parts = parts;
                    }
                    msg.tool_calls = event.calls()?;
                    msg.metadata = v["ag2_rs_metadata"].clone();
                    messages.push(msg);
                }
                Event::ToolResults(v) => {
                    for r in v["results"]
                        .as_array()
                        .ok_or_else(|| Error::Config("missing tool results".into()))?
                    {
                        let output = tool_result(r)?;
                        let mut msg = Message::from_parts(Role::Tool, output.parts);
                        msg.tool_call_id = Some(field(r, "parent_id")?.into());
                        msg.name = r["name"].as_str().map(String::from);
                        if !output.metadata.is_empty() {
                            msg.metadata = Value::Object(output.metadata);
                        }
                        if failure_kind(r).is_some() {
                            msg.metadata["is_error"] = Value::Bool(true);
                        }
                        messages.push(msg);
                    }
                }
                Event::Unknown(v) => {
                    return Err(Error::UnsupportedEvent(v["__event__"].to_string()));
                }
                _ => {}
            }
        }
        Ok(messages)
    }
}
pub(crate) fn parse_call(c: &Value) -> Result<ToolCall, Error> {
    if c["__event__"] != "ag2.events.tool_events.ToolCallEvent" || !c["outer_call_id"].is_null() {
        return Err(Error::Config("invalid or nested tool call".into()));
    }
    Ok(ToolCall {
        id: field(c, "id")?.into(),
        name: field(c, "name")?.into(),
        arguments: serde_json::from_str(field(c, "arguments")?)?,
    })
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str, Error> {
    v[key]
        .as_str()
        .ok_or_else(|| Error::Config(format!("missing or invalid {key}")))
}
impl Input {
    /// Serialize a single input using the AG2 Python event envelope.
    pub fn to_event(&self) -> Value {
        let kind = |kind: BinaryType| json!({"__enum__":"ag2.events.input_events.BinaryType","value":kind});
        let mut part = match &self.part {
            Part::Text { content } => {
                json!({"__event__":"ag2.events.input_events.TextInput","content":content})
            }
            Part::Data { data } => {
                json!({"__event__":"ag2.events.input_events.DataInput","data":escape(data)})
            }
            Part::Url { url, kind: k } => {
                json!({"__event__":"ag2.events.input_events.UrlInput","url":url,"kind":kind(*k)})
            }
            Part::FileId { file_id, filename } => {
                json!({"__event__":"ag2.events.input_events.FileIdInput","file_id":file_id,"filename":filename})
            }
            Part::Binary(b) => json!({
                "__event__":"ag2.events.input_events.BinaryInput",
                "kind":kind(b.kind), "media_type":b.media_type,
                "vendor_metadata":escape(&Value::Object(b.vendor_metadata.clone())),
                "data":{"__bytes__":b.base64()},
            }),
        };
        part["metadata"] = escape(&Value::Object(self.metadata.clone()));
        part["created_at"] = json!(now());
        part
    }

    pub fn from_event(part: &Value) -> Result<Self, Error> {
        let kind = || -> Result<BinaryType, Error> {
            let raw = &part["kind"];
            if raw.is_object() && raw["__enum__"] != "ag2.events.input_events.BinaryType" {
                return Err(Error::Config("invalid input kind".into()));
            }
            Ok(serde_json::from_value(
                raw.get("value").unwrap_or(raw).clone(),
            )?)
        };
        let mut input = match field(part, "__event__")? {
            "ag2.events.input_events.TextInput" => Self::text(field(part, "content")?),
            "ag2.events.input_events.DataInput" => Self::data(unescape(
                part.get("data")
                    .ok_or_else(|| Error::Config("missing input data".into()))?,
            )),
            "ag2.events.input_events.UrlInput" => Self::url(kind()?, field(part, "url")?),
            "ag2.events.input_events.FileIdInput" => Self::file_id(
                field(part, "file_id")?,
                serde_json::from_value(part["filename"].clone())?,
            ),
            "ag2.events.input_events.BinaryInput" => {
                let data = STANDARD
                    .decode(field(&part["data"], "__bytes__")?)
                    .map_err(|_| Error::Config("invalid base64 input".into()))?;
                Self::new(Part::Binary(BinaryInput {
                    kind: kind()?,
                    data,
                    media_type: field(part, "media_type")?.to_owned(),
                    vendor_metadata: metadata(part, "vendor_metadata")?,
                }))
            }
            tag => return Err(Error::UnsupportedEvent(tag.into())),
        };
        input.metadata = metadata(part, "metadata")?;
        Ok(input)
    }
}
fn metadata(value: &Value, key: &str) -> Result<serde_json::Map<String, Value>, Error> {
    match value.get(key) {
        None => Ok(Default::default()),
        Some(raw) => Ok(serde_json::from_value(unescape(raw))?),
    }
}
fn inputs(value: &Value) -> Result<Vec<Input>, Error> {
    value["parts"]
        .as_array()
        .ok_or_else(|| Error::Config("missing input parts".into()))?
        .iter()
        .map(Input::from_event)
        .collect()
}
pub(crate) fn tool_result(value: &Value) -> Result<ToolResult, Error> {
    // Python stores the traceback in result.parts as well as error.message.
    // Keep the private archive intact, but only expose an explicitly rendered
    // public message to the model, UI, and other tool consumers.
    if failure_kind(value).is_some() {
        let public = value["ag2_rs_public_error"]
            .as_str()
            .unwrap_or("Tool execution failed");
        return Ok(ToolResult::new(public));
    }
    if value["__event__"] != "ag2.events.tool_events.ToolResultEvent" {
        return Err(Error::UnsupportedEvent(value["__event__"].to_string()));
    }
    decode_result(&value["result"]["data"])
}
fn result_data(output: &ToolResult) -> Value {
    let parts = output.parts.iter().map(Input::to_event).collect::<Vec<_>>();
    let metadata = escape(&Value::Object(output.metadata.clone()));
    json!({"__dataclass__":"ag2.events.tool_events.ToolResult",
            "data":{"parts":parts,"final":output.final_answer,"metadata":metadata}})
}
fn decode_result(data: &Value) -> Result<ToolResult, Error> {
    Ok(ToolResult {
        parts: inputs(data)?,
        final_answer: data["final"].as_bool().unwrap_or(false),
        metadata: metadata(data, "metadata")?,
    })
}
fn escape(v: &Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.iter().map(escape).collect()),
        Value::Object(o) => {
            let inner = Value::Object(o.iter().map(|(k, v)| (k.clone(), escape(v))).collect());
            if [
                "__event__",
                "__enum__",
                "__exception__",
                "__bytes__",
                "__uuid__",
                "__dataclass__",
                "__pydantic__",
                "__ag2_dict__",
            ]
            .iter()
            .any(|k| o.contains_key(*k))
            {
                json!({"__ag2_dict__":inner})
            } else {
                inner
            }
        }
        _ => v.clone(),
    }
}
fn unescape(v: &Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.iter().map(unescape).collect()),
        Value::Object(o) => {
            let inner = v["__ag2_dict__"].as_object().unwrap_or(o);
            Value::Object(
                inner
                    .iter()
                    .map(|(k, v)| (k.clone(), unescape(v)))
                    .collect(),
            )
        }
        _ => v.clone(),
    }
}
