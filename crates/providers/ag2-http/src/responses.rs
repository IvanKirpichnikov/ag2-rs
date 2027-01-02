//! Shared Responses wire format and streaming reconciler for OpenAI and xAI.
use crate::{Events, Framing, Settings, chat};
use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Role};
use serde_json::{Value, json};

mod builtin;
pub use builtin::{openai, xai};
mod execution;
mod item;
mod output;

pub fn content(
    message: &ag2_core::Message,
    responses: bool,
    provider: &str,
) -> Result<Value, Error> {
    use ag2_core::{BinaryType as Kind, Part};
    if message.parts.is_empty() {
        return Ok(Value::String(message.content.clone()));
    }
    let tool = message.role == Role::Tool;
    let mut parts = Vec::new();
    for input in &message.parts {
        input.validate_file(provider)?;
        let unsupported = || input.unsupported(provider);
        if let Some(text) = input.as_text() {
            parts.push(json!({"type":if responses {"input_text"} else {"text"}, "text":text}));
            continue;
        }
        if tool && !responses {
            return Err(unsupported());
        }
        let image = |url: &str, detail: Option<&Value>| -> Result<Value, Error> {
            let mut item = if responses {
                json!({"type":"input_image","image_url":url})
            } else {
                json!({"type":"image_url","image_url":{"url":url}})
            };
            if let Some(value) = detail {
                if !matches!(value.as_str(), Some("auto" | "low" | "high"))
                    && !(responses && value == "original")
                {
                    return Err(Error::Config("invalid image detail".into()));
                }
                if responses {
                    item["detail"] = value.clone();
                } else {
                    item["image_url"]["detail"] = value.clone();
                }
            }
            Ok(item)
        };
        let item = match &input.part {
            Part::Binary(b) if b.kind == Kind::Image => {
                image(&b.data_url(), b.vendor_metadata.get("detail"))?
            }
            Part::Url {
                kind: Kind::Image,
                url,
            } => image(url, None)?,
            Part::Url {
                kind: Kind::Binary | Kind::Document,
                url,
            } if responses => json!({"type":"input_file","file_url":url}),
            Part::FileId { file_id, .. } if responses => {
                json!({"type":"input_file","file_id":file_id})
            }
            Part::FileId { file_id, .. } => json!({"type":"file","file":{"file_id":file_id}}),
            Part::Binary(b) if b.kind == Kind::Audio && !tool => {
                let format = match b.media_type.as_str() {
                    "audio/wav" => "wav",
                    "audio/mpeg" => "mp3",
                    _ => return Err(unsupported()),
                };
                if responses {
                    json!({"type":"input_audio","audio_url":b.data_url()})
                } else {
                    json!({"type":"input_audio","input_audio":{"data":b.base64(),"format":format}})
                }
            }
            Part::Binary(b)
                if (b.kind == Kind::Document || (responses && b.kind == Kind::Binary))
                    && !b.media_type.starts_with("audio/") =>
            {
                let file = json!({"file_data":b.data_url(),"filename":b.filename()});
                if responses {
                    let mut item = file;
                    item["type"] = "input_file".into();
                    item
                } else {
                    json!({"type":"file","file":file})
                }
            }
            _ => return Err(unsupported()),
        };
        parts.push(item);
    }
    if tool && !responses {
        Ok(Value::String(message.content.clone()))
    } else {
        Ok(Value::Array(parts))
    }
}

async fn send(
    config: &Settings,
    request: ModelRequest,
    key: &str,
    provider: &str,
) -> Result<Events, Error> {
    let mut body = json!({"model":config.model, "stream":config.streaming});
    config.sampling(&mut body, "top_p");
    if let Some(limit) = request.max_output_tokens.or(config.max_output_tokens) {
        body["max_output_tokens"] = json!(limit);
    }
    if !request.tools.is_empty() {
        body["tools"] = request
            .tools
            .iter()
            .map(|tool| {
                let mut item = chat::function(tool);
                item["type"] = json!("function");
                item
            })
            .collect();
    }
    if let Some(output) = request.response_schema {
        let mut format = chat::strict_schema(output, true);
        format["type"] = json!("json_schema");
        body["text"]["format"] = format;
    }
    let mut messages = vec![];
    let mut instructions = vec![];
    for message in request.messages {
        let wire_content = content(&message, true, provider)?;
        if message.role == Role::Tool {
            let id = message
                .tool_call_id
                .ok_or_else(|| config.error("tool result missing call id"))?;
            messages
                .push(json!({"type":"function_call_output","call_id":id,"output":wire_content}));
            continue;
        }
        if message.role == Role::System {
            instructions.push(message.content);
            continue;
        }
        if let Some(reasoning) = message.metadata["openai_reasoning"].as_array() {
            messages.extend(
                reasoning
                    .iter()
                    .filter(|v| v["type"] == "reasoning")
                    .cloned(),
            );
        }
        if message.role == Role::Assistant && provider == "openai" {
            execution::restore(&mut messages, &message.metadata["openai_execution"]);
        }
        if !message.content.is_empty() || !message.parts.is_empty() || message.tool_calls.is_empty()
        {
            messages.push(json!({"role":message.role,"content":wire_content}));
        }
        for call in message.tool_calls {
            messages.push(json!({"type":"function_call","call_id":call.id,
            "name":call.name,"arguments":call.arguments.to_string()}));
        }
    }
    if !instructions.is_empty() {
        body["instructions"] = json!(instructions.join("\n"));
    }
    body["input"] = Value::Array(messages);
    if config.extra_body["store"] == false {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    config.apply_builtins(&mut body, &request.tools)?;
    let builder = config
        .request("responses", body)?
        .bearer_auth(config.require_key(&[key])?);
    config.send(builder, Framing::Sse).await
}

fn metadata(out: &mut ModelResponse, response: &Value, finish: &Value) {
    for (key, value) in [
        ("model", &response["model"]),
        ("response_id", &response["id"]),
        ("citations", &response["citations"]),
        ("finish_reason", finish),
    ] {
        if !value.is_null() {
            out.metadata[key] = value.clone();
        }
    }
}

pub async fn complete(
    config: &Settings,
    request: ModelRequest,
    sink: DeltaSink,
    key: &str,
    provider: &str,
) -> Result<ModelResponse, Error> {
    let mut events = send(config, request, key, provider).await?;
    let mut out = ModelResponse::default();
    out.metadata["provider"] = json!(provider);
    out.metadata["model"] = json!(config.model);
    let mut output = output::Output::default();
    let (final_response, incomplete) = loop {
        let mut event = events
            .next()
            .await?
            .ok_or_else(|| config.error("missing terminal response"))?;
        if !config.streaming {
            break (event, false);
        }
        match event["type"].as_str() {
            Some("response.failed" | "response.cancelled") => {
                return Err(config.error("response failed or cancelled"));
            }
            Some("response.completed" | "response.incomplete") => {
                let incomplete = event["type"] == "response.incomplete";
                break (event["response"].take(), incomplete);
            }
            _ => output.receive(&event, config, &sink).await?,
        }
    };
    if !final_response.is_object()
        || matches!(
            final_response["status"].as_str(),
            Some("failed" | "cancelled")
        )
    {
        return Err(config.error("invalid or failed response"));
    }
    metadata(&mut out, &final_response, &final_response["status"]);
    out.set_usage(usage(&final_response["usage"]));
    let incomplete = incomplete || final_response["status"] == "incomplete";
    output
        .finish(&final_response, incomplete, config, &sink, &mut out)
        .await?;
    Ok(out)
}

/// Usage fields shared by the Responses and Decisions endpoints.
pub fn usage(usage: &Value) -> ag2_core::UsageDetails {
    let input = &usage["input_tokens_details"];
    ag2_core::UsageDetails {
        prompt_tokens: usage["input_tokens"].as_u64(),
        completion_tokens: usage["output_tokens"].as_u64(),
        total_tokens: usage["total_tokens"].as_u64(),
        cache_read_input_tokens: input["cached_tokens"].as_u64(),
        cache_creation_input_tokens: input["cache_write_tokens"].as_u64(),
        cache_creation_extended_input_tokens: input["cache_write_tokens_details"]["ttl_12h_tokens"]
            .as_u64(),
        thinking_tokens: usage["output_tokens_details"]["reasoning_tokens"].as_u64(),
    }
}
