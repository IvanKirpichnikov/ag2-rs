//! Z.ai HTTP provider for AG2. Set `ZAI_API_KEY` or call `api_key`.
#![forbid(unsafe_code)]
use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider};
use ag2_http::{chat, provider_config};
use async_trait::async_trait;
use serde_json::{Value, json};

provider_config!(
    /// Z.ai HTTP API.
    ZAIConfig,
    "Z.ai",
    "https://api.z.ai/api/paas/v4"
);

impl ZAIConfig {
    /// Enable or disable extended thinking on supported models.
    pub fn thinking(self, enabled: bool) -> Self {
        self.extra_body(json!({"thinking":{"type":if enabled {"enabled"}else{"disabled"}}}))
    }
    /// Request streamed tool argument fragments.
    pub fn tool_stream(self, enabled: bool) -> Self {
        self.extra_body(json!({"tool_stream":enabled}))
    }
}

fn describe_schema(body: &mut Value, schema: Value) -> Result<(), Error> {
    // Z.ai supports JSON mode. Carry the shape in the system prompt.
    body["response_format"] = json!({"type":"json_object"});
    let format = chat::strict_schema(schema, false);
    let instruction = format!(
        "Return only a JSON object matching the following JSON Schema.\n{}",
        format["schema"]
    );
    let messages = body["messages"]
        .as_array_mut()
        .ok_or_else(|| Error::Config("missing messages".into()))?;
    if let Some(first) = messages
        .first_mut()
        .filter(|msg| msg["role"] == "system" && msg["content"].is_string())
    {
        first["content"] = json!(format!(
            "{}\n{}",
            first["content"].as_str().unwrap_or_default(),
            instruction
        ));
    } else {
        messages.insert(0, json!({"role":"system","content":instruction}));
    }
    Ok(())
}

#[async_trait]
impl Provider for ZAIConfig {
    fn files(&self) -> ag2_core::FilesApi {
        ag2_http::files::Protocol::Zai.files(&self.0)
    }

    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("zai", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let mut body = chat::body(&self.0, &request, "max_tokens", |msg| {
            chat::parts(msg, |i| Err(i.unsupported("Z.ai")))
        })?;
        if let Some(schema) = request.response_schema {
            describe_schema(&mut body, schema)?;
        }
        chat::send(&self.0, "ZAI_API_KEY", "zai", body, sink).await
    }
}
