//! OpenAI Chat Completions, Responses and Decisions providers.
//! All three use `OPENAI_API_KEY` unless overridden with `api_key`. A custom
//! `base_url` should include the API version (e.g. `http://localhost:8000/v1`).
#![forbid(unsafe_code)]
pub mod containers;
mod decisions;
pub use decisions::OpenAIDecisionsConfig;

use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider};
use ag2_http::{chat, provider_config, responses};
use async_trait::async_trait;
use serde_json::json;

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

#[async_trait]
impl Provider for OpenAICompletionsConfig {
    fn files(&self) -> ag2_core::FilesApi {
        ag2_http::files::Protocol::OpenAI.files(&self.0)
    }

    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("openai-completions", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let mut body = chat::body(&self.0, &request, "max_completion_tokens", |message| {
            responses::content(message, false, "openai")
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
    ag2_http::builtin_tools!(ag2_http::responses::openai);

    fn files(&self) -> ag2_core::FilesApi {
        ag2_http::files::Protocol::OpenAI.files(&self.0)
    }

    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("openai-responses", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        responses::complete(&self.0, request, sink, "OPENAI_API_KEY", "openai").await
    }
}
