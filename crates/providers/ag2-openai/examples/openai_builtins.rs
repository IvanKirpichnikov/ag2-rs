//! Offline example. Read a Responses fixture and an AG2 event archive from stdin.
use ag2_core::{Agent, Error, Event, Provider, Replay, builtin::*};
use ag2_http::testing::Server;
use ag2_openai::OpenAIResponsesConfig;
use serde_json::{Value, json};

#[tokio::main]
async fn main() -> Result<(), Error> {
    let input: Value = serde_json::from_reader(std::io::stdin())?;
    let archive: Vec<Event> = serde_json::from_value(input["events"].clone())?;
    assert!(archive.iter().all(|e| matches!(e, Event::Observation(_))));
    let mut conversation = vec![Event::request("Read the docs.")];
    conversation.extend(archive.iter().cloned());
    assert!(Replay::try_from(conversation)?.actions()?.is_empty());
    let server = Server::json(input["response"].clone()).await;
    let model = OpenAIResponsesConfig::new("example")
        .http_client(Server::client())
        .base_url(&server.url)
        .api_key("local")
        .builtin(WebSearchTool {
            allowed_domains: vec!["docs.rs".into()],
            search_context_size: Some(SearchContextSize::Low),
            ..Default::default()
        })?
        .builtin(FileSearchTool::OpenAI {
            vector_store_ids: vec!["vs_docs".into()],
            max_num_results: Some(2),
            include_results: true,
            filters: None,
        })?
        .builtin(ImageGenerationTool {
            quality: Some(ImageQuality::High),
            ..Default::default()
        })?
        .builtin(McpServerTool {
            allowed_tools: vec!["lookup".into()],
            ..McpServerTool::new("docs", "https://mcp.example.org")
        })?;
    let reply = Agent::new("desk", model).ask("Read the docs.").await?;
    let body = server.finish().await.body;
    let events: Vec<_> = reply
        .history()
        .await?
        .into_iter()
        .filter(|e| matches!(e, Event::Observation(_)))
        .collect();
    println!(
        "{}",
        json!({"tools":body["tools"],"include":body["include"],"events":events,"archive":archive})
    );
    Ok(())
}
