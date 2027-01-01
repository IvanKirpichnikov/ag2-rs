//! Building blocks for chat-completion APIs. The adapter owns the endpoint,
//! credentials, supported input types and schema policy.
use crate::{Framing, Settings, append, object_schema, tool_call, walk_schema};
use ag2_core::{DeltaSink, Error, Input, Message, ModelRequest, ModelResponse, Role, ToolSchema};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub fn strict_schema(mut schema: Value, require_all: bool) -> Value {
    walk_schema(&mut schema, |node| {
        if node.get("type").is_some_and(|ty| ty == "object") {
            node.insert("additionalProperties".into(), json!(false));
        }
    });
    if require_all {
        walk_schema(&mut schema, |node| {
            if let Some(fields) = node.get("properties").and_then(Value::as_object) {
                let required = fields.keys().collect::<Vec<_>>();
                node.insert("required".into(), json!(required));
            }
        });
    }
    json!({"name":"response","schema":schema,"strict":true})
}

pub fn function(tool: &ToolSchema) -> Value {
    let mut parameters = object_schema(&tool.parameters);
    if parameters["additionalProperties"].is_null() {
        parameters["additionalProperties"] = json!(false);
    }
    json!({"name":tool.name,"description":tool.description,"parameters":parameters})
}

/// Encode the text and data in order. Only non-text inputs are handed to the adapter.
pub fn parts(
    message: &Message,
    media: impl Fn(&Input) -> Result<Value, Error>,
) -> Result<Value, Error> {
    if message.parts.is_empty() {
        return Ok(Value::String(message.content.clone()));
    }
    let parts = message
        .parts
        .iter()
        .map(|input| {
            if let Some(text) = input.as_text() {
                Ok(json!({"type":"text","text":text}))
            } else {
                media(input)
            }
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(Value::Array(parts))
}

/// Common request fields. The caller adds the provider-specific response format.
pub fn body(
    config: &Settings,
    request: &ModelRequest,
    limit_key: &str,
    content: impl Fn(&Message) -> Result<Value, Error>,
) -> Result<Value, Error> {
    let mut body = json!({"model":config.model, "stream":config.streaming});
    config.sampling(&mut body, "top_p");
    if let Some(limit) = request.max_output_tokens.or(config.max_output_tokens) {
        body[limit_key] = json!(limit);
    }
    if !request.tools.is_empty() {
        body["tools"] = request
            .tools
            .iter()
            .map(|tool| json!({"type":"function", "function":function(tool)}))
            .collect();
    }
    let mut messages = Vec::with_capacity(request.messages.len());
    for message in &request.messages {
        let wire_content = content(message)?;
        let mut item = json!({"role":message.role,"content":wire_content});
        if message.role == Role::Tool {
            let id = message
                .tool_call_id
                .as_ref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| config.error("tool result missing call id"))?;
            item["tool_call_id"] = json!(id);
        } else if !message.tool_calls.is_empty() {
            if message.content.is_empty() && message.parts.is_empty() {
                item["content"] = Value::Null;
            }
            item["tool_calls"]=message.tool_calls.iter().map(|call|json!({
                "id":call.id,"type":"function","function":{"name":call.name,"arguments":call.arguments.to_string()}
            })).collect();
        }
        messages.push(item);
    }
    body["messages"] = Value::Array(messages);
    Ok(body)
}

#[derive(Default)]
struct Function {
    id: String,
    name: String,
    arguments: String,
}

/// Collect deltas in call-index order. Trailing usage-only chunks carry no choice.
pub struct Decoder<'a> {
    config: &'a Settings,
    sink: DeltaSink,
    out: ModelResponse,
    calls: BTreeMap<u64, Function>,
    received: bool,
}

impl<'a> Decoder<'a> {
    pub fn new(config: &'a Settings, provider: &str, sink: DeltaSink) -> Self {
        Self {
            config,
            sink,
            out: ModelResponse {
                metadata: json!({"provider":provider}),
                ..Default::default()
            },
            calls: BTreeMap::new(),
            received: false,
        }
    }

    pub async fn push(&mut self, event: &Value) -> Result<(), Error> {
        let choices = event["choices"]
            .as_array()
            .ok_or_else(|| self.config.error("missing choices"))?;
        let usage = &event["usage"];
        if let Some(input) = usage["prompt_tokens"].as_u64() {
            self.out.usage.input_tokens = input;
        }
        if let Some(output) = usage["completion_tokens"].as_u64() {
            self.out.usage.output_tokens = output;
        }
        for (key, value) in [("model", &event["model"]), ("response_id", &event["id"])] {
            if !value.is_null() {
                self.out.metadata[key] = value.clone();
            }
        }
        let Some(choice) = choices
            .iter()
            .find(|c| c["index"].as_u64().unwrap_or_default() == 0)
        else {
            return Ok(());
        };
        let finish = &choice["finish_reason"];
        if let Some(reason) = finish.as_str().filter(|v| !v.is_empty() && *v != "null") {
            self.out.metadata["finish_reason"] = json!(reason);
        }
        let msg = if self.config.streaming && choice["delta"].is_object() {
            &choice["delta"]
        } else {
            &choice["message"]
        };
        if !msg.is_object() {
            if !finish.is_null() && self.received {
                return Ok(());
            }
            return Err(self.config.error("missing response message"));
        }
        self.received = true;
        if let Some(blocks) = msg["content"].as_array() {
            for block in blocks {
                if let Some(text) = block["text"].as_str().or_else(|| block.as_str()) {
                    append(&mut self.out, &self.sink, text, self.config.streaming).await?;
                }
            }
        } else if let Some(text) = msg["content"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| msg["refusal"].as_str())
        {
            append(&mut self.out, &self.sink, text, self.config.streaming).await?;
        }
        for part in msg["tool_calls"].as_array().into_iter().flatten() {
            let id = part["id"].as_str().filter(|s| !s.is_empty());
            let index = part["index"]
                .as_u64()
                .or_else(|| part["index"].as_str()?.parse::<u64>().ok())
                .or_else(|| {
                    id.and_then(|id| self.calls.iter().find(|(_, c)| c.id == id).map(|(&i, _)| i))
                })
                .unwrap_or_else(|| match self.calls.last_key_value() {
                    Some((&i, _)) if id.is_none() => i,
                    Some((&i, _)) => i.saturating_add(1),
                    None => 0,
                });
            let call = self.calls.entry(index).or_default();
            if let Some(id) = id {
                if !call.id.is_empty() && call.id != id {
                    return Err(self.config.error("conflicting tool call ids"));
                }
                id.clone_into(&mut call.id);
            }
            let function = &part["function"];
            if let Some(name) = function["name"].as_str().filter(|s| !s.is_empty()) {
                name.clone_into(&mut call.name);
            }
            match &function["arguments"] {
                Value::String(fragment) => call.arguments.push_str(fragment),
                object @ Value::Object(_) if call.arguments.is_empty() => {
                    call.arguments = object.to_string()
                }
                Value::Null => {}
                _ => return Err(self.config.error("invalid function arguments")),
            }
        }
        Ok(())
    }

    pub fn finish(mut self, done: bool) -> Result<ModelResponse, Error> {
        if !self.received
            || (self.config.streaming && !done && self.out.metadata["finish_reason"].is_null())
        {
            return Err(self.config.error("incomplete response stream"));
        }
        self.out.tool_calls = self
            .calls
            .into_values()
            .map(|call| tool_call(&call.id, &call.name, Value::String(call.arguments)))
            .collect::<Result<_, _>>()?;
        Ok(self.out)
    }
}

/// Send a chat completion request using only this service's credentials.
pub async fn send(
    config: &Settings,
    key: &str,
    provider: &str,
    body: Value,
    sink: DeltaSink,
) -> Result<ModelResponse, Error> {
    let builder = config
        .request("chat/completions", body)?
        .bearer_auth(config.require_key(&[key])?);
    let mut events = config.send(builder, Framing::Sse).await?;
    let mut decoder = Decoder::new(config, provider, sink);
    while let Some(event) = events.next().await? {
        decoder.push(&event).await?;
    }
    decoder.finish(events.done)
}
