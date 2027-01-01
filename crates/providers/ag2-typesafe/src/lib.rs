//! TypeSafe Jev decision API. Select an output type with Agent::response_schema.
#![forbid(unsafe_code)]
mod questions;
use ag2_core::{BinaryType, DeltaSink, Error, ModelRequest, ModelResponse, Part, Provider, Role};
use ag2_http::provider_config;
use async_trait::async_trait;
use questions::Questions;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Relative image coordinates between 0 and 1.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct BoundingBox {
    #[schemars(range(min = 0., max = 1.))]
    pub top: f64,
    #[schemars(range(min = 0., max = 1.))]
    pub bottom: f64,
    #[schemars(range(min = 0., max = 1.))]
    pub left: f64,
    #[schemars(range(min = 0., max = 1.))]
    pub right: f64,
}

#[derive(Default, Clone)]
struct Options {
    threshold: Option<f64>,
    criteria: BTreeMap<String, String>,
}

provider_config!(
    /// TypeSafe systemOne. Uses TYPESAFE_API_KEY unless overridden.
    TypeSafeConfig,
    "TypeSafe",
    "https://api.typesafe.ai/v1",
    Options
);
impl Default for TypeSafeConfig {
    fn default() -> Self {
        Self::new("jev-latest")
    }
}
impl TypeSafeConfig {
    /// Inclusive threshold for a boolean classification. Defaults to 0.5.
    pub fn boolean_threshold(mut self, threshold: f64) -> Self {
        self.1.threshold = Some(threshold);
        self
    }
    /// Describe individual outcomes of a single question.
    pub fn criteria<K: Into<String>, V: Into<String>>(
        mut self,
        values: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        self.1.criteria = values
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        self
    }
}

fn state(request: ModelRequest) -> Result<(String, Value, Value), Error> {
    let mut system = Vec::new();
    let mut messages = Vec::new();
    let mut assets = json!({});
    for message in request.messages {
        if message.role == Role::System {
            system.push(message.content);
            continue;
        }
        if message.role == Role::Assistant && message.content.is_empty() {
            continue;
        }
        let mut parts = Vec::new();
        for input in &message.parts {
            let value = match &input.part {
                Part::Text { content } => json!(content),
                Part::Data { data } => data.clone(),
                Part::Binary(b) if b.kind == BinaryType::Image => {
                    let format = match b.media_type.as_str() {
                        "image/png" => "png",
                        "image/jpeg" => "jpg",
                        _ => return Err(input.unsupported("TypeSafe")),
                    };
                    let key = uuid::Uuid::new_v4().simple().to_string();
                    assets[&key] = json!({"type":"image","format":format,"data_base64":b.base64()});
                    json!(key)
                }
                _ => return Err(input.unsupported("TypeSafe")),
            };
            parts.push(value);
        }
        let content = match parts.len() {
            0 => json!(message.content),
            1 => parts.remove(0),
            _ => Value::Array(parts),
        };
        messages.push(json!({"role":message.role,"content":content}));
    }
    Ok((system.join("\n"), Value::Array(messages), assets))
}

#[async_trait]
impl Provider for TypeSafeConfig {
    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("typesafe", &self.0.model))
    }

    async fn complete(
        &self,
        mut request: ModelRequest,
        _sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        if self.0.streaming || !request.tools.is_empty() {
            return Err(Error::Config(
                "TypeSafe supports non-streaming decisions without tools".into(),
            ));
        }
        let threshold = self.1.threshold.unwrap_or(0.5);
        if !(0.0..=1.0).contains(&threshold) {
            return Err(Error::Config(
                "boolean threshold must be between 0 and 1".into(),
            ));
        }
        let schema = request
            .response_schema
            .take()
            .ok_or_else(|| Error::Config("TypeSafe requires a typed decision schema".into()))?;
        let (prompt, state, assets) = state(request)?;
        let images = assets != json!({});
        let questions = Questions::from_schema(&schema, &prompt, &self.1.criteria, images)?;
        let mut body = json!({"model":self.0.model,"state":state,"questions":questions.wire()});
        if images {
            body["assets"] = assets;
        }
        let mut builder = self
            .0
            .request("systemone", body)?
            .bearer_auth(self.0.require_key(&["TYPESAFE_API_KEY"])?);
        if images {
            builder = builder.header("TypeSafe-Danger-Zone-Images", "true");
        }
        let result: Value = self
            .0
            .execute(builder)
            .await?
            .json()
            .await
            .map_err(|_| self.0.error("invalid JSON response"))?;
        let mut response = ModelResponse::text(questions.render(&result["answers"], threshold)?);
        response.metadata =
            json!({"provider":"typesafe","model":result["model"],"answers":result["answers"]});
        if response.metadata["model"].is_null() {
            response.metadata["model"] = json!(self.0.model);
        }
        let prompt_tokens = result["usage"]["input_tokens"].as_u64();
        let completion_tokens = result["usage"]["output_tokens"].as_u64();
        response.set_usage(ag2_core::UsageDetails {
            prompt_tokens,
            completion_tokens,
            total_tokens: ag2_core::UsageDetails::sum([prompt_tokens, completion_tokens]),
            ..Default::default()
        });
        Ok(response)
    }
}
