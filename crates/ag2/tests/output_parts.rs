use ag2::{
    Agent, DeltaSink, Error, Event, Input, ModelResponse, OverflowPolicy, Part, Replay, Role,
};
use ag2_testing::{Step, TestConfig};
use serde_json::json;

fn fixture() -> Vec<Input> {
    let mut image = Input::image(b"img", "image/png");
    image.metadata.insert("filename".into(), json!("plot.png"));
    image
        .metadata
        .insert("extra".into(), json!({"__bytes__":true}));
    let Part::Binary(b) = &mut image.part else {
        unreachable!()
    };
    b.vendor_metadata.insert("detail".into(), json!("high"));
    let mut link = Input::image_url("https://example.invalid/not-fetched");
    link.metadata
        .insert("media_type".into(), json!("image/webp"));
    vec![
        Input::text("one"),
        image,
        Input::text("two"),
        link,
        Input::audio(b"sound", "audio/wav"),
    ]
}

#[tokio::test]
async fn streaming_and_buffered_replies_retain_order_across_history_and_prompt() {
    let parts = fixture();
    for stream in [false, true] {
        let first = if stream {
            Step::StreamParts(parts.clone())
        } else {
            Step::from(ModelResponse::from_parts(parts.clone()))
        };
        let model = TestConfig::new([first, Step::from("done")]);
        let run = Agent::new("artist", model.clone()).run("plot").unwrap();
        let mut events = run.subscribe(16, OverflowPolicy::Wait).await.unwrap();
        let reply = run.result().await.unwrap();
        assert_eq!(reply.content, "onetwo");
        assert_eq!(reply.body, "onetwo");
        assert_eq!(reply.parts, parts);
        let mut streamed = vec![];
        loop {
            let event = events.recv().await.unwrap();
            if matches!(event, Event::ModelResponse(_)) {
                assert_eq!(event.output_parts().unwrap(), parts);
                break;
            }
            if matches!(event, Event::PartDelta(_) | Event::TextDelta(_)) {
                let wire = serde_json::to_value(&event).unwrap();
                assert_eq!(serde_json::from_value::<Event>(wire).unwrap(), event);
                streamed.extend(event.output_parts().unwrap());
            }
        }
        if stream {
            assert_eq!(streamed, parts)
        } else {
            assert!(streamed.is_empty())
        }
        let stored = serde_json::to_string(&reply.history().await.unwrap()).unwrap();
        assert_eq!(stored.matches("aW1n").count(), 1);
        let restored: Vec<Event> = serde_json::from_str(&stored).unwrap();
        assert_eq!(restored.len(), 2);
        let replay = Replay::inspect(&restored).unwrap();
        let messages = Event::messages(replay.events()).unwrap();
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[1].parts, parts);
        assert_eq!(messages[1].content, "onetwo");
        reply.ask(reply.parts.clone()).await.unwrap();
        assert_eq!(model.requests()[1].messages[1], messages[1]);
        assert_eq!(model.requests()[1].messages[2].parts, parts);
    }
}

#[tokio::test]
async fn damaged_output_stops_replay_before_invoking_the_model() {
    let Event::ModelResponse(response) = Event::response(&ModelResponse::from_parts(fixture()))
    else {
        panic!()
    };
    let model = TestConfig::new(["unused"]);
    let agent = Agent::new("check", model.clone());
    for (field, invalid) in [
        ("/files/0/data/data/__bytes__", json!("aW1")),
        ("/files/1/data/data/__bytes__", json!("c291")),
        ("/files", json!([])),
        ("/message/parts", json!(["one"])),
        ("/message/metadata/ag2_rs_parts", json!([])),
    ] {
        let mut damaged = response.clone();
        *damaged.pointer_mut(field).unwrap() = invalid;
        let err = agent
            .resume(vec![Event::ModelResponse(damaged), Event::request("next")])
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("incomplete"));
    }
    assert!(model.requests().is_empty());
}

#[tokio::test]
async fn typed_stream_respects_cancellation_and_the_string_channel_ignores_media() {
    let (typed, rx) = DeltaSink::parts_channel(1);
    drop(rx);
    assert!(matches!(
        typed.part(Input::image(b"x", "image/png")).await,
        Err(Error::Cancelled)
    ));
    let (text, mut rx) = DeltaSink::channel(1);
    text.part(Input::image(b"x", "image/png")).await.unwrap();
    text.part(Input::text("ok")).await.unwrap();
    drop(text);
    assert_eq!(rx.recv().await.as_deref(), Some("ok"));
    assert_eq!(rx.recv().await, None);
}
