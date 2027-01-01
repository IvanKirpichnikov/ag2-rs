//! Run a pair of agents connected over MCP stdio with no network or API keys.
//! Pass --serve to use just the server from another MCP client.
//! Pass --client PROGRAM [ARGS...] to launch a trusted external server exposing ask.
use ag2::{
    Agent, ToolCall,
    mcp::{McpServer, McpToolkit},
};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use tokio::process::Command;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--serve") {
        let model = TestConfig::new(["Use a map with labelled rivers.", "Add a scale."]);
        let agent = Agent::new("geographer", model);
        McpServer::new(agent)
            .conversations(8.try_into()?, None)
            .serve_stdio()
            .await?;
        return Ok(());
    }

    let mut args = std::env::args_os().skip(1);
    let (program, args) = if args.next().is_some_and(|arg| arg == "--client") {
        (
            args.next().ok_or("missing MCP server executable")?,
            args.collect::<Vec<_>>(),
        )
    } else {
        (
            std::env::current_exe()?.into_os_string(),
            vec!["--serve".into()],
        )
    };
    let tools = McpToolkit::stdio(move || {
        let mut command = Command::new(&program);
        command.args(&args);
        command
    })
    .allowed_tools(["ask"])
    .prefix("geo_")
    .connect()
    .await?;
    let model = TestConfig::new([
        Step::from(ToolCall::new(
            "geo_ask",
            json!({"message":"Suggest a teaching aid."}),
        )),
        Step::from("Let's draw the Nile and its tributaries."),
    ]);
    let teacher = Agent::new("teacher", model.clone()).tools(tools.clone());
    let reply = teacher.ask("Plan a geography activity").await?;
    if let Some(error) = reply.tool_errors.first() {
        return Err(error.to_string().into());
    }
    let requests = model.requests();
    let answer = &requests[1].messages[2].content;
    println!("geographer → {}", answer.lines().next().unwrap_or_default());
    println!("teacher → {}", reply.body);
    reply.conversation.close().await;
    tools.close().await;
    Ok(())
}
