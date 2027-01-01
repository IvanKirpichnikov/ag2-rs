//! Run two searches concurrently, cancel one and read the other on the next turn.
use ag2::{
    froodi::{DefaultScope::App, registry},
    *,
};
use ag2_testing::{Step, TestConfig};
use serde_json::json;
use std::{collections::HashSet, time::Duration};
use tokio::sync::Notify;

#[tool]
async fn search(task: Task, Inject(gate): Inject<Notify>) -> Result<String, Error> {
    let objective = task.metadata().spec.title;
    task.progress(json!({"searching":objective})).await?;
    gate.notified().await;
    Ok(objective)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let app = Container::new(registry! {provide(App, || Ok(Notify::new()))});
    let worker = Agent::new(
        "worker",
        TestConfig::new([
            Step::from(ToolCall::new("search", json!({}))),
            Step::from("Found Y."),
        ]),
    )
    .tool(search);
    let calls = ["Find X", "Find Y"]
        .map(|objective| ToolCall::new("background_task_worker", json!({"objective":objective})));
    let model = TestConfig::new([
        ModelResponse::calls(calls.to_vec()),
        ModelResponse::text("Started."),
        ModelResponse::text("Still working."),
        ModelResponse::text("Done."),
    ]);
    let chat = Agent::new("desk", model.clone())
        .container(app.clone())
        .tool(worker.as_background_tool("Search in the background"))
        .conversation()?;
    let mut stream = chat.subscribe(64, OverflowPolicy::Wait).await?;
    assert_eq!(chat.ask("Look up X and Y").await?.body, "Started.");

    let mut running = HashSet::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while running.len() != 2 {
            if let Some(Event::Observation(obs)) = stream.recv().await
                && let Observation::Child(route) = *obs
                && let Event::Observation(inner) = route.source_event()?
                && let Observation::TaskProgress(info) = *inner
            {
                assert_eq!(info.task_id, route.task_id);
                running.insert(info.task_id);
            }
        }
        Ok::<_, Error>(())
    })
    .await
    .expect("both workers must make progress")?;
    let jobs = chat.background_tasks().await?;
    assert_eq!(jobs.len(), 2);
    let ids = calls.map(|c| {
        jobs.iter()
            .find(|job| job.parent_tool_call_id == c.id)
            .unwrap()
            .task_id
            .clone()
    });
    let [x, y] = &ids;
    assert_ne!(x, y);
    assert_eq!(chat.ask("Status?").await?.body, "Still working.");
    assert_eq!(chat.cancel_background(x).await?.state, TaskState::Cancelled);
    assert!(chat.background(y).await?.live);
    app.get::<Notify>().await.unwrap().notify_one();
    assert_eq!(
        chat.wait_background(y).await?.result.as_deref(),
        Some("Found Y.")
    );
    for (id, name) in [(x, "Find X"), (y, "Find Y")] {
        assert_eq!(chat.background(id).await?.progress["searching"], name);
        let events = chat.background_events(id).await?;
        assert_eq!(Event::messages(&events)?[0].content, name);
    }
    chat.ask("Any news?").await?;
    let requests = model.requests();
    let receipts: Vec<_> = requests[1]
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| &m.content)
        .collect();
    for (receipt, id) in receipts.iter().zip(&ids) {
        assert_eq!(**receipt, format!("Background task started: {id}"));
    }
    let parts: Vec<_> = requests[3]
        .messages
        .last()
        .unwrap()
        .parts
        .iter()
        .map(|p| p.as_text().unwrap())
        .collect();
    assert!(parts.contains(&format!("Background task {x} (Find X) cancelled").into()));
    assert!(parts.contains(&format!("Background task {y} (Find Y) completed:\nFound Y.").into()));
    assert_eq!(parts.last().unwrap(), "Any news?");
    println!("{}", json!({"ids":ids,"receipts":receipts,"parts":parts}));
    chat.close().await;
    app.close().await;
    Ok(())
}
