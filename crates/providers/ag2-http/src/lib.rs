//! Shared transport, streaming and function schema support for AG2's HTTP providers.

use std::{io, pin::Pin, time::Duration};

use ag2_core::{DeltaSink, Error, ModelResponse, ToolCall};
use futures::{
    Stream, StreamExt, TryStreamExt,
    io::{AsyncBufReadExt, BufReader},
};
pub use reqwest::Client;
pub mod builtin;
#[cfg(feature = "chat")]
pub mod chat;
#[cfg(feature = "decisions")]
pub mod decisions;
#[cfg(feature = "files")]
pub mod files;
#[cfg(feature = "google")]
pub mod google;
#[cfg(feature = "responses")]
pub mod responses;
use reqwest::{RequestBuilder, header::HeaderValue};
use serde_json::{Value, json};
use uuid::Uuid;

#[cfg(feature = "test-support")]
pub mod testing;

/// Generates the common builder methods on each concrete provider type.
#[macro_export]
macro_rules! provider_config {
    ($(#[$attr:meta])* $name:ident, $provider:literal, $base_url:literal $(, $options:ty)?) => {
        $(#[$attr])*
        #[derive(Clone)]
        #[must_use]
        pub struct $name($crate::Settings $(, $options)?);

        impl $name {
            /// Select a model. Streaming is disabled by default.
            pub fn new(model: impl Into<String>) -> Self {
                Self($crate::Settings::new($provider, model.into(), $base_url) $(, <$options>::default())?)
            }
            /// Set credentials explicitly, overriding the provider environment variable.
            pub fn api_key(mut self, key: impl Into<String>) -> Self {
                self.0.api_key = Some(key.into());
                self
            }
            /// Set the service root. The provider appends its endpoint path.
            pub fn base_url(mut self, url: impl Into<String>) -> Self {
                self.0.base_url = url.into();
                self
            }
            /// Forward text to the delta sink as it arrives.
            pub fn streaming(mut self, enabled: bool) -> Self {
                self.0.streaming = enabled;
                self
            }
            pub fn temperature(mut self, value: f64) -> Self {
                self.0.temperature = Some(value);
                self
            }
            pub fn top_p(mut self, value: f64) -> Self {
                self.0.top_p = Some(value);
                self
            }
            /// Limit generated tokens unless overridden in the model request.
            pub fn max_output_tokens(mut self, limit: u64) -> Self {
                self.0.max_output_tokens = Some(limit);
                self
            }
            /// Bound the duration of a request, including reading a streamed response.
            pub fn timeout(mut self, timeout: std::time::Duration) -> Self {
                self.0.timeout = Some(timeout);
                self
            }
            /// Merge provider-specific JSON fields into each request.
            pub fn extra_body(mut self, fields: serde_json::Value) -> Self {
                self.0.extend_body(fields);
                self
            }
            /// Supply an existing reqwest client, including its redirect and TLS policy.
            pub fn http_client(mut self, client: $crate::Client) -> Self {
                self.0.client = Some(client);
                self
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($name))
                    .field("model", &self.0.model)
                    .field("streaming", &self.0.streaming)
                    .finish_non_exhaustive()
            }
        }
    };
}

#[derive(Clone)]
pub struct Settings {
    pub provider: &'static str,
    pub model: String,
    pub base_url: String,
    pub api_key: Option<String>,
    pub streaming: bool,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_output_tokens: Option<u64>,
    pub timeout: Option<Duration>,
    pub extra_body: Value,
    pub client: Option<Client>,
    builtins: Vec<builtin::Entry>,
}

/// Check a single opaque path segment before composing a resource URL.
pub fn resource_id(id: &str) -> Result<&str, Error> {
    if id.is_empty()
        || matches!(id, "." | "..")
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.~".contains(&c))
    {
        return Err(Error::Config("invalid provider resource ID".into()));
    }
    Ok(id)
}

impl Settings {
    pub fn new(provider: &'static str, model: String, base_url: &str) -> Self {
        Self {
            provider,
            model,
            base_url: base_url.to_owned(),
            api_key: None,
            streaming: false,
            temperature: None,
            top_p: None,
            max_output_tokens: None,
            timeout: None,
            extra_body: json!({}),
            builtins: Vec::new(),
            // A cross-host redirect must not forward a custom API key header.
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok(),
        }
    }

    /// Builder options accumulate in order. Preserve invalid input until request validation.
    pub fn extend_body(&mut self, fields: Value) {
        if let Some(fields) = fields.as_object() {
            if self.extra_body.is_object() {
                merge(&mut self.extra_body, fields);
            }
        } else {
            self.extra_body = fields;
        }
    }

    pub fn sampling(&self, options: &mut Value, top_p_key: &str) {
        if let Some(value) = self.temperature {
            options["temperature"] = json!(value);
        }
        if let Some(value) = self.top_p {
            options[top_p_key] = json!(value);
        }
    }

    pub fn key(&self, variables: &[&str]) -> Option<String> {
        self.api_key
            .clone()
            .or_else(|| variables.iter().find_map(|name| std::env::var(name).ok()))
            .filter(|key| !key.is_empty())
    }

    pub fn require_key(&self, variables: &[&str]) -> Result<String, Error> {
        self.key(variables).ok_or_else(|| {
            self.error(&format!(
                "set {} or provide an API key",
                variables.join(" or ")
            ))
        })
    }

    pub fn error(&self, description: &str) -> Error {
        Error::Provider(format!("{}: {description}", self.provider))
    }

    /// File and container requests share the HTTP client and timeout.
    /// Model-specific body overrides never apply to these endpoints.
    pub fn resource(&self, method: reqwest::Method, url: &str) -> Result<RequestBuilder, Error> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| self.error("cannot initialize HTTP client"))?;
        let mut builder = client.request(method, url);
        if let Some(timeout) = self.timeout {
            builder = builder.timeout(timeout);
        }
        Ok(builder)
    }

    pub fn request(&self, path: &str, mut body: Value) -> Result<RequestBuilder, Error> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| self.error("cannot initialize HTTP client"))?;
        if self.model.trim().is_empty() {
            return Err(self.error("a model name is required"));
        }
        let fields = self
            .extra_body
            .as_object()
            .ok_or_else(|| self.error("extra_body must be a JSON object"))?;
        let included = body["include"].clone();
        merge(&mut body, fields);
        self.merge_includes(&mut body, &included)?;
        let mut builder = client
            .post(format!("{}/{path}", self.base_url.trim_end_matches('/')))
            .json(&body);
        if let Some(timeout) = self.timeout {
            builder = builder.timeout(timeout);
        }
        Ok(builder)
    }

    pub fn key_header(&self, variables: &[&str]) -> Result<HeaderValue, Error> {
        let mut value = HeaderValue::from_str(&self.require_key(variables)?)
            .map_err(|_| self.error("invalid API key header"))?;
        value.set_sensitive(true);
        Ok(value)
    }

    /// Keep URLs, request headers and server-supplied error bodies out of errors.
    pub async fn execute(&self, request: RequestBuilder) -> Result<reqwest::Response, Error> {
        let response = self.execute_with_status(request).await?;
        if !response.status().is_success() {
            return Err(self.error(&format!("HTTP {}", response.status())));
        }
        Ok(response)
    }

    /// Retain the status for APIs with distinct refusal codes. Callers must
    /// check it and keep server-supplied messages out of errors.
    pub async fn execute_with_status(
        &self,
        request: RequestBuilder,
    ) -> Result<reqwest::Response, Error> {
        request.send().await.map_err(|error| {
            self.error(if error.is_timeout() {
                "request timed out"
            } else if error.is_connect() {
                "connection failed"
            } else if error.is_builder() {
                "invalid request configuration"
            } else {
                "request failed"
            })
        })
    }

    pub async fn send(&self, request: RequestBuilder, framing: Framing) -> Result<Events, Error> {
        let response = self.execute(request).await?;
        let source = if self.streaming {
            let bytes = response
                .bytes_stream()
                .map_err(|_| io::Error::other("stream failed"));
            Source::Lines(
                Box::pin(BufReader::new(bytes.into_async_read()).lines()),
                framing,
            )
        } else {
            let body = response
                .json()
                .await
                .map_err(|_| self.error("invalid JSON response"))?;
            Source::Single(Some(body))
        };
        Ok(Events {
            provider: self.provider,
            source,
            done: false,
        })
    }
}

fn merge(body: &mut Value, fields: &serde_json::Map<String, Value>) {
    for (key, value) in fields {
        if let Some(children) = value.as_object().filter(|_| body[key].is_object()) {
            merge(&mut body[key], children);
        } else {
            body[key] = value.clone();
        }
    }
}

#[derive(Clone, Copy)]
pub enum Framing {
    Sse,
    Ndjson,
}

enum Source {
    Single(Option<Value>),
    Lines(
        Pin<Box<dyn Stream<Item = io::Result<String>> + Send>>,
        Framing,
    ),
}

pub struct Events {
    provider: &'static str,
    source: Source,
    /// True for a received SSE completion sentinel, distinct from an early EOF.
    pub done: bool,
}

impl Events {
    /// Read one JSON record, keeping framing independent of network packet boundaries.
    pub async fn next(&mut self) -> Result<Option<Value>, Error> {
        if self.done {
            return Ok(None);
        }
        let event = match &mut self.source {
            Source::Single(value) => value.take(),
            Source::Lines(lines, framing) => {
                let mut data = String::new();
                while let Some(line) = lines.next().await {
                    let line = line.map_err(|_| {
                        Error::Provider(format!(
                            "{}: reading response stream failed",
                            self.provider
                        ))
                    })?;
                    match framing {
                        Framing::Ndjson if !line.trim().is_empty() => {
                            data = line;
                            break;
                        }
                        Framing::Sse if line.is_empty() && !data.is_empty() => break,
                        Framing::Sse => {
                            if let Some(value) = line.strip_prefix("data:") {
                                data.push_str(value.strip_prefix(' ').unwrap_or(value));
                                data.push('\n');
                            }
                        }
                        Framing::Ndjson => {}
                    }
                }
                match data.trim() {
                    "" => None,
                    "[DONE]" => {
                        self.done = true;
                        None
                    }
                    data => Some(serde_json::from_str(data).map_err(|_| {
                        Error::Provider(format!(
                            "{}: invalid JSON in response stream",
                            self.provider
                        ))
                    })?),
                }
            }
        };
        if let Some(event) = &event
            && (!event["error"].is_null() || event["type"] == "error")
        {
            return Err(Error::Provider(format!(
                "{}: API reported an error",
                self.provider
            )));
        }
        Ok(event)
    }
}

/// Deliver one complete typed part. The durable copy stays in model order.
pub async fn append_part(
    out: &mut ModelResponse,
    sink: &DeltaSink,
    part: ag2_core::Input,
    streaming: bool,
) -> Result<(), Error> {
    if streaming {
        sink.part(part.clone()).await?;
    }
    out.push_part(part);
    Ok(())
}

/// Append visible text and respect backpressure or cancellation from the runtime.
pub async fn append(
    out: &mut ModelResponse,
    sink: &DeltaSink,
    text: &str,
    streaming: bool,
) -> Result<(), Error> {
    if !text.is_empty() {
        if out.parts.is_empty() {
            out.content.push_str(text);
        } else {
            out.push_part(ag2_core::Input::text(text));
        }
        if streaming {
            sink.text(text).await?;
        }
    }
    Ok(())
}

pub fn new_call_id() -> String {
    format!("call_{}", Uuid::new_v4().simple())
}

pub fn tool_call(id: &str, name: &str, arguments: Value) -> Result<ToolCall, Error> {
    if id.is_empty() || name.is_empty() {
        return Err(Error::Provider("missing function call id or name".into()));
    }
    let arguments = match arguments {
        Value::String(raw) => serde_json::from_str(&raw)
            .map_err(|_| Error::Provider("invalid function arguments JSON".into()))?,
        value => value,
    };
    if !arguments.is_object() {
        return Err(Error::Provider(
            "function arguments must be a JSON object".into(),
        ));
    }
    Ok(ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    })
}

pub fn object_schema(parameters: &Value) -> Value {
    let mut schema = parameters.as_object().cloned().unwrap_or_default();
    schema.insert("type".into(), json!("object"));
    schema.entry("properties").or_insert_with(|| json!({}));
    Value::Object(schema)
}

/// Visit only schema nodes. Property names can themselves be schema keywords.
pub fn walk_schema(schema: &mut Value, visit: fn(&mut serde_json::Map<String, Value>)) {
    let Some(node) = schema.as_object_mut() else {
        return;
    };
    visit(node);
    for key in ["properties", "$defs", "definitions"] {
        if let Some(children) = node.get_mut(key).and_then(Value::as_object_mut) {
            for child in children.values_mut() {
                walk_schema(child, visit);
            }
        }
    }
    for key in ["anyOf", "allOf", "oneOf", "prefixItems"] {
        if let Some(children) = node.get_mut(key).and_then(Value::as_array_mut) {
            for child in children {
                walk_schema(child, visit);
            }
        }
    }
    if let Some(items) = node.get_mut("items") {
        walk_schema(items, visit);
    }
}
