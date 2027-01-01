//! Offline memory transfer across conversations. Run with --features knowledge.
use ag2::{
    Agent, Error, MemoryKnowledgeStore,
    knowledge::{AggregateStrategy, AggregateTrigger, KnowledgeConfig, WORKING_MEMORY_PATH},
};
use ag2_testing::TestConfig;
use serde_json::{Value, json};
use std::sync::Arc;

async fn scenario(every_n_turns: usize, every_n_events: usize) -> Result<Value, Error> {
    let owner = KnowledgeConfig::new(Arc::new(MemoryKnowledgeStore::default()), "alice")?;
    let merge = TestConfig::new(["Prefers tea"; 4]);
    let config = owner.clone().aggregate(
        AggregateTrigger {
            every_n_turns,
            every_n_events,
            on_end: false,
        },
        AggregateStrategy::working_memory(merge.clone()),
    );
    let chat = Agent::new("desk", TestConfig::new(["OK"; 4]))
        .plugin(config.plugin())
        .conversation()?;
    let mut counts = vec![];
    for message in ["tea", "milk", "sugar", "thanks"] {
        chat.ask(message).await?;
        counts.push(merge.requests().len());
    }
    chat.close().await;
    let summary = owner.clone().aggregate(
        AggregateTrigger::on_end(),
        AggregateStrategy::conversation_summary(TestConfig::new(["Tea ordered"])),
    );
    Agent::new("desk", TestConfig::new(["Done"]))
        .plugin(summary.plugin())
        .ask("Order it")
        .await?;

    let model = TestConfig::new(["Tea"]);
    Agent::new("desk", model.clone())
        .prompt("Desk")
        .plugin(owner.plugin())
        .ask("What do I like?")
        .await?;
    let working = owner.store().get(WORKING_MEMORY_PATH).await?.unwrap();
    Ok(
        json!({"counts":counts, "working":String::from_utf8(working).unwrap(),
        "prompt":model.requests()[0].messages[0].content}),
    )
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let mut cases = vec![];
    for (turns, events) in [(2, 0), (0, 3), (2, 3)] {
        cases.push(scenario(turns, events).await?);
    }
    println!("{}", json!(cases));
    Ok(())
}
