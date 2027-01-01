//! OpenAI Chat Completions and Responses providers.
//! Both use `OPENAI_API_KEY` unless overridden with `api_key`. A custom
//! `base_url` should include the API version (e.g. `http://localhost:8000/v1`).
#![forbid(unsafe_code)]

use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider, Role};
use ag2_http::{
    Events, Framing, Settings, append, object_schema, provider_config, tool_call, walk_schema,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeMap;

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

fn schema(mut schema: Value) -> Value {
    walk_schema(&mut schema, |node| {
        if node.get("type").is_some_and(|ty| ty == "object") {
            node.insert("additionalProperties".into(), json!(false));
        }
        if let Some(fields) = node.get("properties").and_then(Value::as_object) {
            let required = fields.keys().collect::<Vec<_>>();
            node.insert("required".into(), json!(required));
        }
    });
    json!({"name":"response", "schema": schema, "strict": true})
}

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

async fn send(config: &Settings, request: ModelRequest, responses: bool) -> Result<Events, Error> {
    let mut body = json!({"model":config.model, "stream":config.streaming});
    config.sampling(&mut body, "top_p");
    if let Some(limit) = request.max_output_tokens.or(config.max_output_tokens) {
        body[if responses {
            "max_output_tokens"
        } else {
            "max_completion_tokens"
        }] = json!(limit);
    }
    if !request.tools.is_empty() {
        body["tools"] = request.tools.iter().map(|tool| {
            let mut parameters = object_schema(&tool.parameters);
            if parameters["additionalProperties"].is_null() {
                parameters["additionalProperties"] = json!(false);
            }
            let mut function = json!({"name":tool.name,"description":tool.description,"parameters":parameters});
            if responses {
                function["type"] = json!("function");
                function
            } else {
                json!({"type":"function", "function":function})
            }
        }).collect();
    }
    if let Some(output) = request.response_schema {
        let mut format = schema(output);
        if responses {
            format["type"] = json!("json_schema");
            body["text"]["format"] = format;
        } else {
            body["response_format"] = json!({"type":"json_schema","json_schema":format});
        }
    }
    let mut messages = vec![];
    let mut instructions = vec![];
    for message in request.messages {
        let wire_content = content(&message, responses)?;
        if message.role == Role::Tool {
            let id = message
                .tool_call_id
                .ok_or_else(|| config.error("tool result missing call id"))?;
            messages.push(if responses {
                json!({"type":"function_call_output","call_id":id,"output":wire_content})
            } else {
                json!({"role":"tool","tool_call_id":id,"content":wire_content})
            });
            continue;
        }
        let mut item = json!({"role":message.role,"content":wire_content});
        if responses {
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
            if !message.content.is_empty() || message.tool_calls.is_empty() {
                messages.push(item);
            }
            for call in message.tool_calls {
                messages.push(json!({"type":"function_call","call_id":call.id,
                    "name":call.name,"arguments":call.arguments.to_string()}));
            }
        } else {
            if !message.tool_calls.is_empty() {
                if message.content.is_empty() {
                    item["content"] = Value::Null;
                }
                item["tool_calls"] = message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        json!({
                            "id":call.id,"type":"function",
                            "function":{"name":call.name,"arguments":call.arguments.to_string()}
                        })
                    })
                    .collect();
            }
            messages.push(item);
        }
    }
    let endpoint = if responses {
        if !instructions.is_empty() {
            body["instructions"] = json!(instructions.join("\n"));
        }
        body["input"] = json!(messages);
        if config.extra_body["store"] == false {
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
        "responses"
    } else {
        body["messages"] = json!(messages);
        if config.streaming {
            body["stream_options"] = json!({"include_usage":true});
        }
        "chat/completions"
    };
    let builder = config
        .request(endpoint, body)?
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
    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let mut events = send(&self.0, request, false).await?;
        let mut out = ModelResponse::default();
        out.metadata["provider"] = json!("openai");
        let mut calls = BTreeMap::<u64, Function>::new();
        let mut received = false;
        while let Some(event) = events.next().await? {
            let choices = event["choices"]
                .as_array()
                .ok_or_else(|| self.0.error("missing choices"))?;
            received = true;
            if let Some(usage) = event.get("usage").filter(|u| u.is_object()) {
                out.usage.input_tokens = usage["prompt_tokens"].as_u64().unwrap_or_default();
                out.usage.output_tokens = usage["completion_tokens"].as_u64().unwrap_or_default();
            }
            metadata(&mut out, &event, &event["choices"][0]["finish_reason"]);
            let Some(choice) = choices.first() else {
                continue;
            };
            let msg = &choice[if self.0.streaming { "delta" } else { "message" }];
            if let Some(text) = msg["content"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| msg["refusal"].as_str())
            {
                append(&mut out, &sink, text, self.0.streaming).await?;
            }
            for part in msg["tool_calls"].as_array().into_iter().flatten() {
                let index =
                    part["index"]
                        .as_u64()
                        .unwrap_or_else(|| match calls.last_key_value() {
                            Some((&i, _)) if part["id"].is_null() => i,
                            Some((&i, _)) => i.saturating_add(1),
                            None => 0,
                        });
                let call = calls.entry(index).or_default();
                if let Some(id) = part["id"].as_str() {
                    call.id = id.to_owned();
                }
                let function = &part["function"];
                if let Some(name) = function["name"].as_str() {
                    call.name = name.to_owned();
                }
                if let Some(arguments) = function["arguments"].as_str() {
                    call.arguments.push_str(arguments);
                }
            }
        }
        if !received
            || (self.0.streaming && !events.done && out.metadata["finish_reason"].is_null())
        {
            return Err(self.0.error("incomplete response stream"));
        }
        out.tool_calls = calls
            .into_values()
            .map(Function::finish)
            .collect::<Result<_, _>>()?;
        Ok(out)
    }
}

#[async_trait]
impl Provider for OpenAIResponsesConfig {
    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let mut events = send(&self.0, request, true).await?;
        let mut out = ModelResponse::default();
        out.metadata["provider"] = json!("openai");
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
                    if let Some(text) = event["delta"].as_str() {
                        append(&mut out, &sink, text, true).await?;
                    }
                }
                "response.output_item.added" | "response.output_item.done" => {
                    let item = &event["item"];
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
        out.usage.input_tokens = usage["input_tokens"].as_u64().unwrap_or_default();
        out.usage.output_tokens = usage["output_tokens"].as_u64().unwrap_or_default();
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
        // Terminal events repeat the complete text. Only fall back to it if deltas were absent.
        let needs_text = out.content.is_empty();
        let mut reasoning = vec![];
        for item in items.into_values() {
            match item["type"].as_str() {
                Some("message") if needs_text => {
                    for part in item["content"].as_array().into_iter().flatten() {
                        if let Some(text) =
                            part["text"].as_str().or_else(|| part["refusal"].as_str())
                        {
                            append(&mut out, &sink, text, self.0.streaming).await?;
                        }
                    }
                }
                Some("reasoning") => reasoning.push(item),
                _ => {}
            }
        }
        if !reasoning.is_empty() {
            out.metadata["openai_reasoning"] = json!(reasoning);
        }
        out.tool_calls = calls
            .into_values()
            .map(Function::finish)
            .collect::<Result<_, _>>()?;
        Ok(out)
    }
}
