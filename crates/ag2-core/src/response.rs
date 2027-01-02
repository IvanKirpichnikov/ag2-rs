//! Choose a wire schema independently of the application's return type.
use crate::{Error, Output, ResponseSchemaSpec, Scope, schema};
use froodi::async_impl::Container;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use std::{any::TypeId, fmt, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseErrorKind {
    Syntax,
    Incomplete,
    TypeMismatch,
    Handler,
}

/// Safe to display. The response itself is available only by explicit access.
/// Neither serde's original error nor a handler error is attached as a source.
pub struct ResponseError {
    pub kind: ResponseErrorKind,
    pub line: Option<usize>,
    pub column: Option<usize>,
    body: Arc<str>,
}
impl ResponseError {
    pub fn body(&self) -> &str {
        &self.body
    }
    fn invalid(body: Arc<str>, error: serde_json::Error) -> Self {
        use serde_json::error::Category;
        let kind = match error.classify() {
            Category::Eof => ResponseErrorKind::Incomplete,
            Category::Syntax | Category::Io => ResponseErrorKind::Syntax,
            Category::Data => ResponseErrorKind::TypeMismatch,
        };
        Self {
            kind,
            line: Some(error.line()),
            column: Some(error.column()),
            body,
        }
    }
    fn rejected(body: Arc<str>) -> Self {
        Self {
            kind: ResponseErrorKind::Handler,
            line: None,
            column: None,
            body,
        }
    }
}
impl fmt::Display for ResponseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.kind {
            ResponseErrorKind::Syntax => "invalid response JSON",
            ResponseErrorKind::Incomplete => "incomplete response JSON",
            ResponseErrorKind::TypeMismatch => "response does not match the expected type",
            ResponseErrorKind::Handler => "response handler rejected the result",
        })?;
        if let (Some(line), Some(column)) = (self.line, self.column) {
            write!(f, " at line {line}, column {column}")?;
        }
        Ok(())
    }
}
impl fmt::Debug for ResponseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl std::error::Error for ResponseError {}

/// Data and dependencies available while the request's Froodi scope is open.
#[derive(Clone)]
pub struct ResponseContext {
    pub conversation_id: Arc<str>,
    pub metadata: Arc<Value>,
    pub variables: crate::Variables,
    body: Arc<str>,
    container: Container,
}
impl ResponseContext {
    pub fn body(&self) -> &str {
        &self.body
    }
    pub async fn get<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        self.container
            .get::<T>()
            .await
            .map_err(|e| Error::Dependency(e.to_string()))
    }
}

type Decoder<T> =
    Arc<dyn Fn(ResponseContext) -> BoxFuture<'static, Result<T, ResponseError>> + Send + Sync>;

/// A typed response contract. Transformations change only the application
/// result. The inner schema still describes the JSON the model must produce.
pub struct ResponseSchema<T> {
    wire: Option<Arc<ResponseSchemaSpec>>,
    template: Option<Arc<str>>,
    decoder: Decoder<T>,
}
impl<T> Clone for ResponseSchema<T> {
    fn clone(&self) -> Self {
        Self {
            wire: self.wire.clone(),
            template: self.template.clone(),
            decoder: self.decoder.clone(),
        }
    }
}
impl<T: Output> Default for ResponseSchema<T> {
    fn default() -> Self {
        Self::new()
    }
}
impl<T: Output> ResponseSchema<T> {
    pub fn new() -> Self {
        Self {
            wire: response_schema::<T>()
                .map(ResponseSchemaSpec::generated)
                .map(Arc::new),
            template: None,
            decoder: Arc::new(|ctx| {
                Box::pin(async move {
                    decode(&ctx.body).map_err(|e| ResponseError::invalid(ctx.body, e))
                })
            }),
        }
    }
}
impl ResponseSchema<String> {
    pub(crate) fn raw(spec: ResponseSchemaSpec) -> Self {
        Self {
            wire: Some(Arc::new(spec)),
            ..Self::new()
        }
    }
}
impl<T: Send + 'static> ResponseSchema<T> {
    /// Move the wire schema into the system message. Local validation stays active.
    pub fn prompted(mut self) -> PromptedSchema<T> {
        self.template=Some("Reply only with valid JSON matching this schema. Omit Markdown and explanations.\n{schema}".into());
        PromptedSchema(self)
    }
    /// Synchronously transform a parsed value. Application errors remain private.
    pub fn map<U: Send + 'static, E, F>(self, f: F) -> ResponseSchema<U>
    where
        F: Fn(T) -> Result<U, E> + Send + Sync + 'static,
    {
        self.then(move |value, _| std::future::ready(f(value).map_err(|_| ())))
    }

    /// Transform a parsed value using asynchronous, request-scoped dependencies.
    pub fn then<U: Send + 'static, E, F, Fut>(self, f: F) -> ResponseSchema<U>
    where
        F: Fn(T, ResponseContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<U, E>> + Send + 'static,
    {
        let f = Arc::new(f);
        ResponseSchema {
            wire: self.wire,
            template: self.template,
            decoder: Arc::new(move |ctx| {
                let f = f.clone();
                let parsed = (self.decoder)(ctx.clone());
                Box::pin(async move {
                    let value = parsed.await?;
                    let body = ctx.body.clone();
                    f(value, ctx)
                        .await
                        .map_err(|_| ResponseError::rejected(body))
                })
            }),
        }
    }
    pub fn json_schema(&self) -> Option<&Value> {
        self.spec().map(|s| &s.json_schema)
    }
    pub fn spec(&self) -> Option<&ResponseSchemaSpec> {
        if self.template.is_none() {
            self.wire.as_deref()
        } else {
            None
        }
    }
    pub fn system_prompt(&self) -> Option<String> {
        let template = self.template.as_ref()?;
        let schema = &self.wire.as_ref()?.json_schema;
        Some(template.replace("{schema}", &schema.to_string()))
    }
    pub(crate) async fn validate(
        &self,
        body: &str,
        metadata: &Value,
        id: &str,
        scope: &Scope,
        variables: &crate::Variables,
    ) -> Result<T, Error> {
        let ctx = ResponseContext {
            body: body.into(),
            conversation_id: id.into(),
            metadata: Arc::new(metadata.clone()),
            variables: variables.clone(),
            container: scope.container.clone(),
        };
        Ok((self.decoder)(ctx).await?)
    }
}

/// Prompt-based JSON for providers without a native structured response mode.
pub struct PromptedSchema<T>(ResponseSchema<T>);
impl<T> Clone for PromptedSchema<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T: Output> Default for PromptedSchema<T> {
    fn default() -> Self {
        Self::new()
    }
}
impl<T: Output> PromptedSchema<T> {
    pub fn new() -> Self {
        ResponseSchema::new().prompted()
    }
}
impl<T> PromptedSchema<T> {
    /// Each literal {schema} is replaced with the wire schema.
    pub fn template(mut self, template: impl Into<Arc<str>>) -> Self {
        self.0.template = Some(template.into());
        self
    }
    pub fn system_prompt(&self) -> Option<String>
    where
        T: Send + 'static,
    {
        self.0.system_prompt()
    }
}
impl<T> From<PromptedSchema<T>> for ResponseSchema<T> {
    fn from(schema: PromptedSchema<T>) -> Self {
        schema.0
    }
}

fn response_schema<O: Output>() -> Option<Value> {
    if TypeId::of::<O>() == TypeId::of::<String>() {
        return None;
    }
    let response = schema::<O>();
    if response["type"] == "object" {
        return Some(response);
    }
    // AG2 embeds primitives, tuples, lists and unions under "data". Generate
    // the outer schema together with its definitions so local refs stay valid.
    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Embedded<T> {
        data: T,
    }
    let mut wrapper = schema::<Embedded<O>>();
    wrapper["title"] = ResponseSchemaSpec::EMBEDDED_TITLE.into();
    Some(wrapper)
}
fn decode<O: Output>(body: &str) -> Result<O, serde_json::Error> {
    if TypeId::of::<O>() == TypeId::of::<String>() {
        return serde_json::from_value(Value::String(body.into()));
    }
    // Plain JSON remains valid for tools returning a typed value directly and
    // scripted providers. Never unwrap a struct that has its own "data" field.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Embedded<T> {
        data: T,
    }
    if body.trim_start().starts_with('{')
        && schema::<O>()["type"] != "object"
        && let Ok(value) = serde_json::from_str::<Embedded<O>>(body)
    {
        return Ok(value.data);
    }
    serde_json::from_str(body)
}
