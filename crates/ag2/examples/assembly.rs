//! Inspect exactly what the model saw after applying a window and token target.
use ag2::*;
use ag2_testing::{Step, TestConfig};
use serde::Deserialize;
use serde_json::{Value, json};

#[tool]
fn add(a: i32) -> i32 {
    a + 1
}

#[derive(Deserialize)]
struct Case {
    history: Vec<Event>,
    window: usize,
    tokens: usize,
    reverse: bool,
}

fn policies(window: usize, tokens: usize, reverse: bool) -> Assembler {
    let events = SlidingWindowPolicy::new(window).transparent(true);
    let budget = TokenBudgetPolicy::new(tokens).transparent(true);
    let pipeline = Assembler::new().policy(ConversationPolicy);
    if reverse {
        pipeline.policy(budget).policy(events)
    } else {
        pipeline.policy(events).policy(budget)
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let calls = [("a", 1), ("b", 2)].map(|(id, a)| {
        let mut call = ToolCall::new("add", json!({"a":a}));
        call.id = id.into();
        call
    });
    let config = TestConfig::new([
        Step::from(ModelResponse::calls(calls.to_vec())),
        "done".into(),
    ]);
    let reply = Agent::new("math", config.clone())
        .prompt("Count")
        .tool(add)
        .assembler(policies(1, 1, false))
        .ask("increment both")
        .await?;
    let requests = config.requests();
    assert_eq!(requests[1].messages[1].tool_calls, calls);
    assert_eq!(reply.history().await?.len(), 9);
    if !std::env::args().any(|arg| arg == "--compare") {
        println!("{}", serde_json::to_string_pretty(&requests[1])?);
        return Ok(());
    }

    let inputs: Vec<Case> = serde_json::from_reader(std::io::stdin().lock())?;
    let mut cases = Vec::<Value>::new();
    for case in inputs {
        let view = policies(case.window, case.tokens, case.reverse)
            .assemble(&["Count".into()], &case.history)
            .await?;
        let costs = case
            .history
            .iter()
            .map(Event::estimated_tokens)
            .collect::<Result<Vec<_>, _>>()?;
        cases.push(json!({"prompts":view.prompts,"events":view.events,"costs":costs}));
    }
    println!("{}", json!({"requests":requests,"cases":cases}));
    Ok(())
}
