use ag2_core::{Agent, Error, RegisteredTool, ToolCall, ToolRequest, ToolSchema};
use ag2_mcp::{McpError, McpServer, McpToolkit};
use ag2_testing::{Step, TestConfig};
use axum::{
    Router,
    extract::Request,
    middleware::{self, Next},
};
use reqwest::header::{AUTHORIZATION, HeaderMap};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower::service_fn;

async fn listen(router: Router, stop: CancellationToken) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
            .unwrap();
    });
    format!("http://{addr}/mcp")
}

#[derive(Clone, Default)]
struct Catalog {
    pages: Arc<Mutex<Vec<Option<String>>>>,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    repeat: bool,
}
impl ServerHandler for Catalog {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
    async fn list_tools(
        &self,
        params: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let cursor = params.and_then(|p| p.cursor);
        self.pages.lock().unwrap().push(cursor.clone());
        let schema = json!({"type":"object","properties":{"query":{"type":"string"}}});
        let tool = |name| {
            Tool::new(
                name,
                "Search documents",
                schema.as_object().unwrap().clone(),
            )
        };
        let mut result = if cursor.is_none() {
            ListToolsResult::with_all_items(vec![tool("skip"), tool("blocked")])
        } else {
            ListToolsResult::with_all_items(vec![tool("search"), tool("fail")])
        };
        if cursor.is_none() || self.repeat {
            result.next_cursor = Some("next".into());
        }
        Ok(result)
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.into_owned();
        self.calls.lock().unwrap().push((
            name.clone(),
            Value::Object(request.arguments.unwrap_or_default()),
        ));
        Ok(if name == "fail" {
            CallToolResult::error(vec![ContentBlock::text("sensitive remote details")])
        } else {
            CallToolResult::success(vec![ContentBlock::text("found")])
        }
        .into())
    }
}

async fn catalog(server: Catalog, stop: CancellationToken) -> String {
    let config = StreamableHttpServerConfig::default().with_cancellation_token(stop.clone());
    let service: StreamableHttpService<Catalog, LocalSessionManager> =
        StreamableHttpService::new(move || Ok(server.clone()), Default::default(), config);
    listen(Router::new().route_service("/mcp", service), stop).await
}

fn script(tool: &str) -> TestConfig {
    TestConfig::new([
        Step::from(ToolCall::new(tool, json!({"query":"Rust"}))),
        Step::from("ok"),
    ])
}

#[tokio::test]
async fn catalogs_are_filtered_before_prefixing_and_pinned_to_the_connection() {
    let stop = CancellationToken::new();
    let remote = Catalog::default();
    let url = catalog(remote.clone(), stop.clone()).await;
    let kit = McpToolkit::http(url)
        .allowed_tools(["blocked", "search"])
        .blocked_tools(["blocked"])
        .prefix("docs_")
        .connect()
        .await
        .unwrap();
    assert_eq!(kit.tools().len(), 1);
    let schema = &kit.tools()[0].schema;
    assert_eq!(schema.name, "docs_search");
    assert_eq!(schema.parameters["properties"]["query"]["type"], "string");
    let provider = script("docs_search");
    let agent = Agent::new("reader", provider.clone()).tools(kit.clone());
    for _ in 0..2 {
        let response = agent.ask("go").await.unwrap();
        assert_eq!(response.body, "ok");
        assert!(response.tool_errors.is_empty());
    }
    assert_eq!(*remote.pages.lock().unwrap(), [None, Some("next".into())]);
    assert_eq!(
        remote.calls.lock().unwrap()[0],
        ("search".to_string(), json!({"query":"Rust"}))
    );
    assert_eq!(provider.requests()[1].messages[2].content, "found");
    kit.close().await;
    assert_eq!(agent.ask("closed").await.unwrap().tool_errors.len(), 1);
    assert_eq!(remote.calls.lock().unwrap().len(), 2);
    stop.cancel();
}

#[tokio::test]
async fn discovery_rejects_repeated_and_excessive_pages() {
    let stop = CancellationToken::new();
    let remote = Catalog {
        repeat: true,
        ..Catalog::default()
    };
    let url = catalog(remote.clone(), stop.clone()).await;
    assert!(matches!(
        McpToolkit::http(&url).connect().await,
        Err(McpError::RepeatedCursor)
    ));
    assert_eq!(remote.pages.lock().unwrap().len(), 2);
    assert!(matches!(
        McpToolkit::http(&url).max_pages(1).connect().await,
        Err(McpError::PageLimit)
    ));
    stop.cancel();
}

#[tokio::test]
async fn local_approval_and_the_first_server_win_regardless_of_registration_order() {
    let stop = CancellationToken::new();
    let a = Catalog::default();
    let b = Catalog::default();
    let first = McpToolkit::http(catalog(a.clone(), stop.clone()).await)
        .connect()
        .await
        .unwrap();
    let second = McpToolkit::http(catalog(b.clone(), stop.clone()).await)
        .connect()
        .await
        .unwrap();
    let local = RegisteredTool::dynamic(
        ToolSchema {
            name: "search".into(),
            ..Default::default()
        },
        service_fn(|_: ToolRequest| async { Ok(json!("local")) }),
    )
    .approval_required();
    for agent in [
        Agent::new("a", script("search"))
            .tool(local.clone())
            .tools(first.clone()),
        Agent::new("a", script("search"))
            .tools(first.clone())
            .tool(local),
    ] {
        assert!(matches!(
            agent.ask("go").await,
            Err(Error::ApprovalRequired(_))
        ));
    }
    assert!(a.calls.lock().unwrap().is_empty());
    let agent = Agent::new("a", script("search"))
        .tools(first.clone())
        .tools(second.clone());
    agent.ask("go").await.unwrap();
    assert_eq!(a.calls.lock().unwrap().len(), 1);
    assert!(b.calls.lock().unwrap().is_empty());
    first.close().await;
    second.close().await;
    stop.cancel();
}

#[tokio::test]
async fn mcp_tool_errors_stay_private() {
    let stop = CancellationToken::new();
    let tools = McpToolkit::http(catalog(Catalog::default(), stop.clone()).await)
        .connect()
        .await
        .unwrap();
    let agent = Agent::new("a", script("fail")).tools(tools.clone());
    let reply = agent.ask("go").await.unwrap();
    assert!(
        reply.tool_errors[0]
            .to_string()
            .contains("sensitive remote details")
    );
    assert!(
        !serde_json::to_string(&reply.history().await.unwrap())
            .unwrap()
            .contains("sensitive")
    );
    tools.close().await;
    stop.cancel();
}

#[tokio::test]
async fn real_agent_to_agent_calls_work_over_streamable_http_in_both_protocol_modes() {
    for auto in [false, true] {
        let stop = CancellationToken::new();
        let model = TestConfig::new(["remote answer"]);
        let service = McpServer::new(Agent::new("expert", model.clone()))
            .tool_name("expert")
            .http_service(
                StreamableHttpServerConfig::default().with_cancellation_token(stop.clone()),
            );
        let router = Router::new()
            .route_service("/mcp", service)
            .layer(middleware::from_fn(|req: Request, next: Next| async move {
                assert_eq!(req.headers()[AUTHORIZATION], "Bearer explicit");
                next.run(req).await
            }));
        let url = listen(router, stop.clone()).await;
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(&url)
            .bearer_auth("explicit")
            .header("origin", "https://untrusted.invalid")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, "Bearer explicit".parse().unwrap());
        let builder = McpToolkit::http(url).bearer_auth("unused").headers(headers);
        let tools = if auto {
            builder.auto_discover()
        } else {
            builder
        }
        .connect()
        .await
        .unwrap();
        let client_model = TestConfig::new([
            Step::from(ToolCall::new("expert", json!({"message":"what?"}))),
            Step::from("summary"),
        ]);
        let agent = Agent::new("reader", client_model.clone()).tools(tools.clone());
        let response = agent.ask("go").await.unwrap();
        assert!(
            response.tool_errors.is_empty(),
            "{:?}",
            response.tool_errors
        );
        assert_eq!(model.requests()[0].messages[0].content, "what?");
        let answer = &client_model.requests()[1].messages[2].content;
        assert!(answer.starts_with("remote answer\nConversation handle: "));
        let other = agent.ask("separate conversation").await.unwrap();
        assert!(other.tool_errors.is_empty());
        assert_eq!(model.requests()[1].messages.len(), 1);
        assert_ne!(client_model.requests()[3].messages[2].content, *answer);
        tools.close().await;
        stop.cancel();
    }
}
