//! Protocol fixture used by tests/compatibility/compare_ag_ui.py.
use ag2_ag_ui::{AGUIStream, RunAgentInput};
use ag2_core::Agent;
use ag2_testing::TestConfig;
use futures::StreamExt;
use serde_json::json;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let request: RunAgentInput = serde_json::from_reader(std::io::stdin())?;
    let stream = AGUIStream::new(Agent::new("desk", TestConfig::new(["hello"])));
    let chunks = AGUIStream::new(Agent::new(
        "desk",
        TestConfig::new([ag2_testing::Step::Stream(vec!["hel".into(), "lo".into()])]),
    ));
    let streamed = chunks.dispatch(request.clone())?.collect::<Vec<_>>().await;
    let events = stream.dispatch(request)?.collect::<Vec<_>>().await;
    println!(
        "{}",
        json!({"capabilities":stream.capabilities(),"events":events,"streamed":streamed})
    );
    Ok(())
}
