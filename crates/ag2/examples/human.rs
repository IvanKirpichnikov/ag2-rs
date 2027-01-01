//! Ask for a text field on stdin. The model only sees what the tool returns.
use ag2::{Agent, Context, HumanInputError, HumanInputHandler, HumanQuestion, ToolCall, tool};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

#[tool]
async fn ask_human(ctx: Context) -> Result<String, HumanInputError> {
    ctx.ask(HumanQuestion::text("Destination?").timeout(Duration::from_secs(60)))
        .await
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = TestConfig::new([
        Step::from(ToolCall::new("ask_human", json!({}))),
        Step::from("done"),
    ]);
    let (handler, mut client) = HumanInputHandler::channel(1)?;
    let chat = Agent::new("desk", model.clone())
        .human_input(handler)
        .tool(ask_human)
        .conversation()?;
    let mut result = std::pin::pin!(chat.run("plan").result());
    let pending = tokio::select! {
        done=&mut result=>{done?;return Err(HumanInputError::Closed.into())},
        question=client.recv()=>question.ok_or(HumanInputError::Closed)?,
    };
    let request = pending.request();
    eprintln!("{}", request.content);
    let mut line = String::new();
    let mut input = BufReader::new(tokio::io::stdin());
    let count = tokio::select! {
        done=&mut result=>{done?;return Err(HumanInputError::Expired.into())},
        read=input.read_line(&mut line)=>read?,
    };
    if count == 0 {
        pending.decline(chat.id(), &request.id)?;
    } else {
        pending.answer(chat.id(), &request.id, line.trim_end())?;
    }
    let reply = result.await?;
    let requests = model.requests();
    println!(
        "{}",
        json!({
            "question":request.content,"timeout":request.timeout,"type":request.schema["type"],
            "tool_result":requests[1].messages.last().unwrap().content,"reply":reply.content
        })
    );
    Ok(())
}
