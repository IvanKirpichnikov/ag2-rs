//! Keep a short model context and the complete trajectory for recovery.
use ag2::*;
use ag2_testing::TestConfig;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

static EXECUTIONS: AtomicUsize = AtomicUsize::new(0);
#[tool]
fn lookup(key: String) -> String {
    EXECUTIONS.fetch_add(1, Ordering::SeqCst);
    key
}

async fn verify() -> Result<(), Error> {
    let events: Vec<Event> = serde_json::from_reader(std::io::stdin().lock())?;
    let replay = Replay::try_from(events)?;
    let mut checks = vec![];
    for cut in replay.resumable_cuts() {
        let prefix = &replay.events()[..cut];
        let actions = Replay::inspect(prefix)?.actions()?;
        let signatures = actions
            .iter()
            .map(RecordedAction::signature)
            .collect::<Vec<_>>();
        let agent = Agent::new("desk", TestConfig::new(["resumed"])).tool(lookup);
        assert_eq!(agent.resume(prefix.to_vec()).await?.body, "resumed");
        for strategy in [
            CompactStrategy::tail_window(5),
            CompactStrategy::summarize(5, TestConfig::new(["prior work"])),
            CompactStrategy::tail_window(2),
        ] {
            let post = strategy.compact(prefix).await?;
            assert_eq!(post.events.last(), prefix.last());
            assert_eq!(agent.resume(post.events.clone()).await?.body, "resumed");
            checks.push(json!({"cut":cut,"actions":signatures,"post":post.events}));
        }
    }
    assert_eq!(EXECUTIONS.load(Ordering::SeqCst), 0);
    println!("{}", json!(checks));
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    if std::env::args().any(|a| a == "--compare") {
        return verify().await;
    }
    let chat = Agent::new("travel", TestConfig::new(["Rome", "May", "Packing list"]))
        .compact(
            CompactTrigger::events(3),
            CompactStrategy::summarize(
                2,
                TestConfig::new(["Trip to Rome in May", "Rome itinerary"]),
            ),
        )
        .conversation()?;
    chat.ask("Choose a destination").await?;
    chat.ask("Choose a month").await?;
    let boundary = chat.compaction_boundary().await?.unwrap();
    println!(
        "{} original events, {} in context",
        chat.history().await?.len(),
        chat.compacted_history().await?.len()
    );
    println!("Earlier turns covered by summary: {}", boundary.dropped);
    println!("{}", chat.ask("What should I pack?").await?.body);
    Ok(())
}
