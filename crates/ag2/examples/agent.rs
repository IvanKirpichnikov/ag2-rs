//! Run with cargo run -p ag2 --example agent
use ag2::{Agent, Error, ToolCall, tool};
use ag2_testing::{Step, TestConfig};
use serde_json::json;

#[tool]
/// Multiply two integers.
fn multiply(left: i64, right: i64) -> i64 {
    left * right
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let model = TestConfig::new([
        Step::from(ToolCall::new("multiply", json!({"left":6,"right":7}))),
        Step::from("42"),
        Step::from("84"),
    ]);
    let agent = Agent::new("calculator", model).tool(multiply);
    let reply = agent.ask("What is six times seven?").await?;
    let next = reply.ask_as::<u32>("Double the answer.").await?;
    println!("{} → {}", reply.body, next.content);
    next.conversation.close().await;
    Ok(())
}
