//! Wire-format probe for tests/compatibility/compare.py. No network calls.
use ag2::{Agent, Event, Input, ToolCall, ToolResult, tool};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::io;

#[tool]
async fn add(x: i32, y: i32) -> i32 {
    x + y
}

#[tool]
async fn done() -> ToolResult {
    ToolResult::finish("complete")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut fixtures: serde_json::Value = serde_json::from_reader(io::stdin().lock())?;
    let python: Vec<Event> = serde_json::from_value(fixtures["events"].take())?;
    let input: Event = serde_json::from_value(fixtures["media"].take())?;
    let media = Event::request([
        Input::text("read"),
        Input::data(json!({"__enum__":"tag","x":3})),
        Input::image(b"abc", "image/png"),
        Input::image_url("https://example.com/image.jpg"),
        Input::file_id("file", Some("foo.pdf".into())),
    ]);
    assert_eq!(input.inputs()?, media.inputs()?);
    let typed = Agent::new("typed", TestConfig::new([r#"{"data":42}"#]))
        .response_schema::<i32>()
        .ask("answer")
        .await?;
    let end = Agent::new(
        "end",
        TestConfig::new([ToolCall {
            id: "end-1".into(),
            name: "done".into(),
            arguments: json!({}),
        }]),
    )
    .tool(done)
    .ask("finish")
    .await?;
    let end_events = end.history().await?;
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
        "requests":model.requests(),"replay":replay.requests(),"media":media,
        "typed":typed.content,"final":end_events})
    );
    Ok(())
}
