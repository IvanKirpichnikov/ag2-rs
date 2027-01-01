//! DashScope HTTP provider for AG2. Set `DASHSCOPE_API_KEY` or call `api_key`.
#![forbid(unsafe_code)]
use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider};
use ag2_http::{chat, provider_config};
use async_trait::async_trait;
use serde_json::{Value, json};

provider_config!(
    /// DashScope HTTP API.
    DashScopeConfig,
    "DashScope",
    "https://dashscope-intl.aliyuncs.com/api/v1"
);

use ag2_core::{BinaryType as Kind, Message, Part};
use ag2_http::Framing;

fn content(message: &Message) -> Result<Value, Error> {
    if message.parts.is_empty() {
        return Ok(json!(message.content));
    }
    let mut parts = Vec::new();
    for input in &message.parts {
        if let Some(text) = input.as_text() {
            if message.parts.len() == 1 {
                return Ok(json!(text));
            }
            parts.push(json!({"text":text}));
            continue;
        }
        let image = match &input.part {
            Part::Binary(b) if b.kind == Kind::Image => b.data_url(),
            Part::Url {
                kind: Kind::Image,
                url,
            } => url.clone(),
            _ => return Err(input.unsupported("DashScope")),
        };
        parts.push(json!({"image":image}));
    }
    Ok(Value::Array(parts))
}

#[async_trait]
impl Provider for DashScopeConfig {
    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("dashscope", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let mut common = chat::body(&self.0, &request, "max_tokens", content)?;
        let mut parameters = json!({"result_format":"message"});
        for key in ["max_tokens", "temperature", "top_p", "tools"] {
            if !common[key].is_null() {
                parameters[key] = common[key].take();
            }
        }
        if self.0.streaming {
            parameters["incremental_output"] = json!(true);
        }
        if let Some(schema) = request.response_schema {
            parameters["response_format"] = json!({"type":"json_schema","json_schema":{"name":"response","schema":schema,"strict":true}});
        }
        let body = json!({"model":self.0.model,"input":{"messages":common["messages"].take()},"parameters":parameters});
        let mut builder = self
            .0
            .request("services/aigc/multimodal-generation/generation", body)?
            .bearer_auth(self.0.require_key(&["DASHSCOPE_API_KEY"])?);
        if self.0.streaming {
            builder = builder.header("X-DashScope-SSE", "enable");
        }
        let mut events = self.0.send(builder, Framing::Sse).await?;
        let mut decoder = chat::Decoder::new(&self.0, "dashscope", sink);
        while let Some(mut event) = events.next().await? {
            if !event["code"].is_null() && event["code"] != "" {
                return Err(self.0.error("API reported an error"));
            }
            if !event["output"].is_object() {
                return Err(self.0.error("missing output"));
            }
            let mut chunk = event["output"].take();
            chunk["id"] = event["request_id"].take();
            chunk["model"] = json!(self.0.model);
            chunk["usage"] = json!({"prompt_tokens":event["usage"]["input_tokens"],"completion_tokens":event["usage"]["output_tokens"],"total_tokens":event["usage"]["total_tokens"]});
            decoder.push(&chunk).await?;
        }
        decoder.finish(events.done)
    }
}
