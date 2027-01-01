//! Wire-format probe for tests/compatibility/compare.py. No network calls.
use ag2::{Agent, Event, ToolCall, tool};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::io;

#[tool]
async fn add(x: i32, y: i32) -> i32 {
    x + y
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let python: Vec<Event> = serde_json::from_reader(io::stdin().lock())?;
    let call = ToolCall {
        id: "call-1".into(),
        name: "add".into(),
        arguments: json!({"x":3,"y":4}),
    };
    let model = TestConfig::new([
        Step::from(call),
        Step::from("seven"),
        Step::from("fourteen"),
        Step::from("new"),
    ])
    .persistent();
    let agent = Agent::new("calculator", model.clone()).tool(add);
    let reply = agent.ask("sum?").await?;
    let history = reply.history().await?;
    let follow = reply.ask("double?").await?;
    let separate = agent.ask("fresh").await?;
    let replay = TestConfig::new(["resumed"]);
    let mut previous = python.clone();
    previous.push(Event::request("continue"));
    Agent::new("reader", replay.clone())
        .resume(previous)
        .await?;
    println!(
        "{}",
        json!({"events":history,"python":python,"reply":[reply.body,follow.body,separate.body],
        "requests":model.requests(),"replay":replay.requests()})
    );
    Ok(())
}
