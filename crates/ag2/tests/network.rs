#![cfg(feature = "network")]
use ag2::{
    Agent,
    network::{Discussion, Hub},
};
use ag2_testing::TestConfig;

#[tokio::test]
async fn registered_agents_keep_separate_conversations_per_channel() -> ag2::network::Result<()> {
    let a = TestConfig::new(["draft", "revision"]);
    let b = TestConfig::new(["review"]);
    let hub = Hub::new();
    hub.register_agent(Agent::new("author", a.clone())).await?;
    hub.register_agent(Agent::new("reviewer", b.clone()))
        .await?;
    let channel = hub.open(Discussion, ["author", "reviewer"]).await?;
    let output = channel.run("start", 3).await?;
    assert_eq!(output[2].event.body(), Some("revision"));
    assert_eq!(b.requests()[0].messages[0].content, "draft");
    assert_eq!(a.requests()[1].messages[2].content, "review");
    let other = hub.open(Discussion, ["author", "reviewer"]).await?;
    other.run("other", 1).await?;
    assert_eq!(a.requests()[2].messages.len(), 1);
    Ok(())
}
