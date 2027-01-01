//! Run with `cargo run -p ag2 --example plugins`.
use ag2::{Agent, Error, Plugin, PluginSession, RunOptions, ToolCall, tool};
use ag2_testing::{Step, TestConfig};
use serde_json::json;

#[tool]
fn lookup() -> String {
    "in stock".to_owned()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let model = TestConfig::new([
        Step::from(ToolCall::new("lookup", json!({}))),
        Step::from("available"),
        Step::from("next"),
    ]);
    let inventory = Plugin::new("inventory", |_| async {
        Ok(Some(
            PluginSession::new()
                .prompt("Use inventory")
                .dynamic_tools(|ctx| async move {
                    if ctx.variables.get("catalog") == Some(json!(true)) {
                        Ok(vec![lookup.into()])
                    } else {
                        Ok(vec![])
                    }
                }),
        ))
    });
    let agent = Agent::new("desk", model.clone()).prompt("Help");
    let reply = agent
        .run("check")?
        .options(
            RunOptions::new()
                .variable("catalog", true)
                .plugin(inventory),
        )?
        .result()
        .await?;
    reply.ask("next").await?;
    let requests = model.requests();
    assert_eq!(requests[1].messages.last().unwrap().content, "in stock");
    let calls: Vec<_> = requests
        .iter()
        .map(|r| {
            json!({
                "tools":r.tools.iter().map(|s|&s.name).collect::<Vec<_>>(),
                "prompt":r.messages[0].content
            })
        })
        .collect();
    println!("{}", json!(calls));
    Ok(())
}
