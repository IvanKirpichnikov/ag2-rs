//! AG2 1.4.5 JSON event envelopes. Unknown fields and tags survive a round trip.
use crate::{Error, Message, ModelResponse, Role, ToolCall, Usage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Value", into = "Value")]
pub enum Event {
    ModelRequest(Value),
    ModelResponse(Value),
    ToolCalls(Value),
    ToolCall(Value),
    ToolResult(Value),
    ToolResults(Value),
    TextDelta(String),
    PendingApproval { id: String, calls: Vec<ToolCall> },
    Unknown(Value),
}
impl TryFrom<Value> for Event {
    type Error = String;
    fn try_from(v: Value) -> Result<Self, String> {
        let kind = v["__event__"].as_str().ok_or("missing __event__ tag")?;
        Ok(match kind {
            "ag2.events.input_events.ModelRequest" => Self::ModelRequest(v),
            "ag2.events.types.ModelResponse" => Self::ModelResponse(v),
            "ag2.events.tool_events.ToolCallsEvent" => Self::ToolCalls(v),
            "ag2.events.tool_events.ToolCallEvent" => Self::ToolCall(v),
            "ag2.events.tool_events.ToolResultEvent" | "ag2.events.tool_events.ToolErrorEvent" => {
                Self::ToolResult(v)
            }
            "ag2.events.tool_events.ToolResultsEvent" => Self::ToolResults(v),
            "ag2.events.types.ModelMessageChunk" => {
                Self::TextDelta(v["content"].as_str().ok_or("expected string delta")?.into())
            }
            "ag2_rs.PendingApproval" => Self::PendingApproval {
                id: v["id"].as_str().ok_or("missing approval id")?.into(),
                calls: serde_json::from_value(v["calls"].clone()).map_err(|e| e.to_string())?,
            },
            _ => Self::Unknown(v),
        })
    }
}
impl From<Event> for Value {
    fn from(event: Event) -> Value {
        match event {
            Event::ModelRequest(v)
            | Event::ModelResponse(v)
            | Event::ToolCalls(v)
            | Event::ToolCall(v)
            | Event::ToolResult(v)
            | Event::ToolResults(v)
            | Event::Unknown(v) => v,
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
    pub fn request(text: impl Into<String>) -> Self {
        Self::ModelRequest(
            json!({"__event__":"ag2.events.input_events.ModelRequest","created_at":now(),"origin":"user","starts_turn":true,
            "parts":[{"__event__":"ag2.events.input_events.TextInput","created_at":now(),"metadata":{},"content":text.into()}]}),
        )
    }
    pub fn response(r: &ModelResponse) -> Self {
        let calls:Vec<_>=r.tool_calls.iter().map(|c|json!({
            "__event__":"ag2.events.tool_events.ToolCallEvent", "id":c.id, "name":c.name,"arguments":c.arguments.to_string(),
            "created_at":now(),"vendor_metadata":{},"source":null})).collect();
        let message = if r.content.is_empty() && !calls.is_empty() {
            Value::Null
        } else {
            json!({"__event__":"ag2.events.types.ModelMessage","metadata":{},"created_at":now(),"content":r.content})
        };
        let mut v = json!({"__event__":"ag2.events.types.ModelResponse","created_at":now(),"message":message,
            "tool_calls":{"__event__":"ag2.events.tool_events.ToolCallsEvent","created_at":now(),"calls":calls},
            "usage":{"__dataclass__":"ag2.events.types.Usage","data":{"prompt_tokens":r.usage.input_tokens,
            "completion_tokens":r.usage.output_tokens,"total_tokens":r.usage.total(),"cache_read_input_tokens":null,
            "cache_creation_input_tokens":null,"cache_creation_extended_input_tokens":null,"thinking_tokens":null}},
            "response_force":false,"files":[],"model":null,"provider":null,"finish_reason":null,"response_id":null});
        if !r.metadata.is_null() {
            v["ag2_rs_metadata"] = r.metadata.clone();
        }
        Self::ModelResponse(v)
    }
    pub fn result(call: &ToolCall, result: Value) -> Self {
        let part = if result.is_string() {
            json!({"__event__":"ag2.events.input_events.TextInput","created_at":now(),"metadata":{},"content":result})
        } else {
            json!({"__event__":"ag2.events.input_events.DataInput","created_at":now(),"metadata":{},"data":escape(&result)})
        };
        Self::ToolResult(
            json!({"__event__":"ag2.events.tool_events.ToolResultEvent","created_at":now(),
            "parent_id":call.id,"name":call.name,"result":{"__dataclass__":"ag2.events.tool_events.ToolResult",
            "data":{"parts":[part],"final":false,"metadata":{}}}}),
        )
    }
    pub fn results(events: &[Event]) -> Self {
        Self::ToolResults(
            json!({"__event__":"ag2.events.tool_events.ToolResultsEvent","created_at":now(),"results":events}),
        )
    }
    pub fn calls(&self) -> Result<Vec<ToolCall>, Error> {
        let v = match self {
            Self::ModelResponse(v) => &v["tool_calls"],
            Self::ToolCalls(v) => v,
            _ => return Ok(vec![]),
        };
        v["calls"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| {
                Ok(ToolCall {
                    id: field(c, "id")?.into(),
                    name: field(c, "name")?.into(),
                    arguments: serde_json::from_str(field(c, "arguments")?)?,
                })
            })
            .collect()
    }
    pub fn usage(&self) -> Usage {
        if let Self::ModelResponse(v) = self {
            let d = &v["usage"]["data"];
            Usage {
                input_tokens: d["prompt_tokens"].as_u64().unwrap_or_default(),
                output_tokens: d["completion_tokens"].as_u64().unwrap_or_default(),
            }
        } else {
            Usage::default()
        }
    }
    pub fn messages(events: &[Event]) -> Result<Vec<Message>, Error> {
        let mut messages = vec![];
        for event in events {
            match event {
                Event::ModelRequest(v) => {
                    let mut msg = Message::default();
                    for part in v["parts"]
                        .as_array()
                        .ok_or_else(|| Error::Config("missing input parts".into()))?
                    {
                        msg.content.push_str(&part_text(part)?);
                    }
                    messages.push(msg);
                }
                Event::ModelResponse(v) => {
                    let content = v["message"]["content"].as_str().unwrap_or_default();
                    let mut msg = Message::new(Role::Assistant, content);
                    msg.tool_calls = event.calls()?;
                    msg.metadata = v["ag2_rs_metadata"].clone();
                    messages.push(msg);
                }
                Event::ToolResults(v) => {
                    for r in v["results"]
                        .as_array()
                        .ok_or_else(|| Error::Config("missing tool results".into()))?
                    {
                        let mut msg = Message::new(Role::Tool, "");
                        msg.tool_call_id = Some(field(r, "parent_id")?.into());
                        msg.name = r["name"].as_str().map(String::from);
                        for part in r["result"]["data"]["parts"]
                            .as_array()
                            .ok_or_else(|| Error::Config("invalid tool result".into()))?
                        {
                            msg.content.push_str(&part_text(part)?);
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
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str, Error> {
    v[key]
        .as_str()
        .ok_or_else(|| Error::Config(format!("missing or invalid {key}")))
}
fn part_text(v: &Value) -> Result<String, Error> {
    if let Some(text) = v["content"].as_str() {
        return Ok(text.into());
    }
    if let Some(data) = v.get("data") {
        return Ok(unescape(data).to_string());
    }
    Err(Error::UnsupportedEvent(v["__event__"].to_string()))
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
