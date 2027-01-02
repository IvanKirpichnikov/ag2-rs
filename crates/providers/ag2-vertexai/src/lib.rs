//! Google Vertex AI generateContent with a bearer token or a token source.
#![forbid(unsafe_code)]
use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider};
use ag2_http::{Framing, google, provider_config};
use async_trait::async_trait;
use std::{future::Future, pin::Pin, sync::Arc};

type TokenFuture = Pin<Box<dyn Future<Output = Result<String, Error>> + Send>>;
type TokenSource = Arc<dyn Fn() -> TokenFuture + Send + Sync>;

#[derive(Default, Clone)]
struct VertexOptions {
    project: Option<String>,
    location: Option<String>,
    source: Option<TokenSource>,
}

provider_config!(
    /// Vertex AI. Set a project, an optional location and OAuth access credentials.
    VertexAIConfig,
    "Vertex AI",
    "",
    VertexOptions
);

impl VertexAIConfig {
    /// Google Cloud project ID or project number. Defaults to GOOGLE_CLOUD_PROJECT.
    pub fn project(mut self, name: impl Into<String>) -> Self {
        self.1.project = Some(name.into());
        self
    }

    /// The location defaults to GOOGLE_CLOUD_LOCATION, then global.
    pub fn location(mut self, name: impl Into<String>) -> Self {
        self.1.location = Some(name.into());
        self
    }

    /// Use a short-lived access token for this configuration.
    pub fn access_token(mut self, token: impl Into<String>) -> Self {
        self.1.source = None;
        self.api_key(token)
    }

    /// Resolve a current OAuth access token on every request.
    pub fn token_source<F, Fut>(mut self, get: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<String, Error>> + Send + 'static,
    {
        self.1.source = Some(Arc::new(move || Box::pin(get())));
        self
    }
}

fn valid(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

#[async_trait]
impl Provider for VertexAIConfig {
    ag2_http::builtin_tools!(ag2_http::google::vertex);

    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("vertexai", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let mut config = self.0.clone();
        let project = self
            .1
            .project
            .clone()
            .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT").ok())
            .filter(|s| valid(s))
            .ok_or_else(|| config.error("a valid project is required"))?;
        let location = self
            .1
            .location
            .clone()
            .or_else(|| std::env::var("GOOGLE_CLOUD_LOCATION").ok())
            .unwrap_or_else(|| "global".into());
        if !valid(&location) {
            return Err(config.error("invalid location"));
        }
        if config.base_url.is_empty() {
            config.base_url = if location == "global" {
                "https://aiplatform.googleapis.com/v1".to_owned()
            } else {
                format!("https://{location}-aiplatform.googleapis.com/v1")
            };
        }
        let path = format!(
            "projects/{project}/locations/{location}/publishers/google/{}",
            google::operation(&config)?
        );
        let body = google::body(&config, request)?;
        let token = match &self.1.source {
            Some(get) => get()
                .await
                .map_err(|_| config.error("access token source failed"))?,
            None => config.require_key(&["GOOGLE_OAUTH_ACCESS_TOKEN"])?,
        };
        if token.is_empty() {
            return Err(config.error("empty access token"));
        }
        let builder = config.request(&path, body)?.bearer_auth(token);
        let events = config.send(builder, Framing::Sse).await?;
        google::decode(&config, events, sink, "vertexai").await
    }
}
