//! Run with `cargo run -p ag2 --example context`.
use ag2::{Agent, Context, Error, RunOptions, ToolCall, VariableScope, tool};
use ag2_testing::{Step, TestConfig};
use serde_json::json;

#[tool]
fn revise(ctx: Context) -> Result<String, Error> {
    let language = ctx.variables.get("language").unwrap();
    assert!(ctx.variables.get("local").is_none());
    ctx.variables.set("language", "changed in child")?;
    ctx.variables.set("result", language)?;
    Ok("saved".into())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let worker = Agent::new(
        "editor",
        TestConfig::new([
            Step::from(ToolCall::new("revise", json!({}))),
            Step::from("edited"),
        ]),
    )
    .tool(revise);
    let model = TestConfig::new([
        Step::from(ToolCall::new("task_editor", json!({"objective":"edit"}))),
        Step::from("ready"),
    ]);
    let agent = Agent::new("desk", model.clone())
        .options(
            RunOptions::new()
                .variable("language", "en")
                .scoped("local", 1, VariableScope::Local)
                .scoped("result", "", VariableScope::Shared)
                .max_output_tokens(512),
        )
        .dynamic_prompt(&["language"], |ctx| async move {
            let language = ctx
                .variable("language")
                .and_then(|v| v.as_str())
                .ok_or_else(|| Error::Config("missing language".into()))?;
            Ok(format!("Write in {language}"))
        })
        .tool(worker.as_tool("Delegate edits"));
    let chat = agent.conversation()?.options(
        RunOptions::new()
            .variable("language", "it")
            .max_output_tokens(256),
    );
    let reply = chat
        .run("start")
        .options(
            RunOptions::new()
                .variable("language", "ru")
                .max_output_tokens(128),
        )?
        .result()
        .await?;
    assert!(reply.tool_errors.is_empty());
    let requests = model.requests();
    assert!(requests.iter().all(|r| r.max_output_tokens == Some(128)));
    let prompts: Vec<_> = requests.iter().map(|r| &r.messages[0].content).collect();
    println!(
        "{}",
        json!({"prompts":prompts,"variables":reply.variables.snapshot()})
    );
    Ok(())
}
