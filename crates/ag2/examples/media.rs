//! Run with cargo run -p ag2 --example media. No credentials or downloads.
use ag2::{Agent, Event, Input, ModelResponse, OverflowPolicy};
use ag2_testing::{Step, TestConfig};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--read") {
        let events: Vec<Event> = serde_json::from_reader(std::io::stdin().lock())?;
        let parts = events
            .iter()
            .map(Event::output_parts)
            .collect::<Result<Vec<_>, _>>()?;
        println!("{}", json!(parts));
        return Ok(());
    }

    let mut plot = Input::image(b"img", "image/png");
    plot.metadata.insert("filename".into(), json!("plot.png"));
    let parts = vec![
        Input::text("Figure"),
        plot,
        Input::text(" 1"),
        Input::image_url("https://images.invalid/other"),
    ];
    let mut responses = Vec::new();
    for stream in [false, true] {
        let first = if stream {
            Step::StreamParts(parts.clone())
        } else {
            Step::from(ModelResponse::from_parts(parts.clone()))
        };
        let model = TestConfig::new([first, Step::from("checked")]);
        let mut run = Agent::new("author", model.clone()).run("show")?;
        let mut events = run.subscribe(8, OverflowPolicy::Wait).await?;
        let mut deltas = vec![];
        run.start();
        while let Some(event) = events.recv().await {
            match event {
                Event::TextDelta(_) | Event::PartDelta(_) => deltas.extend(event.output_parts()?),
                Event::ModelResponse(_) => break,
                _ => {}
            }
        }
        let reply = run.result().await?;
        if stream {
            assert_eq!(deltas, parts);
        }
        assert_eq!(reply.body, "Figure 1");
        assert_eq!(reply.parts, parts);
        let wire = serde_json::to_vec(&reply.history().await?)?;
        let mut stored: Vec<Event> = serde_json::from_slice(&wire)?;
        let response = stored.pop().ok_or("missing response")?;
        assert_eq!(response.output_parts()?, parts);
        responses.push(response);

        reply.ask(reply.parts.clone()).await?;
        assert_eq!(model.requests()[1].messages[2].parts, parts);
    }
    println!("{}", json!(responses));
    Ok(())
}
