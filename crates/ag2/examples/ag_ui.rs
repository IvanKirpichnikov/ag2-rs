//! Run a loopback AG-UI server backed by a deterministic streaming agent.
use ag2::{Agent, ag_ui::AGUIStream};
use ag2_testing::{Step, TestConfig};
use tokio::net::TcpListener;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = TestConfig::new([Step::Stream(vec!["Hello".into(), " from AG2".into()])]);
    let stream = AGUIStream::new(Agent::new("desk", model));
    let listener = TcpListener::bind("127.0.0.1:8080").await?;
    axum::serve(listener, stream.router())
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
