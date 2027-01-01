use crate::McpError;
use ag2_core::{
    Agent, AgentReply, Conversation, Error, Event, Output, OverflowPolicy, Provider, schema,
};
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, MetaObject, PaginatedRequestParams, ProgressNotificationParam,
        ServerCapabilities, ServerConfig, Tool,
    },
    service::{QuitReason, RequestContext},
    transport::{
        stdio_pipes,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;
use uuid::Uuid;

pub const CONVERSATION_KEY: &str = "ai.ag2/conversation";

/// Serve an agent as an MCP tool. When enabled, handles are bearer capabilities.
/// Legacy connections have an implicit conversation. Modern requests without
/// an explicit handle start fresh.
/// Keep a separate server instance for each authenticated principal.
pub struct McpServer<O, P> {
    agent: Agent<O, P>,
    tool: Tool,
    conversations: Option<Arc<Registry<O>>>,
    legacy_session: Option<Uuid>,
}

impl<O, P> Clone for McpServer<O, P> {
    fn clone(&self) -> Self {
        Self {
            agent: self.agent.clone(),
            tool: self.tool.clone(),
            conversations: self.conversations.clone(),
            legacy_session: self.legacy_session.map(|_| Uuid::new_v4()),
        }
    }
}

struct Registry<O> {
    max: NonZeroUsize,
    ttl: Option<Duration>,
    entries: Mutex<HashMap<String, Arc<Entry<O>>>>,
}

struct Entry<O> {
    conversation: Conversation<O>,
    used: Mutex<Instant>,
    session: Option<Uuid>,
}

struct Lease<O> {
    entry: Arc<Entry<O>>,
    handle: Option<String>,
}

impl<O> Drop for Lease<O> {
    fn drop(&mut self) {
        *self.entry.used.lock().unwrap() = Instant::now();
    }
}

impl<O: Output, P: Provider> McpServer<O, P> {
    pub fn new(agent: Agent<O, P>) -> Self {
        let properties = json!({
            "type":"object",
            "properties":{
                "message":{"type":"string","description":"The message to send to the agent."},
                "context":{"type":"string","description":"Additional context for the message."}
            },
            "additionalProperties": false,
            "required":["message"]
        });
        let mut tool = Tool::new(
            "ask",
            format!("Send a message to the '{}' AG2 agent.", agent.name()),
            properties.as_object().unwrap().clone(),
        );
        let schema = schema::<O>();
        if schema["type"] == "object" {
            tool = tool.with_raw_output_schema(Arc::new(schema.as_object().unwrap().clone()));
        }
        Self {
            agent,
            tool,
            conversations: None,
            legacy_session: Some(Uuid::new_v4()),
        }
        .conversations(NonZeroUsize::new(1024).unwrap(), None)
    }

    pub fn tool_name(mut self, name: impl Into<String>) -> Self {
        self.tool.name = name.into().into();
        self
    }
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.tool.description = Some(description.into().into());
        self
    }
    /// Discard the conversation after each request and omit handles from results.
    pub fn stateless(mut self) -> Self {
        self.conversations = None;
        Arc::make_mut(&mut self.tool.input_schema)["properties"]
            .as_object_mut()
            .unwrap()
            .remove("conversation");
        self
    }
    /// Keep a bounded, process-local registry. Idle expiry is checked on access.
    /// Active turns cannot be evicted to make room for a new conversation.
    pub fn conversations(mut self, max: NonZeroUsize, ttl: Option<Duration>) -> Self {
        let mut description = format!(
            "Use the handle from a previous reply to continue it. Omit to use the current MCP session or start a new conversation. Only the {max} most recently used conversations are retained."
        );
        if let Some(ttl) = ttl {
            description.push_str(&format!(
                " Expires after {} idle seconds.",
                ttl.as_secs_f64()
            ));
        }
        Arc::make_mut(&mut self.tool.input_schema)["properties"]["conversation"] =
            json!({"type":"string","description":description});
        self.conversations = Some(Arc::new(Registry {
            max,
            ttl,
            entries: Mutex::default(),
        }));
        self
    }

    /// Build a Tower service for mounting on a route such as /mcp.
    /// Missing Origin is allowed. Browser origins must be explicitly listed.
    pub fn http_service(
        mut self,
        config: StreamableHttpServerConfig,
    ) -> StreamableHttpService<Self, LocalSessionManager> {
        if !config.legacy_session_mode {
            self.legacy_session = None;
        }
        StreamableHttpService::new(
            move || Ok(self.clone()),
            Default::default(),
            config.enforce_origin_validation(),
        )
    }

    /// Serve one connection until the client closes stdin. Reserve stdout for MCP frames.
    pub async fn serve_stdio(self) -> Result<(), McpError> {
        let server = self
            .serve(stdio_pipes())
            .await
            .map_err(|_| McpError::Connect)?;
        match server.waiting().await {
            Ok(QuitReason::Closed | QuitReason::Cancelled) => Ok(()),
            _ => Err(McpError::Service),
        }
    }

    fn lease(&self, handle: Option<String>, session: Option<Uuid>) -> Result<Lease<O>, ErrorData> {
        let open = || {
            self.agent
                .temporary_conversation()
                .map(|conversation| {
                    Arc::new(Entry {
                        conversation,
                        used: Mutex::new(Instant::now()),
                        session,
                    })
                })
                .map_err(|_| ErrorData::internal_error("unable to open conversation", None))
        };
        let Some(registry) = &self.conversations else {
            if handle.is_some() {
                return Err(ErrorData::invalid_params(
                    "conversations are disabled",
                    None,
                ));
            }
            return Ok(Lease {
                entry: open()?,
                handle: None,
            });
        };
        let mut entries = registry.entries.lock().unwrap();
        if let Some(ttl) = registry.ttl {
            entries.retain(|_, entry| {
                Arc::strong_count(entry) > 1 || entry.used.lock().unwrap().elapsed() < ttl
            });
        }
        if handle.is_none()
            && session.is_some()
            && let Some((id, entry)) = entries.iter().find(|(_, e)| e.session == session)
        {
            return Ok(Lease {
                entry: entry.clone(),
                handle: Some(id.clone()),
            });
        }
        let (handle, entry) = match handle {
            Some(handle) => {
                let entry = entries.get(&handle).cloned().ok_or_else(|| {
                    ErrorData::invalid_params("unknown or expired conversation", None)
                })?;
                (handle, entry)
            }
            None => {
                if entries.len() >= registry.max.get() {
                    let idle = entries
                        .iter()
                        .filter(|(_, entry)| Arc::strong_count(entry) == 1)
                        .min_by_key(|(_, entry)| *entry.used.lock().unwrap())
                        .map(|(key, _)| key.clone())
                        .ok_or_else(|| {
                            ErrorData::internal_error("all conversations are busy", None)
                        })?;
                    entries.remove(&idle);
                }
                let handle = Uuid::new_v4().simple().to_string();
                let entry = open()?;
                entries.insert(handle.clone(), entry.clone());
                (handle, entry)
            }
        };
        Ok(Lease {
            entry,
            handle: Some(handle),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    message: String,
    context: Option<String>,
    conversation: Option<String>,
}

impl<O: Output, P: Provider> ServerHandler for McpServer<O, P> {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new(self.agent.name(), env!("CARGO_PKG_VERSION")),
        )
    }
    fn get_tool(&self, name: &str) -> Option<Tool> {
        (self.tool.name == name).then(|| self.tool.clone())
    }
    async fn list_tools(
        &self,
        params: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        if params.and_then(|p| p.cursor).is_some() {
            return Err(ErrorData::invalid_params("unexpected cursor", None));
        }
        Ok(ListToolsResult::with_all_items(vec![self.tool.clone()]))
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if self.tool.name != request.name {
            return Err(ErrorData::invalid_params("unknown tool", None));
        }
        let args = request.arguments.unwrap_or_default();
        if args.values().any(|value| !value.is_string()) {
            return Err(ErrorData::invalid_params("arguments must be strings", None));
        }
        let input: Ask = serde_json::from_value(Value::Object(args))
            .map_err(|_| ErrorData::invalid_params("invalid ask arguments", None))?;
        let session = self.legacy_session.filter(|_| {
            context
                .protocol_version()
                .is_some_and(|version| version.has_initialize())
        });
        let lease = self.lease(input.conversation, session)?;
        let text = match input.context.filter(|c| !c.is_empty()) {
            Some(ctx) => format!("Context:\n{ctx}\n{}", input.message),
            None => input.message,
        };
        let conversation = &lease.entry.conversation;
        let reply = tokio::select! {
            biased;
            _ = context.ct.cancelled() => Err(Error::Cancelled),
            result = execute(conversation, text, &context) => result,
        };
        if lease.handle.is_none() {
            conversation.close().await;
        }
        let mut result = match reply {
            Ok(reply) if self.tool.output_schema.is_some() => {
                let structured = serde_json::from_str::<Value>(&reply.body)
                    .ok()
                    .filter(Value::is_object)
                    .ok_or_else(|| ErrorData::internal_error("invalid structured reply", None))?;
                CallToolResult::structured(structured)
            }
            Ok(reply) => CallToolResult::success(vec![ContentBlock::text(reply.body)]),
            Err(Error::Cancelled) => {
                CallToolResult::error(vec![ContentBlock::text("Agent cancelled")])
            }
            Err(Error::ApprovalRequired(_)) => {
                CallToolResult::error(vec![ContentBlock::text("Approval required")])
            }
            Err(_) => CallToolResult::error(vec![ContentBlock::text("Agent execution failed")]),
        };
        if let Some(handle) = &lease.handle {
            let mut meta = MetaObject::new();
            meta.0.insert(CONVERSATION_KEY.into(), json!(handle));
            result.meta = Some(meta);
            result.content.push(ContentBlock::text(format!(
                "Conversation handle: {handle}\nPass it back as the 'conversation' argument to continue this conversation."
            )));
        }
        Ok(result.into())
    }
}

async fn execute<O: Output>(
    conversation: &Conversation<O>,
    text: String,
    context: &RequestContext<RoleServer>,
) -> Result<AgentReply<O>, Error> {
    let Some(token) = context.meta.get_progress_token() else {
        return conversation.ask(text).await;
    };
    let mut run = conversation.run(text);
    let mut events = run.subscribe(16, OverflowPolicy::Wait).await?;
    run.start();
    let mut progress = 0.0;
    while let Some(event) = events.recv().await {
        let message = match event {
            Event::ToolCall(_) => "Calling tool",
            Event::ToolResult(_) => "Tool completed",
            _ => continue,
        };
        progress += 1.0;
        let _ = context
            .peer
            .notify_progress(
                ProgressNotificationParam::new(token.clone(), progress).with_message(message),
            )
            .await;
    }
    run.result().await
}
