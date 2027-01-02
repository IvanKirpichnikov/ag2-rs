//! Anthropic Messages API. Uses `ANTHROPIC_API_KEY` and posts to `/v1/messages`.
#![forbid(unsafe_code)]

use ag2_core::{DeltaSink, Error, Input, ModelRequest, ModelResponse, Provider, Role};
use ag2_http::{Framing, Settings, append, object_schema, provider_config, tool_call, walk_schema};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeMap;

provider_config!(
    /// Claude Messages provider. The default generation limit is 4096 tokens.
    AnthropicConfig,
    "Anthropic",
    "https://api.anthropic.com"
);

mod builtin;

fn content(message: &ag2_core::Message) -> Result<Value, Error> {
    use ag2_core::{BinaryType as Kind, Part};
    if message.parts.is_empty() {
        return Ok(Value::String(message.content.clone()));
    }
    let mut blocks = Vec::new();
    for input in &message.parts {
        let unsupported = || input.unsupported("Anthropic");
        if let Some(text) = input.as_text() {
            blocks.push(json!({"type":"text","text":text}));
            continue;
        }
        let block = match &input.part {
            Part::Url { url, kind } => {
                let kind = match kind {
                    Kind::Image => "image",
                    Kind::Binary | Kind::Document => "document",
                    _ => return Err(unsupported()),
                };
                json!({"type":kind,"source":{"type":"url","url":url}})
            }
            Part::FileId { file_id, filename } => {
                input.validate_file("anthropic")?;
                let ext = filename
                    .as_deref()
                    .and_then(|n| n.rsplit_once('.'))
                    .map(|(_, e)| e.to_ascii_lowercase());
                let image = input
                    .media_type()
                    .map(|m| m.starts_with("image/"))
                    .unwrap_or_else(|| {
                        matches!(
                            ext.as_deref(),
                            Some("jpg" | "jpeg" | "gif" | "webp" | "png")
                        )
                    });
                json!({"type":if image {"image"} else {"document"},"source":{"type":"file","file_id":file_id}})
            }
            Part::Binary(b) => {
                let mut item = match (b.kind, b.media_type.as_str()) {
                    (Kind::Document, "text/plain") => {
                        let text = std::str::from_utf8(&b.data).map_err(|_| unsupported())?;
                        json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":text}})
                    }
                    (Kind::Image, "image/jpeg" | "image/png" | "image/gif" | "image/webp")
                    | (Kind::Document, "application/pdf") => {
                        json!({"type":if b.kind==Kind::Image{"image"}else{"document"},
                          "source":{"type":"base64","media_type":b.media_type,"data":b.base64()}})
                    }
                    _ => return Err(unsupported()),
                };
                if let Some(citations) = b.vendor_metadata.get("citations") {
                    if b.kind != Kind::Document || !citations["enabled"].is_boolean() {
                        return Err(unsupported());
                    }
                    item["citations"] = json!({"enabled":citations["enabled"]});
                }
                if let Some(cache) = b.vendor_metadata.get("cache_control") {
                    if cache["type"] != "ephemeral"
                        || !matches!(
                            cache.get("ttl").map(Value::as_str),
                            None | Some(Some("5m" | "1h"))
                        )
                    {
                        return Err(unsupported());
                    }
                    item["cache_control"] = cache.clone();
                }
                item
            }
            _ => return Err(unsupported()),
        };
        blocks.push(block);
    }
    Ok(Value::Array(blocks))
}

fn body(config: &Settings, request: ModelRequest) -> Result<Value, Error> {
    let mut system = vec![];
    let mut messages: Vec<Value> = vec![];
    let mut pending = vec![];
    for message in request.messages {
        if message.role == Role::Tool {
            let blocks = content(&message)?;
            let id = message
                .tool_call_id
                .ok_or_else(|| config.error("tool result missing call id"))?;
            pending.push(json!({"type":"tool_result","tool_use_id":id,"content":blocks}));
            continue;
        }
        if !pending.is_empty() {
            messages.push(json!({"role":"user","content":pending}));
            pending.clear();
        }
        match message.role {
            Role::System => system.push(message.content),
            Role::Assistant => {
                let mut blocks: Vec<_> = message.metadata["anthropic_thinking"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|block| {
                        matches!(
                            block["type"].as_str(),
                            Some("thinking" | "redacted_thinking")
                        )
                    })
                    .cloned()
                    .collect();
                let offset = blocks.len();
                if !message.parts.is_empty()
                    && let Value::Array(parts) = content(&message)?
                {
                    blocks.extend(parts);
                } else if !message.content.is_empty() {
                    blocks.push(json!({"type":"text","text":message.content}));
                }
                blocks.extend(message.tool_calls.into_iter().map(|call| {
                    json!({
                        "type":"tool_use","id":call.id,"name":call.name,"input":call.arguments
                    })
                }));
                builtin::restore(&mut blocks, &message.metadata, offset);
                messages.push(json!({"role":"assistant","content":blocks}));
            }
            Role::User => messages.push(json!({"role":"user","content":content(&message)?})),
            Role::Tool => unreachable!(),
        }
    }
    if !pending.is_empty() {
        messages.push(json!({"role":"user","content":pending}));
    }
    let mut body = json!({"model":config.model,"messages":messages,"stream":config.streaming,
        "max_tokens": request.max_output_tokens.or(config.max_output_tokens).unwrap_or(4096)});
    if !system.is_empty() {
        body["system"] = json!(system.join("\n"));
    }
    config.sampling(&mut body, "top_p");
    if !request.tools.is_empty() {
        body["tools"] = request.tools.iter().map(|tool| json!({
            "name":tool.name,"description":tool.description,"input_schema":object_schema(&tool.parameters)
        })).collect();
    }
    if let Some(mut schema) = request.response_schema {
        walk_schema(&mut schema, |node| {
            if node.get("type").is_some_and(|ty| ty == "object") {
                node.insert("additionalProperties".into(), json!(false));
            }
        });
        body["output_config"]["format"] = json!({"type":"json_schema","schema":schema});
    }
    config.apply_builtins(&mut body, &request.tools)?;
    Ok(body)
}

#[derive(Default)]
struct Block {
    value: Value,
    partial: String,
}

fn extend(target: &mut Value, text: &Value) {
    if let Some(fragment) = text.as_str() {
        if let Value::String(current) = target {
            current.push_str(fragment);
        } else {
            *target = text.clone();
        }
    }
}

#[async_trait]
impl Provider for AnthropicConfig {
    ag2_http::builtin_tools!(builtin::map);

    fn files(&self) -> ag2_core::FilesApi {
        ag2_http::files::Protocol::Anthropic.files(&self.0)
    }

    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("anthropic", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let config = &self.0;
        let path = if config.base_url.trim_end_matches('/').ends_with("/v1") {
            "messages"
        } else {
            "v1/messages"
        };
        let files = request
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|input| matches!(input.part, ag2_core::Part::FileId { .. }));
        let mut request = config
            .request(path, body(config, request)?)?
            .header("anthropic-version", "2023-06-01")
            .header("x-api-key", config.key_header(&["ANTHROPIC_API_KEY"])?);
        let mut betas = Vec::new();
        if files {
            betas.push("files-api-2025-04-14");
        }
        if config.has_builtin("mcp_server") {
            betas.push("mcp-client-2025-11-20");
        }
        if !betas.is_empty() {
            request = request.header("anthropic-beta", betas.join(","));
        }
        let mut events = config.send(request, Framing::Sse).await?;
        let mut out = ModelResponse::default();
        out.metadata["provider"] = json!("anthropic");
        out.metadata["model"] = json!(config.model);
        let mut blocks = BTreeMap::<u64, Block>::new();
        let mut usage = json!({});
        let mut done = false;
        while let Some(event) = events.next().await? {
            let index = event["index"].as_u64().unwrap_or_default();
            let message = if event["type"] == "message_start" {
                &event["message"]
            } else {
                &event
            };
            if let Some(fields) = message["usage"].as_object() {
                for (key, value) in fields {
                    if value.is_u64() {
                        usage[key] = value.clone();
                    } else if let Some(nested) = value.as_object() {
                        for (name, count) in nested {
                            if count.is_u64() {
                                usage[key][name] = count.clone();
                            }
                        }
                    }
                }
            }
            if message["container"].is_object() {
                out.metadata["container"] = Value::Object(ag2_http::builtin::select(
                    &message["container"],
                    &["id", "expires_at"],
                ));
            }
            for (key, field) in [
                ("id", "response_id"),
                ("model", "model"),
                ("stop_reason", "finish_reason"),
            ] {
                if !message[key].is_null() {
                    out.metadata[field] = message[key].clone();
                }
            }
            if !config.streaming {
                for (index, value) in message["content"]
                    .as_array()
                    .ok_or_else(|| config.error("missing content"))?
                    .iter()
                    .enumerate()
                {
                    blocks.entry(index as u64).or_default().value = value.clone();
                }
                done = true;
                break;
            }
            match event["type"].as_str() {
                Some("message_stop") => {
                    done = true;
                    break;
                }
                Some("message_delta") => {
                    if !event["delta"]["stop_reason"].is_null() {
                        out.metadata["finish_reason"] = event["delta"]["stop_reason"].clone();
                    }
                }
                Some("content_block_start") => {
                    let block = &event["content_block"];
                    blocks.entry(index).or_default().value = block.clone();
                    if let Some(text) = block["text"].as_str() {
                        append(&mut out, &sink, text, true).await?;
                    }
                }
                Some("content_block_delta") => {
                    let delta = &event["delta"];
                    let block = blocks.entry(index).or_default();
                    match delta["type"].as_str() {
                        Some("text_delta") => {
                            if block.value.is_null() {
                                block.value = json!({"type":"text","text":""});
                            }
                            extend(&mut block.value["text"], &delta["text"]);
                            append(
                                &mut out,
                                &sink,
                                delta["text"].as_str().unwrap_or_default(),
                                true,
                            )
                            .await?
                        }
                        Some("input_json_delta") => block
                            .partial
                            .push_str(delta["partial_json"].as_str().unwrap_or_default()),
                        Some("citations_delta") if delta["citation"].is_object() => {
                            if !block.value["citations"].is_array() {
                                block.value["citations"] = json!([]);
                            }
                            block.value["citations"]
                                .as_array_mut()
                                .unwrap()
                                .push(delta["citation"].clone());
                        }
                        Some("thinking_delta") => {
                            extend(&mut block.value["thinking"], &delta["thinking"])
                        }
                        Some("signature_delta") => {
                            extend(&mut block.value["signature"], &delta["signature"])
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        if !done {
            return Err(config.error("incomplete response stream"));
        }
        let mut hosted = builtin::Hosted::default();
        let mut thinking = vec![];
        for block in blocks.into_values() {
            let item = block.value;
            match item["type"].as_str() {
                Some("text") => {
                    let text = item["text"]
                        .as_str()
                        .ok_or_else(|| config.error("incomplete text part"))?;
                    let mut part = Input::text(text);
                    if let Some(citations) = item.get("citations") {
                        part.metadata.insert("citations".into(), citations.clone());
                    }
                    if !config.streaming {
                        out.content.push_str(text);
                    }
                    out.parts.push(part);
                }
                Some("tool_use") => {
                    let arguments = if block.partial.is_empty() {
                        item["input"].clone()
                    } else {
                        Value::String(block.partial)
                    };
                    out.tool_calls.push(tool_call(
                        item["id"].as_str().unwrap_or_default(),
                        item["name"].as_str().unwrap_or_default(),
                        arguments,
                    )?);
                }
                Some("thinking" | "redacted_thinking") => thinking.push(item),
                _ => hosted.receive(item, block.partial, &mut out)?,
            }
        }
        hosted.finish(&mut out);
        if !thinking.is_empty() {
            out.metadata["anthropic_thinking"] = json!(thinking);
        }
        let cache_read_input_tokens = usage["cache_read_input_tokens"].as_u64();
        let cache_creation_input_tokens = usage["cache_creation_input_tokens"].as_u64();
        let prompt_tokens = ag2_core::UsageDetails::sum([
            usage["input_tokens"].as_u64(),
            cache_read_input_tokens,
            cache_creation_input_tokens,
        ]);
        let completion_tokens = usage["output_tokens"].as_u64();
        out.set_usage(ag2_core::UsageDetails {
            prompt_tokens,
            completion_tokens,
            total_tokens: ag2_core::UsageDetails::sum([prompt_tokens, completion_tokens]),
            cache_read_input_tokens,
            cache_creation_input_tokens,
            cache_creation_extended_input_tokens:
                usage["cache_creation"]["ephemeral_1h_input_tokens"].as_u64(),
            thinking_tokens: usage["output_tokens_details"]["thinking_tokens"].as_u64(),
        });
        Ok(out)
    }
}
