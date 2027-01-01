//! Preflight a copied transcript and demonstrate restart-safe tool calls.
//! Run with tests/compatibility/compare_replay.py. No external actions.
use ag2::{
    Agent, Concurrency, Event, ModelResponse, RegisteredTool, Replay, ReplayPoint, Role, ToolCall,
    tool,
};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::{io, sync::Mutex};

static VISITS: Mutex<Vec<String>> = Mutex::new(Vec::new());

#[tool]
fn lookup(key: String) -> String {
    VISITS.lock().unwrap().push(key.clone());
    format!("value-{key}")
}

fn worker(model: TestConfig) -> Agent<String, TestConfig> {
    Agent::new("migration", model)
        .concurrency(Concurrency::Sequential)
        .tool(RegisteredTool::new(lookup).idempotent())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let copies: Vec<Vec<Event>> = serde_json::from_reader(io::stdin().lock())?;
    let mut runs = Vec::new();
    for copy in &copies {
        // Inspect before giving a fresh conversation a validated copy.
        let replay = Replay::inspect(copy)?;
        let pending = match replay.point() {
            ReplayPoint::Model => vec![],
            ReplayPoint::Tools { pending, .. } => pending.iter().map(|c| c.id.clone()).collect(),
            _ => return Err("unexpected migration boundary".into()),
        };
        let model = TestConfig::new(["resumed"]);
        let chat = worker(model.clone()).conversation()?;
        let answer = chat.resume(replay.into_events()).await?;
        assert!(chat.recover().await.is_err());
        let visits = std::mem::take(&mut *VISITS.lock().unwrap());
        let request = model.requests().pop().unwrap();
        let results: Vec<_> = request
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .map(|m| m.content.as_str())
            .collect();
        runs.push(
            json!({"pending":pending,"executed":visits,"results":results,"reply":answer.body}),
        );
        chat.close().await;
    }
    let calls = ["a", "b"]
        .into_iter()
        .map(|key| ToolCall {
            id: key.into(),
            name: "lookup".into(),
            arguments: json!({"key":key}),
        })
        .collect();
    let reply = worker(TestConfig::new([
        Step::from(ModelResponse::calls(calls)),
        Step::from("done"),
    ]))
    .ask("lookup")
    .await?;
    let archive = reply.history().await?;
    assert_eq!(*VISITS.lock().unwrap(), ["a", "b"]);
    println!("{}", json!({"runs":runs,"archive":archive}));
    Ok(())
}
