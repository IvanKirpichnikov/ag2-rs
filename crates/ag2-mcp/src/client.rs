use crate::McpError;
use ag2_core::{Error, RegisteredTool, ToolRequest, ToolSchema};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient,
    model::{CallToolRequestParams, CallToolResult, PaginatedRequestParams, ProtocolVersion, Tool},
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::{process::Command, sync::RwLock, time::timeout};
use tokio_util::sync::CancellationToken;
use tower::service_fn;

type Session = RunningService<RoleClient, ()>;

enum Endpoint {
    Stdio(Box<dyn Fn() -> Command + Send + Sync>),
    Http(String),
}

/// Immutable discovery and invocation settings. Create a new builder to change endpoints.
pub struct McpClientBuilder {
    endpoint: Endpoint,
    prefix: String,
    allowed: Option<BTreeSet<String>>,
    blocked: BTreeSet<String>,
    approval: bool,
    timeout: Duration,
    max_bytes: usize,
    max_pages: usize,
    auto: bool,
    headers: HeaderMap,
    bearer: Option<String>,
}

impl McpClientBuilder {
    fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            prefix: String::new(),
            allowed: None,
            blocked: BTreeSet::new(),
            approval: false,
            timeout: Duration::from_secs(30),
            max_bytes: 1024 * 1024,
            max_pages: 1000,
            auto: false,
            headers: HeaderMap::new(),
            bearer: None,
        }
    }

    /// Prefix the model-visible name. Filters and calls use the original name.
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }
    pub fn allowed_tools(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.allowed = Some(names.into_iter().map(Into::into).collect());
        self
    }
    pub fn blocked_tools(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.blocked = names.into_iter().map(Into::into).collect();
        self
    }
    pub fn approval_required(mut self) -> Self {
        self.approval = true;
        self
    }
    pub fn timeout(mut self, duration: Duration) -> Self {
        self.timeout = duration;
        self
    }
    pub fn max_message_size(mut self, bytes: usize) -> Self {
        self.max_bytes = bytes;
        self
    }
    pub fn max_pages(mut self, limit: usize) -> Self {
        self.max_pages = limit;
        self
    }
    /// Try server/discover and fall back to the initialize handshake.
    pub fn auto_discover(mut self) -> Self {
        self.auto = true;
        self
    }
    pub fn headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
        self
    }
    /// An explicit Authorization header takes precedence.
    pub fn bearer_auth(mut self, token: impl Into<String>) -> Self {
        self.bearer = Some(token.into());
        self
    }

    /// Connect and load the complete catalog. No partially discovered tools
    /// escape if a later page fails.
    pub async fn connect(self) -> Result<McpToolkit, McpError> {
        if self.timeout.is_zero() || self.max_pages == 0 || self.max_bytes == 0 {
            return Err(McpError::Config("limits must be positive"));
        }
        let mode = if self.auto {
            ClientLifecycleMode::Auto {
                preferred_versions: vec![ProtocolVersion::LATEST],
                legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
            }
        } else {
            ClientLifecycleMode::Initialize
        };
        let transport = match self.endpoint {
            Endpoint::Stdio(command) => {
                if self.bearer.is_some() || !self.headers.is_empty() {
                    return Err(McpError::Config("HTTP headers require an HTTP endpoint"));
                }
                Transport::Stdio(command, self.max_bytes)
            }
            Endpoint::Http(uri) => {
                let url = reqwest::Url::parse(&uri).map_err(|_| McpError::Config("invalid URL"))?;
                if !matches!(url.scheme(), "http" | "https")
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.fragment().is_some()
                {
                    return Err(McpError::Config(
                        "expected HTTP(S) URL without user info or fragment",
                    ));
                }
                let mut headers = self.headers;
                if !headers.contains_key(AUTHORIZATION)
                    && let Some(token) = self.bearer
                {
                    let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                        .map_err(|_| McpError::Config("invalid bearer token"))?;
                    value.set_sensitive(true);
                    headers.insert(AUTHORIZATION, value);
                }
                let settings = StreamableHttpClientTransportConfig::with_uri(uri)
                    .max_sse_event_size(self.max_bytes)
                    .max_json_response_size(self.max_bytes)
                    .control_request_timeout(self.timeout)
                    .custom_headers(
                        headers
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect(),
                    );
                let mut builder = reqwest::Client::builder()
                    .connect_timeout(self.timeout)
                    .redirect(reqwest::redirect::Policy::none());
                // Local tools should never leave the machine via a system HTTP proxy.
                if matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) {
                    builder = builder.no_proxy();
                }
                let client = builder.build().map_err(|_| McpError::Connect)?;
                Transport::Http(client, Box::new(settings))
            }
        };
        let connection = Arc::new(Connection {
            mode,
            transport,
            stop: CancellationToken::new(),
            active: RwLock::new(()),
            timeout: self.timeout,
        });
        let catalog = timeout(self.timeout, async {
            let session = connection.session().await?;
            let result = catalog(&session, self.max_pages).await;
            session.cancel().await.map_err(|_| McpError::Service)?;
            result
        })
        .await
        .map_err(|_| McpError::Timeout)??;
        let mut seen = HashSet::new();
        let tools = catalog
            .into_iter()
            .filter(|tool| {
                let name = tool.name.as_ref();
                self.allowed
                    .as_ref()
                    .is_none_or(|names| names.contains(name))
                    && !self.blocked.contains(name)
                    && seen.insert(name.to_owned())
            })
            .map(|tool| {
                let proxy = proxy(&self.prefix, tool, connection.clone());
                if self.approval {
                    proxy.approval_required()
                } else {
                    proxy
                }
            })
            .collect();
        Ok(McpToolkit { tools, connection })
    }
}

async fn catalog(session: &Session, max_pages: usize) -> Result<Vec<Tool>, McpError> {
    let mut tools = Vec::new();
    let mut cursors = HashSet::new();
    let mut params = None;
    for _ in 0..max_pages {
        let page = session
            .list_tools(params)
            .await
            .map_err(|_| McpError::Discovery)?;
        tools.extend(page.tools);
        let Some(cursor) = page.next_cursor else {
            return Ok(tools);
        };
        if !cursors.insert(cursor.clone()) {
            return Err(McpError::RepeatedCursor);
        }
        params = Some(PaginatedRequestParams::default().with_cursor(Some(cursor)));
    }
    Err(McpError::PageLimit)
}

enum Transport {
    Stdio(Box<dyn Fn() -> Command + Send + Sync>, usize),
    Http(reqwest::Client, Box<StreamableHttpClientTransportConfig>),
}

struct Connection {
    mode: ClientLifecycleMode,
    transport: Transport,
    stop: CancellationToken,
    active: RwLock<()>,
    timeout: Duration,
}

impl Connection {
    // Share HTTP pooling and catalog metadata, never a remote MCP session
    // between independent tool calls. Legacy servers can key memory by session.
    async fn session(&self) -> Result<Session, McpError> {
        match &self.transport {
            Transport::Stdio(make, limit) => {
                let (process, _) = TokioChildProcess::builder(make())
                    .max_line_length(*limit)
                    .spawn()
                    .map_err(|_| McpError::Connect)?;
                ().serve_with_lifecycle(process, self.mode.clone()).await
            }
            Transport::Http(client, settings) => {
                let transport = StreamableHttpClientTransport::with_client(
                    client.clone(),
                    (**settings).clone(),
                );
                ().serve_with_lifecycle(transport, self.mode.clone()).await
            }
        }
        .map_err(|_| McpError::Connect)
    }

    async fn call(&self, name: String, arguments: Value) -> Result<CallToolResult, McpError> {
        let Value::Object(args) = arguments else {
            return Err(McpError::Config("MCP arguments must be a JSON object"));
        };
        let request = CallToolRequestParams::new(name).with_arguments(args);
        let _guard = self.active.read().await;
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(McpError::Closed),
            result = timeout(self.timeout, async {
                let session = self.session().await?;
                let result = session.call_tool(request).await.map_err(|_| McpError::Call);
                session.cancel().await.map_err(|_| McpError::Service)?;
                result
            }) => result.map_err(|_| McpError::Timeout)?,
        }
    }
}

/// A snapshot of one server's tools and the settings used for discovery.
#[derive(Clone)]
pub struct McpToolkit {
    tools: Vec<RegisteredTool>,
    connection: Arc<Connection>,
}
impl McpToolkit {
    /// Start a trusted executable without a shell. The factory supplies the
    /// same launch configuration for discovery and each isolated tool call.
    pub fn stdio(command: impl Fn() -> Command + Send + Sync + 'static) -> McpClientBuilder {
        McpClientBuilder::new(Endpoint::Stdio(Box::new(command)))
    }
    pub fn http(endpoint: impl Into<String>) -> McpClientBuilder {
        McpClientBuilder::new(Endpoint::Http(endpoint.into()))
    }
    pub fn tools(&self) -> &[RegisteredTool] {
        &self.tools
    }
    /// Cancel active requests and reject subsequent calls from all clones.
    pub async fn close(&self) {
        self.connection.stop.cancel();
        let _idle = self.connection.active.write().await;
    }
}
impl IntoIterator for McpToolkit {
    type Item = RegisteredTool;
    type IntoIter = std::vec::IntoIter<Self::Item>;
    fn into_iter(self) -> Self::IntoIter {
        self.tools.into_iter()
    }
}

fn proxy(prefix: &str, tool: Tool, connection: Arc<Connection>) -> RegisteredTool {
    let name = tool.name.into_owned();
    let schema = ToolSchema {
        name: format!("{prefix}{name}"),
        description: tool.description.unwrap_or_default().into_owned(),
        parameters: Value::Object(Arc::unwrap_or_clone(tool.input_schema)),
        output_schema: tool
            .output_schema
            .map(|s| Value::Object(Arc::unwrap_or_clone(s))),
    };
    RegisteredTool::dynamic(
        schema,
        service_fn(move |request: ToolRequest| {
            let connection = connection.clone();
            let remote_name = name.clone();
            async move {
                connection
                    .call(remote_name, request.call.arguments)
                    .await
                    .and_then(content)
                    .map_err(|source| Error::Tool {
                        name: request.call.name,
                        source: Box::new(source),
                    })
            }
        }),
    )
    .discovered()
}

fn content(result: CallToolResult) -> Result<ag2_core::ToolResult, McpError> {
    use ag2_core::{BinaryType as Kind, Input, ToolResult};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use rmcp::model::{ContentBlock, ResourceContents};
    if result.is_error == Some(true) {
        let text = result
            .content
            .iter()
            .filter_map(|part| part.as_text().map(|t| t.text.as_str()))
            .collect::<Vec<_>>();
        return Err(McpError::Tool(text.join("\n")));
    }
    if result.content.is_empty() {
        return Ok(ToolResult::new(
            result.structured_content.unwrap_or(Value::Null),
        ));
    }
    let decode = |raw: &str| STANDARD.decode(raw).map_err(|_| McpError::Call);
    let kind = |mime: &str| match mime.split('/').next() {
        Some("image") => Kind::Image,
        Some("audio") => Kind::Audio,
        Some("video") => Kind::Video,
        Some("text") => Kind::Document,
        _ if mime == "application/pdf" => Kind::Document,
        _ => Kind::Binary,
    };
    let mut inputs = Vec::new();
    for block in result.content {
        let input = match block {
            ContentBlock::Text(t) => Input::text(t.text),
            ContentBlock::Image(i) => Input::image(decode(&i.data)?, i.mime_type),
            ContentBlock::Audio(a) => Input::audio(decode(&a.data)?, a.mime_type),
            ContentBlock::ResourceLink(link) => Input::url(
                kind(link.mime_type.as_deref().unwrap_or_default()),
                link.uri,
            ),
            ContentBlock::Resource(r) => match r.resource {
                ResourceContents::TextResourceContents { text, .. } => Input::text(text),
                ResourceContents::BlobResourceContents {
                    blob, mime_type, ..
                } => {
                    let mime = mime_type.unwrap_or_else(|| "application/octet-stream".into());
                    Input::binary(kind(&mime), decode(&blob)?, mime)
                }
                _ => return Err(McpError::Call),
            },
            _ => return Err(McpError::Call),
        };
        inputs.push(input);
    }
    Ok(ToolResult::new(inputs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ag2_core::{BinaryType, Input};
    use rmcp::model::{AudioContent, ContentBlock, ImageContent, Resource};
    #[test]
    fn media_is_mapped_without_losing_order_or_forwarding_mcp_private_metadata() {
        let mut reply = CallToolResult::success(vec![
            ContentBlock::text("map"),
            ContentBlock::Image(ImageContent::new("eA==", "image/png")),
            ContentBlock::Audio(AudioContent::new("eQ==", "audio/wav")),
            ContentBlock::embedded_text("resource://example", "hello"),
            ContentBlock::resource_link(
                Resource::new("https://example.com/doc", "document")
                    .with_mime_type("application/pdf"),
            ),
        ]);
        let mut meta = rmcp::model::MetaObject::new();
        meta.0.insert("private".into(), true.into());
        reply.meta = Some(meta);
        let result = content(reply).unwrap();
        assert_eq!(
            result.parts,
            [
                Input::text("map"),
                Input::image(b"x", "image/png"),
                Input::audio(b"y", "audio/wav"),
                Input::text("hello"),
                Input::url(BinaryType::Document, "https://example.com/doc"),
            ]
        );
        assert!(result.metadata.is_empty());
    }
}
