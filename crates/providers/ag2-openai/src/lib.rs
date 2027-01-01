//! OpenAI Chat Completions and Responses providers.
//! Both use `OPENAI_API_KEY` unless overridden with `api_key`. A custom
//! `base_url` should include the API version (e.g. `http://localhost:8000/v1`).
#![forbid(unsafe_code)]

use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider, Role};
use ag2_http::{Events, Framing, Settings, chat, provider_config, tool_call};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeMap;
mod output;

provider_config!(
    /// OpenAI Chat Completions API (`/chat/completions`).
    OpenAICompletionsConfig,
    "OpenAI Chat Completions",
    "https://api.openai.com/v1"
);
provider_config!(
    /// OpenAI Responses API (`/responses`).
    OpenAIResponsesConfig,
    "OpenAI Responses",
    "https://api.openai.com/v1"
);

fn content(message: &ag2_core::Message, responses: bool) -> Result<Value, Error> {
    use ag2_core::{BinaryType as Kind, Part};
    if message.parts.is_empty() {
        return Ok(Value::String(message.content.clone()));
    }
    let tool = message.role == Role::Tool;
    let mut parts = Vec::new();
    for input in &message.parts {
        let unsupported = || {
            input.unsupported(if responses {
                "OpenAI Responses"
            } else {
                "OpenAI Chat"
            })
        };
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
                    return Err(Error::Config("invalid OpenAI image detail".into()));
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

async fn send(config: &Settings, request: ModelRequest) -> Result<Events, Error> {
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
        let wire_content = content(&message, true)?;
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
    let builder = config
        .request("responses", body)?
        .bearer_auth(config.require_key(&["OPENAI_API_KEY"])?);
    config.send(builder, Framing::Sse).await
}

#[derive(Default)]
struct Function {
    id: String,
    name: String,
    arguments: String,
}

impl Function {
    fn update(&mut self, id: &Value, function: &Value) {
        if let Some(value) = id.as_str() {
            self.id = value.to_owned();
        }
        if let Some(value) = function["name"].as_str() {
            self.name = value.to_owned();
        }
        if let Some(value) = function["arguments"].as_str() {
            self.arguments = value.to_owned();
        }
    }

    fn finish(self) -> Result<ag2_core::ToolCall, Error> {
        tool_call(&self.id, &self.name, Value::String(self.arguments))
    }
}

fn metadata(out: &mut ModelResponse, response: &Value, finish: &Value) {
    for (key, value) in [
        ("model", &response["model"]),
        ("response_id", &response["id"]),
        ("finish_reason", finish),
    ] {
        if !value.is_null() {
            out.metadata[key] = value.clone();
        }
    }
}

#[async_trait]
impl Provider for OpenAICompletionsConfig {
    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("openai-completions", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let mut body = chat::body(&self.0, &request, "max_completion_tokens", |message| {
            content(message, false)
        })?;
        if let Some(output) = request.response_schema {
            body["response_format"] =
                json!({"type":"json_schema","json_schema":chat::strict_schema(output,true)});
        }
        if self.0.streaming {
            body["stream_options"] = json!({"include_usage":true});
        }
        chat::send(&self.0, "OPENAI_API_KEY", "openai", body, sink).await
    }
}

#[async_trait]
impl Provider for OpenAIResponsesConfig {
    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("openai-responses", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let mut events = send(&self.0, request).await?;
        let mut out = ModelResponse::default();
        out.metadata["provider"] = json!("openai");
        out.metadata["model"] = json!(self.0.model);
        let mut output = output::Output::default();
        let mut items = BTreeMap::<u64, Value>::new();
        let mut calls = BTreeMap::<u64, Function>::new();
        let final_response = loop {
            let event = events
                .next()
                .await?
                .ok_or_else(|| self.0.error("missing terminal response"))?;
            if !self.0.streaming {
                break event;
            }
            let index = event["output_index"].as_u64().unwrap_or_default();
            match event["type"].as_str().unwrap_or_default() {
                "response.output_text.delta" | "response.refusal.delta" => {
                    output.delta(index, &event, &sink).await?;
                }
                "response.image_generation_call.partial_image" => output.preview(index),
                "response.output_item.added" | "response.output_item.done" => {
                    let item = &event["item"];
                    if item["type"] == "image_generation_call" {
                        if event["type"] == "response.output_item.done" {
                            output.image_done(index, item, &self.0, &sink).await?;
                        } else {
                            output.preview(index);
                        }
                    }
                    if item["type"] == "function_call" {
                        calls
                            .entry(index)
                            .or_default()
                            .update(&item["call_id"], item);
                    }
                    items.insert(index, item.clone());
                }
                "response.function_call_arguments.delta" => {
                    if let Some(text) = event["delta"].as_str() {
                        calls.entry(index).or_default().arguments.push_str(text);
                    }
                }
                "response.function_call_arguments.done" => {
                    calls
                        .entry(index)
                        .or_default()
                        .update(&event["call_id"], &event);
                }
                "response.failed" | "response.cancelled" => {
                    return Err(self.0.error("response failed or cancelled"));
                }
                "response.completed" | "response.incomplete" => break event["response"].clone(),
                _ => {}
            }
        };
        if !final_response.is_object()
            || matches!(
                final_response["status"].as_str(),
                Some("failed" | "cancelled")
            )
        {
            return Err(self.0.error("invalid or failed response"));
        }
        metadata(&mut out, &final_response, &final_response["status"]);
        let usage = &final_response["usage"];
        let input = &usage["input_tokens_details"];
        out.set_usage(ag2_core::UsageDetails {
            prompt_tokens: usage["input_tokens"].as_u64(),
            completion_tokens: usage["output_tokens"].as_u64(),
            total_tokens: usage["total_tokens"].as_u64(),
            cache_read_input_tokens: input["cached_tokens"].as_u64(),
            cache_creation_input_tokens: input["cache_write_tokens"].as_u64(),
            cache_creation_extended_input_tokens:
                input["cache_write_tokens_details"]["ttl_12h_tokens"].as_u64(),
            thinking_tokens: usage["output_tokens_details"]["reasoning_tokens"].as_u64(),
        });
        if let Some(output) = final_response["output"].as_array() {
            for (index, item) in output.iter().enumerate() {
                if item["type"] == "function_call" {
                    calls
                        .entry(index as u64)
                        .or_default()
                        .update(&item["call_id"], item);
                }
                items.insert(index as u64, item.clone());
            }
        } else if !self.0.streaming {
            return Err(self.0.error("missing response output"));
        }
        output.finish(items, &self.0, &sink, &mut out).await?;
        out.tool_calls = calls
            .into_values()
            .map(Function::finish)
            .collect::<Result<_, _>>()?;
        Ok(out)
    }
}
