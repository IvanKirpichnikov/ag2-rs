//! xAI HTTP provider for AG2. Set `XAI_API_KEY` or call `api_key`.
#![forbid(unsafe_code)]
use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider};
use ag2_http::{chat, provider_config};
use async_trait::async_trait;
use serde_json::{Value, json};

provider_config!(
    /// xAI HTTP API.
    XAIConfig,
    "xAI",
    "https://api.x.ai/v1"
);

use ag2_core::{BinaryType as Kind, Part, Role};

#[async_trait]
impl Provider for XAIConfig {
    ag2_http::builtin_tools!(ag2_http::responses::xai);

    fn files(&self) -> ag2_core::FilesApi {
        ag2_http::files::Protocol::Xai.files(&self.0)
    }

    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("xai", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        // Only the Responses endpoint supports hosted tools and file IDs.
        if self.0.has_builtins()
            || request
                .messages
                .iter()
                .flat_map(|m| &m.parts)
                .any(|p| matches!(p.part, Part::FileId { .. }))
        {
            return ag2_http::responses::complete(&self.0, request, sink, "XAI_API_KEY", "xai")
                .await;
        }
        let mut body = chat::body(&self.0, &request, "max_tokens", |msg| {
            if msg.role == Role::Tool && msg.parts.iter().all(|i| i.as_text().is_some()) {
                return Ok(json!(msg.content));
            }
            chat::parts(msg, |input| {
                if msg.role != Role::User {
                    return Err(input.unsupported("xAI"));
                }
                let (url, metadata) = match &input.part {
                    Part::Binary(b) if b.kind == Kind::Image => (b.data_url(), &b.vendor_metadata),
                    Part::Url {
                        kind: Kind::Image,
                        url,
                    } => (url.clone(), &input.metadata),
                    _ => return Err(input.unsupported("xAI")),
                };
                let mut image: Value = json!({"url":url});
                if let Some(detail) = metadata.get("detail") {
                    image["detail"] = detail.clone();
                }
                Ok(json!({"type":"image_url","image_url":image}))
            })
        })?;
        if let Some(schema) = request.response_schema {
            body["response_format"] =
                json!({"type":"json_schema","json_schema":chat::strict_schema(schema,true)});
        }
        if self.0.streaming {
            body["stream_options"] = json!({"include_usage":true});
        }
        chat::send(&self.0, "XAI_API_KEY", "xai", body, sink).await
    }
}
