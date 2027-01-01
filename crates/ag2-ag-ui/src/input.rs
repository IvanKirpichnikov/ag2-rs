use super::InvalidInput;
use crate::wire::{Content, Message, Part, RunAgentInput, Source, Tool};
use ag2_core::{BinaryType, Event, Input, ModelResponse, ToolCall, ToolResult, ToolSchema};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn media(kind: BinaryType, source: Source) -> Result<Input, InvalidInput> {
    Ok(match source {
        Source::Data { value, mime_type } => {
            if mime_type.trim().is_empty() {
                return Err(InvalidInput);
            }
            let data = STANDARD.decode(value).map_err(|_| InvalidInput)?;
            Input::binary(kind, data, mime_type)
        }
        Source::Url { value } => Input::url(kind, value),
        Source::File { value } => Input::file_id(value, None),
    })
}
impl Content {
    pub(crate) fn inputs(self) -> Result<Vec<Input>, InvalidInput> {
        match self {
            Self::Text(text) => Ok(vec![Input::text(text)]),
            Self::Parts(parts) => {
                let mut result = Vec::new();
                for part in parts {
                    result.push(match part {
                        Part::Text { text } => Input::text(text),
                        Part::Image { source } => media(BinaryType::Image, source)?,
                        Part::Video { source } => media(BinaryType::Video, source)?,
                        Part::Audio { source } => media(BinaryType::Audio, source)?,
                        Part::Document { source } => media(BinaryType::Document, source)?,
                        Part::Unknown => continue,
                    });
                }
                if result.is_empty() {
                    return Err(InvalidInput);
                }
                Ok(result)
            }
        }
    }
}

impl From<Tool> for ToolSchema {
    fn from(tool: Tool) -> Self {
        Self {
            name: tool.name,
            description: tool.description,
            parameters: tool
                .parameters
                .unwrap_or_else(|| json!({"type":"object","properties":{}})),
            output_schema: None,
        }
    }
}

pub(super) struct Transcript {
    pub guidance: String,
    pub events: Vec<Event>,
}

impl RunAgentInput {
    /// Only completed calls from the client transcript enter the model's history.
    /// No historical tool calls will be executed locally.
    pub(super) fn transcript(&mut self, trust_prompts: bool) -> Result<Transcript, InvalidInput> {
        let mut events = Vec::new();
        let mut guidance = Vec::new();
        let mut user = Vec::new();
        let mut results = Vec::new();
        let mut outstanding = BTreeMap::new();
        let mut context: Vec<String> = self
            .context
            .take()
            .unwrap_or_default()
            .into_iter()
            .map(|entry| format!("{}\n{}", entry.description, entry.value))
            .collect();
        for message in std::mem::take(&mut self.messages) {
            match message {
                Message::System { content, .. } | Message::Developer { content, .. } => {
                    if trust_prompts {
                        guidance.push(content)
                    } else {
                        context.push(content)
                    }
                }
                Message::User { content, .. } => {
                    if !outstanding.is_empty() {
                        return Err(InvalidInput);
                    }
                    user.extend(content.inputs()?);
                }
                Message::Assistant {
                    content,
                    tool_calls,
                    ..
                } => {
                    if !outstanding.is_empty() {
                        return Err(InvalidInput);
                    }
                    if !user.is_empty() {
                        events.push(Event::request(std::mem::take(&mut user)))
                    }
                    let mut response = ModelResponse::default();
                    if let Some(content) = content {
                        for part in content.inputs()? {
                            response
                                .content
                                .push_str(&part.as_text().ok_or(InvalidInput)?);
                        }
                    }
                    for raw in tool_calls.unwrap_or_default() {
                        let arguments: Value = serde_json::from_str(&raw.function.arguments)
                            .map_err(|_| InvalidInput)?;
                        if raw.id.is_empty()
                            || raw.function.name.trim().is_empty()
                            || !arguments.is_object()
                        {
                            return Err(InvalidInput);
                        }
                        let call = ToolCall {
                            id: raw.id,
                            name: raw.function.name,
                            arguments,
                        };
                        if outstanding.insert(call.id.clone(), call.clone()).is_some() {
                            return Err(InvalidInput);
                        }
                        if let Some(signature) = raw.encrypted_value {
                            response.metadata["gemini_signatures"][&call.id] = json!(signature);
                        }
                        response.tool_calls.push(call);
                    }
                    events.push(Event::response(&response));
                }
                Message::Tool {
                    tool_call_id,
                    content,
                    ..
                } => {
                    let call = outstanding.remove(&tool_call_id).ok_or(InvalidInput)?;
                    results.push(Event::result(&call, ToolResult::new(content.inputs()?)));
                    if outstanding.is_empty() {
                        events.push(Event::results(&results));
                        results.clear();
                    }
                }
                Message::Unknown => {}
            }
        }
        if !outstanding.is_empty() {
            return Err(InvalidInput);
        }
        if !context.is_empty() {
            // Client context is untrusted data and never replaces an agent's system prompt.
            let prefix = Input::text(format!("Client context\n{}", context.join("\n\n")));
            if !user.is_empty() {
                user.insert(0, prefix);
            } else if let Some(previous) = events
                .iter_mut()
                .rev()
                .find(|e| matches!(e, Event::ModelRequest(_)))
            {
                let mut parts = previous.inputs().map_err(|_| InvalidInput)?;
                parts.insert(0, prefix);
                *previous = Event::request(parts);
            }
        }
        if !user.is_empty() {
            events.push(Event::request(user))
        }
        if !matches!(
            events.last(),
            Some(Event::ModelRequest(_) | Event::ToolResults(_))
        ) {
            return Err(InvalidInput);
        }
        Ok(Transcript {
            guidance: guidance.join("\n"),
            events,
        })
    }
}
