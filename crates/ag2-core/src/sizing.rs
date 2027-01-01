//! AG2's context-size heuristic, independent of provider billing.
use crate::{BinaryType, Error, Event, Input, Part, event::tool_result};
use serde_json::Value;
use std::num::NonZeroUsize;

impl Event {
    /// Estimate the context occupied by one event at four characters per token.
    pub fn estimated_tokens(&self) -> Result<usize, Error> {
        estimate(self, NonZeroUsize::new(4).unwrap())
    }
}

pub(crate) fn estimate(event: &Event, scale: NonZeroUsize) -> Result<usize, Error> {
    let count = |s: &str| s.chars().count() / scale;
    let parts = |inputs: Vec<Input>| {
        inputs
            .into_iter()
            .map(|p| match p.part {
                Part::Text { content } => count(&content),
                Part::Data { data } => count(&data_text(&data)),
                Part::FileId { .. } => 1000,
                Part::Binary(b)
                    if b.kind == BinaryType::Binary && b.media_type.starts_with("video/") =>
                {
                    2000
                }
                Part::Binary(b) => media(b.kind),
                Part::Url { kind, .. } => media(kind),
            })
            .fold(0usize, usize::saturating_add)
    };
    Ok(match event {
        Event::ModelRequest(_) => parts(event.inputs()?),
        Event::CompactionSummary(summary) => count(&summary.summary),
        Event::ModelResponse(v) => {
            let text = v["message"]["content"].as_str().map_or(0, count);
            let files = v["files"]
                .as_array()
                .map_or(0, |f| f.len().saturating_mul(1000));
            let calls = v["tool_calls"]["calls"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| {
                    let name = c["name"].as_str().unwrap_or_default();
                    let arguments = c["arguments"].as_str().unwrap_or_default();
                    (name.chars().count() + arguments.chars().count() + 2) / scale
                });
            calls.fold(text.saturating_add(files), usize::saturating_add)
        }
        Event::ToolResults(v) => {
            let mut total = 0usize;
            for entry in v["results"].as_array().into_iter().flatten() {
                total = total.saturating_add(parts(tool_result(entry)?.parts));
            }
            total
        }
        // AG2 sizes the aggregate from full content. The separate dispatch
        // notifications use the compact event representation as a fallback.
        Event::ToolCalls(v) => {
            let calls = v["calls"]
                .as_array()
                .into_iter()
                .flatten()
                .map(call_text)
                .collect::<Vec<_>>();
            count(&format!("ToolCallsEvent(calls=[{}])", calls.join(", ")))
        }
        Event::ToolCall(v) => count(&call_text(v)),
        Event::ToolResult(v) => {
            let result = tool_result(v)?;
            let id = v["parent_id"].as_str().unwrap_or_default();
            let name = v["name"].as_str().unwrap_or("None");
            let inputs = result
                .parts
                .iter()
                .map(|part| match &part.part {
                    Part::Text { content } => {
                        format!("TextInput(content={})", quoted(content, true))
                    }
                    Part::Data { data } => format!("DataInput(data={})", repr(data)),
                    Part::Binary(b) => {
                        format!("BinaryInput(kind={:?}, size={})", b.kind, b.data.len())
                    }
                    Part::FileId { file_id, .. } => {
                        format!("FileIdInput(file_id={})", quoted(file_id, true))
                    }
                    Part::Url { url, .. } => format!("UrlInput(url={})", quoted(url, true)),
                })
                .collect::<Vec<_>>()
                .join(", ");
            let flag = if result.final_answer { "True" } else { "False" };
            let metadata = repr(&Value::Object(result.metadata));
            count(&format!(
                "ToolResultEvent(parent_id={id}, name='{name}', result=ToolResult(parts=[{inputs}], final={flag}, metadata={metadata}))"
            ))
        }
        Event::Unknown(v) => return Err(Error::UnsupportedEvent(v["__event__"].to_string())),
        _ => 0,
    })
}

fn media(kind: BinaryType) -> usize {
    match kind {
        BinaryType::Video | BinaryType::Document => 2000,
        _ => 1000,
    }
}
fn call_text(c: &Value) -> String {
    let name = c["name"].as_str().unwrap_or_default();
    let id = c["id"].as_str().unwrap_or_default();
    let args = c["arguments"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| format!(", arguments={}", quoted(s, true)))
        .unwrap_or_default();
    format!("ToolCallEvent(id={id}, name='{name}'{args})")
}
fn quoted(text: &str, short: bool) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = quote.to_string();
    for c in text.chars() {
        match c {
            c if c == quote || c == '\\' => {
                result.push('\\');
                result.push(c);
            }
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            c if c.is_control() => result.push_str(&format!("\\x{:02x}", c as u32)),
            _ => result.push(c),
        }
        if short && result.len() > 320 {
            break;
        }
    }
    result.push(quote);
    if short && let Some((at, _)) = result.char_indices().nth(80) {
        result.truncate(at);
        result.push_str(&format!("...{quote} (len={})", text.chars().count()));
    }
    result
}
fn repr(data: &Value) -> String {
    match data {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => quoted(s, false),
        Value::Number(n) => n.to_string(),
        Value::Array(values) => format!(
            "[{}]",
            values.iter().map(repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", quoted(k, false), repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}
pub(crate) fn data_text(data: &Value) -> String {
    match data {
        Value::String(s) => s.clone(),
        _ => repr(data),
    }
}
