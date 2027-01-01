//! Ollama chat provider. Local use requires no credentials. `OLLAMA_API_KEY`
//! or an explicit key enables Bearer authentication.
#![forbid(unsafe_code)]

use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider, Role};
use ag2_http::{Framing, append, new_call_id, object_schema, provider_config, tool_call};
use async_trait::async_trait;
use serde_json::{Value, json};

provider_config!(
    /// Ollama provider. Uses the local service at port 11434 by default.
    OllamaConfig,
    "Ollama",
    "http://localhost:11434"
);

impl OllamaConfig {
    /// Set the server root, e.g. `http://localhost:11434`.
    pub fn host(self, host: impl Into<String>) -> Self {
        self.base_url(host)
    }

    fn body(&self, request: ModelRequest) -> Result<Value, Error> {
        let config = &self.0;
        let messages: Vec<Value> = request
            .messages
            .iter()
            .map(|message| {
                let mut item = json!({"role":message.role,"content":message.content});
                let mut images = vec![];
                for input in &message.parts {
                    match &input.part {
                        ag2_core::Part::Text { .. } | ag2_core::Part::Data { .. } => {}
                        ag2_core::Part::Binary(b)
                            if b.kind == ag2_core::BinaryType::Image
                                && message.role == Role::User =>
                        {
                            images.push(b.base64())
                        }
                        _ => return Err(input.unsupported("Ollama")),
                    }
                }
                if !images.is_empty() {
                    item["images"] = json!(images);
                }
                if message.role == Role::Tool
                    && let Some(name) = &message.name
                {
                    item["tool_name"] = json!(name);
                }
                if !message.tool_calls.is_empty() {
                    item["tool_calls"] = message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "function":{"name":call.name,"arguments":call.arguments}
                            })
                        })
                        .collect();
                }
                Ok(item)
            })
            .collect::<Result<_, Error>>()?;
        let mut body = json!({"model":config.model,"stream":config.streaming,"messages":messages});
        let mut options = json!({});
        config.sampling(&mut options, "top_p");
        if let Some(limit) = request.max_output_tokens.or(config.max_output_tokens) {
            options["num_predict"] = json!(limit);
        }
        if options != json!({}) {
            body["options"] = options;
        }
        if !request.tools.is_empty() {
            body["tools"] = request.tools.iter().map(|tool| json!({"type":"function","function":{
                "name":tool.name,"description":tool.description,"parameters":object_schema(&tool.parameters)
            }})).collect();
        }
        if let Some(schema) = request.response_schema {
            body["format"] = schema;
        }
        Ok(body)
    }
}

#[async_trait]
impl Provider for OllamaConfig {
    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("ollama", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let config = &self.0;
        let path = if config.base_url.trim_end_matches('/').ends_with("/api") {
            "chat"
        } else {
            "api/chat"
        };
        let mut builder = config.request(path, self.body(request)?)?;
        if let Some(key) = config.key(&["OLLAMA_API_KEY"]) {
            builder = builder.bearer_auth(key);
        }
        let mut events = config.send(builder, Framing::Ndjson).await?;
        let mut out = ModelResponse::default();
        out.metadata["provider"] = json!("ollama");
        out.metadata["model"] = json!(config.model);
        while let Some(event) = events.next().await? {
            let message = &event["message"];
            if !message.is_object() && !(config.streaming && event["done"] == true) {
                return Err(config.error("missing message"));
            }
            if let Some(text) = message["content"].as_str() {
                append(&mut out, &sink, text, config.streaming).await?;
            }
            for call in message["tool_calls"].as_array().into_iter().flatten() {
                let function = &call["function"];
                let id = call["id"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(new_call_id);
                out.tool_calls.push(tool_call(
                    &id,
                    function["name"].as_str().unwrap_or_default(),
                    function["arguments"].clone(),
                )?);
            }
            if let Some(model) = event.get("model") {
                out.metadata["model"] = model.clone();
            }
            if event["done"] == true || !config.streaming {
                let prompt_tokens = event["prompt_eval_count"].as_u64();
                let completion_tokens = event["eval_count"].as_u64();
                out.set_usage(ag2_core::UsageDetails {
                    prompt_tokens,
                    completion_tokens,
                    total_tokens: ag2_core::UsageDetails::sum([prompt_tokens, completion_tokens]),
                    ..Default::default()
                });
                out.metadata["finish_reason"] = event["done_reason"].clone();
                return Ok(out);
            }
        }
        Err(config.error("incomplete response stream"))
    }
}
