//! Read an AgentManifest from stdin. See tests/compatibility/compare_spec.py.
use ag2::{AgentManifest, ModelRef, ToolCall, tool};
use ag2_testing::{Step, TestConfig};
use serde_json::json;

#[tool]
fn multiply(a: i32, b: i32) -> String {
    (i64::from(a) * i64::from(b)).to_string()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest: AgentManifest = serde_json::from_reader(std::io::stdin().lock())?;
    let model = TestConfig::new([
        Step::from(ToolCall::new("multiply", json!({"a":6,"b":7}))),
        Step::from(r#"{"total":42}"#),
    ]);
    let agent = manifest.to_agent(
        |id| (id == &ModelRef::new("testing", "scripted")).then(|| model.clone()),
        [multiply.into()],
    )?;
    let reply = agent.ask("6 * 7").await?;
    assert!(reply.tool_errors.is_empty());
    let requests = model.requests();
    let prompts: Vec<_> = requests.iter().map(|r| &r.messages[0].content).collect();
    let tools: Vec<_> = requests
        .iter()
        .map(|r| r.tools.iter().map(|s| &s.name).collect::<Vec<_>>())
        .collect();
    println!(
        "{}",
        json!({
            "manifest":AgentManifest::from_agent(&agent)?,
            "prompts":prompts,
            "tools":tools,
            "schema":requests[0].response_schema,
            "result":requests[1].messages.last().unwrap().content,
            "content":reply.content
        })
    );
    Ok(())
}
