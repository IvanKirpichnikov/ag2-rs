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
        if message.role == Role::Tool {
            let id = message
                .tool_call_id
                .ok_or_else(|| config.error("tool result missing call id"))?;
            messages.push(if responses {
                json!({"type":"function_call_output","call_id":id,"output":message.content})
            } else {
                json!({"role":"tool","tool_call_id":id,"content":message.content})
            });
            continue;
        }
        let mut item = json!({"role":message.role,"content":message.content});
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
