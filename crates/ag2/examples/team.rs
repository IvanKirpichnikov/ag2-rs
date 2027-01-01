//! Two agents take turns on a typed discussion channel, without API keys.
use ag2::{
    Agent,
    network::{Discussion, Hub},
};
use ag2_testing::TestConfig;

#[tokio::main]
async fn main() -> ag2::network::Result<()> {
    let author = Agent::new(
        "author",
        TestConfig::new(["Draw a map.", "Draw a map and label the rivers."]),
    );
    let reviewer = Agent::new(
        "reviewer",
        TestConfig::new(["Which features should be labelled?"]),
    );
    let hub = Hub::new();
    hub.register_agent(author).await?;
    hub.register_agent(reviewer).await?;
    let channel = hub.open(Discussion, ["author", "reviewer"]).await?;
    for turn in channel.run("Plan a geography activity", 3).await? {
        println!(
            "{} → {}",
            turn.sender_id,
            turn.event.body().unwrap_or_default()
        );
    }
    channel.close("review complete").await
}
