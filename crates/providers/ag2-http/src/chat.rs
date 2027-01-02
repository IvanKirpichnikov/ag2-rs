//! Building blocks for chat-completion APIs. The adapter owns the endpoint,
//! credentials, supported input types and schema policy.
use crate::{Framing, Settings, append, append_part, object_schema, tool_call, walk_schema};
#[path = "chat_output.rs"]
mod output;
use ag2_core::{
    DeltaSink, Error, Input, Message, ModelRequest, ModelResponse, Role, ToolSchema, UsageDetails,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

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
    config.apply_builtins(&mut body, &request.tools)?;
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
    usage: UsageDetails,
    separate_reasoning: bool,
    calls: BTreeMap<u64, Function>,
    served: BTreeSet<String>,
    audio: Option<output::Audio>,
    received: bool,
}

impl<'a> Decoder<'a> {
    pub fn new(config: &'a Settings, provider: &str, sink: DeltaSink) -> Self {
        Self {
            config,
            sink,
            out: ModelResponse {
                metadata: json!({"provider":provider,"model":config.model}),
                ..Default::default()
            },
            usage: UsageDetails::default(),
            separate_reasoning: false,
            calls: BTreeMap::new(),
            served: BTreeSet::new(),
            audio: None,
            received: false,
        }
    }

    pub async fn push(&mut self, event: &Value) -> Result<(), Error> {
        if self.out.metadata["provider"] == "zai"
            && let Some(sources) = event["web_search"].as_array()
        {
            if !sources.is_empty() {
                let mut r = crate::builtin::record(&event["id"], "web_search", json!({}));
                for source in sources {
                    if let Some(link) = source["link"].as_str().filter(|s| !s.is_empty()) {
                        let mut part = Input::url(ag2_core::BinaryType::Binary, link);
                        part.metadata = crate::builtin::select(
                            source,
                            &["title", "refer", "media", "publish_date"],
                        );
                        r.result.parts.push(part);
                    }
                    crate::builtin::text(&mut r, &source["content"]);
                }
                if let Some(prev) = self
                    .out
                    .builtin_results
                    .iter_mut()
                    .find(|r| r.name == "web_search")
                {
                    for input in r.result.parts {
                        if !prev.result.parts.contains(&input) {
                            prev.result.parts.push(input);
                        }
                    }
                } else {
                    self.out.builtin_results.push(r);
                }
            }
            if event["choices"].is_null() {
                return Ok(());
            }
        }
        let choices = event["choices"]
            .as_array()
            .ok_or_else(|| self.config.error("missing choices"))?;
        // Completion streams carry cumulative snapshots, sometimes followed
        // by a usage-only chunk. Only the most recent value for each field wins.
        if let Some(raw) = event.get("usage").filter(|v| v.is_object()) {
            let u = &mut self.usage;
            let prompt = &raw["prompt_tokens_details"];
            let output = &raw["completion_tokens_details"];
            u.prompt_tokens = raw["prompt_tokens"].as_u64().or(u.prompt_tokens);
            u.completion_tokens = raw["completion_tokens"].as_u64().or(u.completion_tokens);
            u.total_tokens = raw["total_tokens"].as_u64().or(u.total_tokens);
            u.cache_read_input_tokens = prompt["cached_tokens"]
                .as_u64()
                .or_else(|| raw["cached_prompt_text_tokens"].as_u64())
                .or(u.cache_read_input_tokens);
            u.cache_creation_input_tokens = prompt["cache_write_tokens"]
                .as_u64()
                .or(u.cache_creation_input_tokens);
            u.cache_creation_extended_input_tokens =
                prompt["cache_write_tokens_details"]["ttl_12h_tokens"]
                    .as_u64()
                    .or(u.cache_creation_extended_input_tokens);
            if output["reasoning_tokens"].is_u64() || raw["reasoning_tokens"].is_u64() {
                self.separate_reasoning = !output["reasoning_tokens"].is_u64();
            }
            u.thinking_tokens = output["reasoning_tokens"]
                .as_u64()
                .or_else(|| raw["reasoning_tokens"].as_u64())
                .or(u.thinking_tokens);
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
        if self.out.metadata["provider"] == "mistral"
            && let Some(messages) = choice["messages"].as_array().filter(|a| !a.is_empty())
        {
            for message in messages {
                self.push_message(message).await?;
            }
            return Ok(());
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
        self.push_message(msg).await
    }

    async fn push_message(&mut self, msg: &Value) -> Result<(), Error> {
        self.received = true;
        if self.out.metadata["provider"] == "mistral"
            && let Some(id) = msg["tool_call_id"].as_str().filter(|id| !id.is_empty())
        {
            let call = self
                .calls
                .values()
                .find(|call| call.id == id)
                .ok_or_else(|| self.config.error("unknown server tool result"))?;
            if !self.served.insert(id.into()) {
                return Err(self.config.error("duplicate server tool result"));
            }
            let raw = &msg["content"];
            let body = if let Some(text) = raw.as_str() {
                serde_json::from_str(text).unwrap_or(Value::Null)
            } else {
                raw.clone()
            };
            if body.get("url").is_some() {
                let mut part = output::image(&body, self.config)?;
                part.metadata.insert("tool_call_id".into(), json!(id));
                let mut action = ag2_core::builtin::BuiltinResult::new(
                    id,
                    "image_generation",
                    crate::builtin::arguments(&json!(call.arguments)),
                );
                action.result.parts.push(part.clone());
                self.out.builtin_results.push(action);
                append_part(&mut self.out, &self.sink, part, self.config.streaming).await?;
            } else if matches!(call.name.as_str(), "generate_image" | "image_generation") {
                return Err(self.config.error("missing image in generation result"));
            }
            return Ok(());
        }
        if !msg["audio"].is_null() && self.out.metadata["provider"] == "openai" {
            self.audio
                .get_or_insert_with(Default::default)
                .push(&msg["audio"], self.config)?;
        }
        if let Some(blocks) = msg["content"].as_array() {
            for block in blocks {
                if let Some(text) = block["text"].as_str().or_else(|| block.as_str()) {
                    append_part(
                        &mut self.out,
                        &self.sink,
                        Input::text(text),
                        self.config.streaming,
                    )
                    .await?;
                } else if block["type"] == "image_url"
                    || block.get("image_url").is_some()
                    || block.get("image").is_some()
                {
                    let source = block.get("image_url").unwrap_or(&block["image"]);
                    let part = output::image(source, self.config)?;
                    append_part(&mut self.out, &self.sink, part, self.config.streaming).await?;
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
        if let Some(audio) = self.audio.take() {
            self.out.push_part(audio.finish(self.config)?);
        }
        let counts = &mut self.usage;
        if self.out.metadata["provider"] == "xai" && self.separate_reasoning {
            counts.completion_tokens =
                UsageDetails::sum([counts.completion_tokens, counts.thinking_tokens]);
        }
        let sum = UsageDetails::sum([counts.prompt_tokens, counts.completion_tokens]);
        match self.out.metadata["provider"].as_str() {
            Some("mistral" | "zai") => counts.total_tokens = counts.total_tokens.or(sum),
            Some("dashscope") => counts.total_tokens = counts.total_tokens.max(sum),
            _ => {}
        }
        self.out.set_usage(self.usage);
        self.out.tool_calls = self
            .calls
            .into_values()
            .filter(|call| !self.served.contains(&call.id))
            .map(|call| {
                if self.config.has_builtin(&call.name)
                    || self.config.has_builtin("image_generation") && call.name == "generate_image"
                {
                    return Err(self.config.error("missing server tool result"));
                }
                tool_call(&call.id, &call.name, Value::String(call.arguments))
            })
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
    let audio_sink = if config.streaming && decoder.audio.is_some() {
        Some(decoder.sink.clone())
    } else {
        None
    };
    let out = decoder.finish(events.done)?;
    if let Some(sink) = audio_sink
        && let Some(part) = out.parts.last()
    {
        sink.part(part.clone()).await?;
    }
    Ok(out)
}
