//! Offline search with a scripted agent. A loopback server supplies all responses.
#[path = "../tests/support/http.rs"]
#[allow(dead_code)]
mod http;
use ag2::{
    Agent, Event, Part, ToolCall,
    tools::{DuckDuckSearchTool, PerplexitySearchToolkit, TavilySearchTool},
};
use ag2_testing::{Step, TestConfig};
use http::{Reply, Server};
use serde_json::{Value, json};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let links =
        json!([{"url":"https://doc.test","title":"Rust","snippet":"guide","date":"2026-01-01"}]);
    let fixtures = [
        json!({"query":"rust","results":[{"title":"Rust","url":"https://doc.test","content":"guide","score":0.97}],"answer":"read"}),
        json!({"id":"s","results":links}),
        json!({"id":"c","model":"sonar","created":1700000000,
            "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"read [1]"}}],
            "search_results":links, "citations":["https://doc.test"],
            "images":[{"image_url":"https://doc.test/book.jpg","width":120,"height":120}]}),
    ];
    let server = Server::new([
        Reply::bytes("text/html",r#"<div class="result"><a class="result__a" href="https://doc.test">Rust</a><a class="result__snippet">guide</a></div>"#),
        Reply::json(fixtures[0].clone()),Reply::json(fixtures[1].clone()),Reply::json(fixtures[2].clone())
    ]).await;
    let http = reqwest::Client::builder().no_proxy().build()?;
    let duck = DuckDuckSearchTool::new()
        .base_url(&server.url)
        .http_client(http.clone());
    let tavily = TavilySearchTool::new()
        .base_url(&server.url)
        .http_client(http.clone())
        .api_key("local")
        .max_results(2);
    let kit = PerplexitySearchToolkit::new()
        .base_url(&server.url)
        .http_client(http)
        .api_key("local");
    let call = |name| Step::from(ToolCall::new(name, json!({"query":"rust"})));
    let model = TestConfig::new([
        call("duckduckgo_search"),
        call("tavily_search"),
        call("perplexity_search"),
        call("perplexity_answer"),
        Step::from("done"),
    ]);
    let reply = Agent::new("desk", model)
        .tool(duck)
        .tool(tavily)
        .tools(kit)
        .ask("Find Rust docs")
        .await?;
    assert!(reply.tool_errors.is_empty());
    let mut results = Vec::new();
    for event in reply
        .history()
        .await?
        .iter()
        .filter(|e| matches!(e, Event::ToolResult(_)))
    {
        let parts = event
            .tool_output()?
            .parts
            .into_iter()
            .map(|p| match p.part {
                Part::Data { data } => data,
                Part::Url { url, .. } => Value::String(url),
                _ => panic!("unexpected search output"),
            })
            .collect::<Vec<_>>();
        results.push(parts);
    }
    let requests = server.finish().await;
    let bodies: Vec<_> = requests[1..].iter().map(http::Request::json).collect();
    println!(
        "{}",
        json!({"fixtures":fixtures,"bodies":bodies,"results":results})
    );
    Ok(())
}
