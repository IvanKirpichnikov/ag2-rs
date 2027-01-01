//! Run one operation, then resume its private checkpoint with a fresh task ID.
use ag2::{Error, KnowledgeCheckpoints, MemoryKnowledgeStore, Task, TaskSpec};
use serde_json::json;
use std::sync::Arc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let store = Arc::new(KnowledgeCheckpoints(Arc::new(
        MemoryKnowledgeStore::default(),
    )));
    let task = Task::builder("owner", TaskSpec::new("index").capability("search"))
        .checkpoint_store(store.clone())
        .build();
    let mut audit = task.subscribe();
    task.run(|t| async move {
        t.progress(json!({"files":2,"step":"start"})).await?;
        t.checkpoint(json!({"offset":2})).await?;
        t.progress(json!({"step":"end"})).await?;
        Ok(json!({"indexed":2}))
    })
    .await?;
    let mut events = Vec::new();
    while let Ok(event) = audit.recv().await {
        events.push(event);
    }
    let next = Task::builder("owner", "continue")
        .checkpoint_store(store)
        .resume_from(task.id())
        .build();
    let state = next
        .run(|t| async move {
            t.resumed_state()
                .ok_or_else(|| Error::Task("missing checkpoint".into()))
        })
        .await?;
    println!(
        "{}",
        json!({"events":events,"task":task.metadata(),"resumed":state})
    );
    Ok(())
}
