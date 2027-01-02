//! Gemini Developer API. Uses `GEMINI_API_KEY` or `GOOGLE_API_KEY`.
//! A custom base URL should include the API version (e.g. `/v1beta`).
#![forbid(unsafe_code)]
mod decisions;
pub use decisions::GeminiDecisionsConfig;

use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider};
use ag2_http::{Framing, google, provider_config};
use async_trait::async_trait;

provider_config!(
    /// Gemini generateContent and streamGenerateContent.
    GeminiConfig,
    "Gemini",
    "https://generativelanguage.googleapis.com/v1beta"
);

#[async_trait]
impl Provider for GeminiConfig {
    ag2_http::builtin_tools!(ag2_http::google::gemini);

    fn files(&self) -> ag2_core::FilesApi {
        ag2_http::files::Protocol::Gemini.files(&self.0)
    }

    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("gemini", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let config = &self.0;
        let builder = config
            .request(&google::operation(config)?, google::body(config, request)?)?
            .header(
                "x-goog-api-key",
                config.key_header(&["GEMINI_API_KEY", "GOOGLE_API_KEY"])?,
            );
        let events = config.send(builder, Framing::Sse).await?;
        google::decode(config, events, sink, "gemini").await
    }
}
