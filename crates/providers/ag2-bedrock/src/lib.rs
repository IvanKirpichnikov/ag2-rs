//! Amazon Bedrock Converse with API keys or AWS Signature Version 4.
//! Supports streaming Amazon EventStream frames and the JSON Converse response.
#![forbid(unsafe_code)]
mod auth;
mod mapping;
mod stream;

use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider};
use ag2_http::provider_config;
use async_trait::async_trait;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};

const MODEL_PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'.')
    .remove(b'-')
    .remove(b'_')
    .remove(b'~');

#[derive(Clone, Default)]
struct Options {
    region: Option<String>,
    credentials: Option<SharedCredentialsProvider>,
}

provider_config!(
    /// Amazon Bedrock Runtime. Use a Bedrock bearer API key or an AWS credential provider.
    BedrockConfig,
    "Amazon Bedrock",
    "",
    Options
);

impl BedrockConfig {
    /// Set the region used for the endpoint and AWS request signature.
    pub fn region(mut self, name: impl Into<String>) -> Self {
        self.1.region = Some(name.into());
        self
    }

    /// Supply refreshable AWS credentials, for example from aws_config.
    pub fn credentials_provider(mut self, provider: impl ProvideCredentials + 'static) -> Self {
        self.1.credentials = Some(SharedCredentialsProvider::new(provider));
        self
    }

    /// A model-specific option in additionalModelRequestFields.
    pub fn additional_fields(self, fields: Value) -> Self {
        self.extra_body(json!({"additionalModelRequestFields":fields}))
    }
}

#[async_trait]
impl Provider for BedrockConfig {
    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("bedrock", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let mut config = self.0.clone();
        let region = self
            .1
            .region
            .clone()
            .or_else(|| std::env::var("AWS_REGION").ok())
            .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
            .filter(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            })
            .ok_or_else(|| config.error("a valid AWS region is required"))?;
        if config.base_url.is_empty() {
            let suffix = if region.starts_with("cn-") {
                "amazonaws.com.cn"
            } else {
                "amazonaws.com"
            };
            config.base_url = format!("https://bedrock-runtime.{region}.{suffix}");
        }
        let model = &config.model;
        if model == "." || model == ".." {
            return Err(config.error("invalid model id"));
        }
        let operation = if config.streaming {
            "converse-stream"
        } else {
            "converse"
        };
        let path = format!(
            "model/{}/{operation}",
            utf8_percent_encode(model, MODEL_PATH)
        );
        let body = mapping::request(&config, request)?;
        let builder = config.request(&path, body)?;
        let builder =
            auth::authorize(builder, &config, &region, self.1.credentials.as_ref()).await?;
        let response = config.execute(builder).await?;
        if config.streaming {
            stream::read(&config, response, sink).await
        } else {
            let reply: Value = response
                .json()
                .await
                .map_err(|_| config.error("invalid JSON response"))?;
            mapping::response(
                &config,
                &reply["output"]["message"]["content"],
                &reply["usage"],
                &reply["stopReason"],
            )
        }
    }
}
