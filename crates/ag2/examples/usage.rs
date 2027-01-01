//! Run with cargo run -p ag2 --example usage. No credentials required.
use ag2::{Agent, Event, ModelResponse, ToolCall, UsageDetails, UsageReport};
use ag2_testing::TestConfig;
use serde_json::json;

fn response(
    mut result: ModelResponse,
    model: &str,
    provider: &str,
    usage: UsageDetails,
) -> ModelResponse {
    result.metadata = json!({"model":model,"provider":provider,"finish_reason":if result.tool_calls.is_empty(){"stop"}else{"tool_calls"}});
    result.with_usage(usage)
}
fn cost(input: u64, output: u64, read: u64) -> UsageDetails {
    UsageDetails {
        prompt_tokens: Some(input),
        completion_tokens: Some(output),
        total_tokens: Some(input + output),
        cache_read_input_tokens: Some(read),
        ..Default::default()
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let worker = Agent::new(
        "worker",
        TestConfig::new([response(
            ModelResponse::text("notes"),
            "helper",
            "anthropic",
            UsageDetails {
                cache_creation_input_tokens: Some(1),
                cache_creation_extended_input_tokens: Some(1),
                thinking_tokens: Some(1),
                ..cost(5, 2, 3)
            },
        )]),
    );
    let call = ToolCall::new("task_worker", json!({"objective":"read"}));
    let writer = Agent::new(
        "writer",
        TestConfig::new([
            response(
                ModelResponse::calls(vec![call]),
                "planner",
                "openai",
                cost(10, 1, 0),
            ),
            response(
                ModelResponse::text("report"),
                "planner",
                "openai",
                cost(7, 3, 2),
            ),
        ]),
    )
    .tool(worker.as_tool("read"));
    let reply = writer.conversation_with_id("demo")?.ask("start").await?;
    let history = reply.history().await?;
    let report = reply.conversation.usage_report().await?;
    assert_eq!(report, reply.usage_report);
    assert_eq!(report.total.total_tokens, Some(28));
    assert_eq!(report.by_agent["worker"].prompt_tokens, Some(5));
    assert_eq!(report.by_model["planner"].thinking_tokens, None);
    if std::env::args().nth(1).as_deref() == Some("--exchange") {
        let events: Vec<Event> = serde_json::from_reader(std::io::stdin().lock())?;
        let imported = UsageReport::from_events(events.iter().chain(&events))?;
        let sources: Vec<_> = history
            .iter()
            .filter(|e| matches!(e, Event::Usage(_)))
            .collect();
        println!(
            "{}",
            json!({"local":report,"imported":imported,"events":sources})
        );
    } else {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(())
}
