use crate::{AgentContext, Budget, Error, Input, Scope, ToolCall, ToolResult, ToolSchema};
use async_trait::async_trait;
use froodi::async_impl::Container;
use schemars::JsonSchema;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    any::{Any, TypeId},
    collections::BTreeMap,
    sync::Arc,
};
use tower::{ServiceExt, service_fn, util::BoxCloneSyncService};

/// A dependency scope is private to one invocation. Models never receive this object.
#[derive(Clone)]
pub struct Context {
    pub task: Option<crate::Task>,
    pub human: crate::HumanInput,
    pub conversation_id: String,
    pub call_id: String,
    pub variables: crate::Variables,
    pub container: Container,
    pub(crate) scope: Arc<Scope>,
    pub(crate) parent: AgentContext,
    pub(crate) budget: Budget,
}
impl Context {
    pub async fn input(
        &self,
        message: impl Into<String>,
    ) -> Result<String, crate::HumanInputError> {
        self.human.input(message).await
    }
    pub async fn ask<T: Send + 'static>(
        &self,
        question: crate::HumanQuestion<T>,
    ) -> Result<T, crate::HumanInputError> {
        self.human.ask(question).await
    }
    /// Run one operation in a nested Froodi Step and await its finalizers.
    pub async fn step<T, F: Future<Output = Result<T, Error>>>(
        &self,
        operation: impl FnOnce(Context) -> F,
    ) -> Result<T, Error> {
        let scope = self.scope.child(froodi::DefaultScope::Step)?;
        let result = operation(Context {
            container: scope.container.clone(),
            scope: scope.clone(),
            ..self.clone()
        })
        .await;
        scope.close().await;
        result
    }
    pub async fn get<T: Send + Sync + 'static>(&self) -> Result<Arc<T>, Error> {
        self.container
            .get::<T>()
            .await
            .map_err(|e| Error::Dependency(e.to_string()))
    }
    pub async fn transient<T: Send + 'static>(&self) -> Result<T, Error> {
        self.container
            .get_transient::<T>()
            .await
            .map_err(|e| Error::Dependency(e.to_string()))
    }
}

/// A locally defined tool. Both JSON schemas are inferred from the Rust types.
#[async_trait]
pub trait Tool: Send + Sync + 'static {
    type Input: DeserializeOwned + JsonSchema + Send;
    type Output: Serialize + JsonSchema + Send + 'static;
    type Error: std::error::Error + Send + Sync + 'static;
    fn name(&self) -> &str;
    fn description(&self) -> &str {
        ""
    }
    async fn call(&self, input: Self::Input, context: Context)
    -> Result<Self::Output, Self::Error>;
}

#[derive(Clone)]
pub struct ToolRequest {
    pub call: ToolCall,
    pub context: Context,
}
pub type ToolService = BoxCloneSyncService<ToolRequest, ToolResult, Error>;

// Only explicitly typed Rust return values can control the run. A JSON
// object from an external API containing {"final":true} is still plain data.
fn output<T: Serialize + 'static>(value: T) -> Result<ToolResult, Error> {
    let typed = &value as &dyn Any;
    if let Some(result) = typed.downcast_ref::<ToolResult>() {
        return Ok(result.clone());
    }
    if let Some(part) = typed.downcast_ref::<Input>() {
        return Ok(part.clone().into());
    }
    Ok(serde_json::to_value(value)?.into())
}

#[derive(Clone)]
pub struct RegisteredTool {
    pub schema: ToolSchema,
    pub(crate) service: ToolService,
    pub(crate) idempotent: bool,
    pub(crate) approval: bool,
    pub(crate) discovered: bool,
}
impl RegisteredTool {
    pub fn new<T: Tool>(tool: T) -> Self {
        let schema = ToolSchema {
            name: tool.name().to_owned(),
            description: tool.description().to_owned(),
            parameters: crate::schema::<T::Input>(),
            output_schema: (TypeId::of::<T::Output>() != TypeId::of::<ToolResult>()
                && TypeId::of::<T::Output>() != TypeId::of::<Input>())
            .then(crate::schema::<T::Output>),
        };
        let tool = Arc::new(tool);
        Self::dynamic(
            schema,
            service_fn(move |request: ToolRequest| {
                let tool = tool.clone();
                async move {
                    let input = serde_json::from_value(request.call.arguments)?;
                    let result =
                        tool.call(input, request.context)
                            .await
                            .map_err(|source| Error::Tool {
                                name: request.call.name,
                                source: Box::new(source),
                            })?;
                    output(result)
                }
            }),
        )
    }
    pub fn dynamic<S>(schema: ToolSchema, service: S) -> Self
    where
        S: tower::Service<ToolRequest, Error = Error> + Clone + Send + Sync + 'static,
        S::Future: Send + 'static,
        S::Response: Into<ToolResult> + Send + 'static,
    {
        Self {
            schema,
            service: BoxCloneSyncService::new(service.map_response(Into::into)),
            idempotent: false,
            approval: false,
            discovered: false,
        }
    }
    /// Mark a tool discovered from an external catalog. A local definition
    /// always takes precedence and the first catalog wins among remote tools.
    pub fn discovered(mut self) -> Self {
        self.discovered = true;
        self
    }
    pub fn register(self, tools: &mut BTreeMap<String, Self>) {
        let name = self.schema.name.clone();
        if self.discovered {
            tools.entry(name).or_insert(self);
        } else {
            tools.insert(name, self);
        }
    }
    pub fn idempotent(mut self) -> Self {
        self.idempotent = true;
        self
    }
    pub fn approval_required(mut self) -> Self {
        self.approval = true;
        self
    }
    pub fn layer<L, S>(mut self, layer: L) -> Self
    where
        L: tower::Layer<ToolService, Service = S>,
        S: tower::Service<ToolRequest, Response = ToolResult, Error = Error>
            + Clone
            + Send
            + Sync
            + 'static,
        S::Future: Send + 'static,
    {
        self.service = BoxCloneSyncService::new(layer.layer(self.service));
        self
    }
}
impl<T: Tool> From<T> for RegisteredTool {
    fn from(tool: T) -> Self {
        Self::new(tool)
    }
}
