//! Bidirectional fixtures for tests/compatibility/compare_events.py.
use ag2::{Agent, Delegation, Event, Observation, OverflowPolicy, ToolCall, tool};
use ag2_testing::{Step, TestConfig};
use serde_json::{Value, json};
use std::io;

#[tool]
async fn block() -> String {
    std::future::pending().await
}

#[tool]
async fn fail() -> Result<String, io::Error> {
    Err(io::Error::other("private tool detail"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let archive: Vec<Event> = serde_json::from_reader(io::stdin().lock())?;
    let mut classified = 0;
    for event in &archive {
        match event {
            Event::Observation(_) => classified += 1,
            Event::ToolResult(_) if event.tool_failure().is_some() => classified += 1,
            _ => {}
        }
    }
    let public = Event::messages(&archive)?;
    let mut native = Vec::new();
    for step in [
        Step::from("ok"),
        Step::Fail("private model detail".into()),
        Step::from(ToolCall::new("block", json!({}))),
    ] {
        let cancel = matches!(step,Step::Respond(ref response) if !response.tool_calls.is_empty());
        let agent = Agent::new("worker", TestConfig::new([step]))
            .capability("research")
            .tool(block);
        let mut run = agent.run("private prompt")?;
        let mut stream = run.subscribe(16, OverflowPolicy::Wait).await?;
        if cancel {
            run.start();
            while let Some(event) = stream.recv().await {
                if matches!(event, Event::ToolCall(_)) {
                    break;
                }
                if matches!(event, Event::Observation(_)) {
                    native.push(event);
                }
            }
            run.cancel().await?;
        } else {
            let _ = run.result().await;
        }
        while let Some(event) = stream.recv().await {
            if matches!(event, Event::Observation(_)) {
                native.push(event);
            }
        }
    }
    let call = ToolCall {
        id: "call".into(),
        name: "fail".into(),
        arguments: json!({}),
    };
    let answer = Agent::new(
        "worker",
        TestConfig::new([Step::from(call), Step::from("done")]),
    )
    .tool(fail)
    .ask("test")
    .await?;
    native.extend(
        answer
            .history()
            .await?
            .into_iter()
            .filter(|e| e.tool_failure().is_some()),
    );
    let mut fields = serde_json::Map::new();
    fields.insert("created_at".into(), json!(1.5));
    fields.insert("direction".into(), json!("up"));
    fields.insert("origin_event_id".into(), json!("origin"));
    let child = Delegation {
        task_id: "delegated".into(),
        agent_name: "worker".into(),
        path: vec!["delegated".into()],
        inner: serde_json::to_value(Event::request("nested"))?,
        fields,
    };
    native.push(Observation::Child(child).into());
    let result: Value =
        json!({"archive":archive,"classified":classified,"public":public,"native":native});
    println!("{result}");
    Ok(())
}
