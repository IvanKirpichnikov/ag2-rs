use ag2_core::{
    Agent, BinaryType, DeltaSink, Error, Input, Message, ModelRequest, Provider, Role, ToolSchema,
};
use ag2_gemini::GeminiDecisionsConfig;
use ag2_http::testing::Server;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

fn model(server: &Server) -> GeminiDecisionsConfig {
    GeminiDecisionsConfig::default()
        .http_client(Server::client())
        .api_key("local")
        .base_url(format!("{}/v1beta", server.url))
}
fn request(schema: Value) -> ModelRequest {
    ModelRequest {
        response_schema: Some(schema),
        messages: vec![
            Message::new(Role::System, "Decide."),
            Message::new(Role::User, "ticket"),
        ],
        ..Default::default()
    }
}
fn predicate(value: f64) -> Value {
    json!({"type":"noul","noul":value,"confidence":0.97})
}

#[tokio::test]
async fn probability_uses_option_descriptions_and_preserves_usage() -> Result<(), Error> {
    let mock=Server::json(json!({
        "answers":{"answer":predicate(0.75)},
        "usage":{"total_input_tokens":9,"total_output_tokens":3,"total_cached_tokens":2,"total_tokens":12,"total_thought_tokens":1}
    })).await;
    let agent = Agent::new(
        "desk",
        model(&mock)
            .boolean_threshold(0.75)
            .descriptions([("true", "Issue refund."), ("false", "Other.")]),
    )
    .prompt("Refund?");
    let reply = agent.ask_as::<bool>("Broken.").await?;
    assert!(reply.content);
    assert_eq!(
        reply.metadata["answers"],
        json!({"noul":0.75,"confidence":0.97})
    );
    let usage = reply.usage_report.total;
    assert_eq!(usage.total_tokens, Some(12));
    assert_eq!(usage.cache_read_input_tokens, Some(2));
    assert_eq!(usage.thinking_tokens, Some(1));
    let req = mock.finish().await;
    assert!(req.headers.starts_with("POST /v1beta/decisions "));
    assert!(req.headers.contains("x-goog-api-key: local"));
    assert_eq!(
        req.body["questions"]["answer"],
        json!({"type":"noul","instructions":"Refund?","criteria":{
            "true_description":"Issue refund.","false_description":"Other."
        }})
    );
    Ok(())
}

#[derive(JsonSchema, Deserialize)]
struct Checks {
    /// Has a receipt?
    receipt: bool,
    /// Is it overdue?
    overdue: bool,
}

#[tokio::test]
async fn answers_bind_by_name_even_when_both_fields_have_the_same_type() -> Result<(), Error> {
    let mock =
        Server::json(json!({"answers":{"overdue":predicate(0.12),"receipt":predicate(0.89)}}))
            .await;
    let reply = Agent::new("desk", model(&mock))
        .ask_as::<Checks>("invoice")
        .await?;
    assert!(reply.content.receipt);
    assert!(!reply.content.overdue);
    assert_eq!(reply.metadata["answers"]["receipt"]["noul"], 0.89);
    assert_eq!(reply.metadata["answers"]["overdue"]["noul"], 0.12);
    let req = mock.finish().await;
    assert_eq!(
        req.body["questions"]["receipt"]["instructions"],
        "Has a receipt?"
    );
    assert_eq!(
        req.body["questions"]["overdue"]["instructions"],
        "Is it overdue?"
    );
    Ok(())
}

#[tokio::test]
async fn level_uses_first_likeliest_valid_key_then_even_rounding() -> Result<(), Error> {
    for (probabilities, score, expected) in [
        (r#"{"0":0.55,"2":0.45}"#, 0.9, "0"),
        (r#"{"2":0.5,"0":0.5}"#, 0.9, "2"),
        (r#"{"99":0.9,"01":0.1}"#, 0.9, "1"),
        ("{}", 0.5, "0"),
        ("{}", 1.5, "2"),
    ] {
        let body = format!(
            r#"{{"answers":{{"answer":{{"type":"score","confidence":0.55,"score":{score},"probabilities":{probabilities},"legend":{{}}}}}}}}"#
        );
        let mock = Server::start("200 OK", "application/json", body, String::new()).await;
        let req = request(
            json!({"type":"integer","enum":[0,1,2],"x-enumNames":["SINGLE","TEAM","ALL_USERS"]}),
        );
        let out = model(&mock)
            .descriptions([("2", "Every account.")])
            .complete(req, DeltaSink::default())
            .await?;
        assert_eq!(out.content, expected);
        assert_eq!(
            mock.finish().await.body["questions"]["answer"]["criteria"],
            json!(["Single", "Team", "All users: Every account."])
        );
    }
    Ok(())
}

#[tokio::test]
async fn history_preserves_media_boundaries_and_uploaded_file_types() -> Result<(), Error> {
    let mock = Server::json(json!({"answers":{"answer":predicate(0.9)}})).await;
    let mut req = request(json!({"type":"number","minimum":0,"maximum":1}));
    req.messages.extend([
        Message::new(Role::Assistant, "seen"),
        Message::from_parts(Role::Tool, vec![Input::data(json!({"ok":true}))]),
        Message::from_parts(
            Role::User,
            vec![
                Input::text("   "),
                Input::audio(b"hi".to_vec(), "audio/wav"),
                Input::text("Look."),
                Input::url(BinaryType::Audio, "https://cdn.example/a.webm?v=2"),
                Input::file_id("files/one", Some("one.webm".into())),
                Input::file_id("https://cdn.example/file", Some("x.PDF".into())),
            ],
        ),
    ]);
    let out = model(&mock).complete(req, DeltaSink::default()).await?;
    assert_eq!(out.content, "0.9");
    let input = mock.finish().await.body["input"].clone();
    assert_eq!(
        input,
        json!([
            {"type":"text","text":"ticket"},{"type":"text","text":"\n\n[Assistant]\nseen"},
            {"type":"text","text":"\n\n[Tool result]"},{"type":"text","text":"\n\n{\"ok\":true}"},
            {"type":"audio","data":"aGk=","mime_type":"audio/wav"},
            {"type":"text","text":"Look."},{"type":"audio","uri":"https://cdn.example/a.webm?v=2","mime_type":"audio/webm"},
            {"type":"video","uri":"https://generativelanguage.googleapis.com/v1beta/files/one","mime_type":"video/webm"},
            {"type":"document","uri":"https://cdn.example/file","mime_type":"application/pdf"}
        ])
    );
    Ok(())
}
#[tokio::test]
async fn incomplete_mismatched_or_unknown_answers_fail_without_partial_results() {
    for answers in [
        json!({"receipt":predicate(1.),"wrong":predicate(0.)}),
        json!({"receipt":predicate(0.5),"overdue":{"type":"choice","choice":"y","confidence":0.8,"probabilities":{}}}),
        json!({"receipt":predicate(1.2),"overdue":predicate(0.1)}),
        json!({"receipt":predicate(0.5),"overdue":null}),
    ] {
        let mock = Server::json(json!({"answers":answers})).await;
        let result = Agent::new("desk", model(&mock))
            .ask_as::<Checks>("invoice")
            .await;
        assert!(matches!(result, Err(Error::Provider(_))));
        mock.finish().await;
    }
    let mock=Server::json(json!({"answers":{"answer":{"type":"choice","choice":"unknown","confidence":0.95,"probabilities":{}}}})).await;
    let req = request(json!({"enum":["a","b"],"type":"string"}));
    assert!(matches!(
        model(&mock).complete(req, DeltaSink::default()).await,
        Err(Error::Provider(_))
    ));
    assert_eq!(
        mock.finish().await.body["questions"]["answer"]["criteria"],
        json!({"a":"","b":""})
    );
}

#[tokio::test]
async fn input_blocks_and_http_errors_are_distinct_and_redacted() {
    for (status, body, expected) in [
        (
            "200 OK",
            json!({"prompt_feedback":{"block_reason":"SAFETY","block_reason_message":"private"}}),
            "blocked",
        ),
        (
            "400 Bad Request",
            json!({"error":{"code":"image_safety","message":"private"}}),
            "blocked",
        ),
        (
            "400 Bad Request",
            json!({"error":{"code":"bad_format","message":"private"}}),
            "HTTP 400",
        ),
        (
            "403 Forbidden",
            json!({"error":{"code":"safety","message":"private"}}),
            "HTTP 403",
        ),
    ] {
        let mock = Server::start(status, "application/json", body.to_string(), String::new()).await;
        let req = request(json!({"type":"boolean"}));
        let error = model(&mock)
            .complete(req, DeltaSink::default())
            .await
            .unwrap_err()
            .to_string();
        mock.finish().await;
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains("private"));
    }
}

#[tokio::test]
async fn invalid_schema_tools_input_and_references_are_rejected_before_http() {
    let provider = GeminiDecisionsConfig::default()
        .api_key("local")
        .http_client(Server::client())
        .base_url("http://127.0.0.1:1");
    let mut invalid = vec![ModelRequest::default()];
    for schema in [
        json!({"type":"integer"}),
        json!({"type":"string","enum":["only"]}),
        json!({"type":"string","enum":["a"," b"]}),
        json!({"type":"string","enum":["a","b\tc"]}),
        json!({"type":"string","enum":["a","x".repeat(129)]}),
        json!({"type":"integer","enum":[0,1,3]}),
        json!({"type":"integer","enum":(0..=255).collect::<Vec<_>>()}),
        json!({"type":"object","properties":{"two words":{"type":"boolean","description":"?"}},"required":["two words"]}),
        json!({"type":"object","properties":{"nested":{"type":"object","description":"?"}},"required":["nested"]}),
    ] {
        invalid.push(request(schema));
    }
    let mut tools = request(json!({"type":"boolean"}));
    tools.tools.push(ToolSchema::default());
    invalid.push(tools);
    let mut foreign = Input::file_id("files/one", Some("doc.pdf".into()));
    foreign
        .metadata
        .insert("file_provider".into(), json!("openai"));
    for input in [
        foreign,
        Input::text("  "),
        Input::file_id("files/one", None),
        Input::image_url("https://m.youtube.com/test.png"),
        Input::image_url("gs://bucket/a.png"),
        Input::image_url("https://cdn.example/a.mp4"),
        Input::image_url("https://cdn.example/unknown"),
        Input::image(vec![1], "application/octet-stream"),
    ] {
        let mut req = request(json!({"type":"boolean"}));
        req.messages[1] = Message::from_parts(Role::User, vec![input]);
        invalid.push(req);
    }
    for req in invalid {
        let failure = provider
            .complete(req, DeltaSink::default())
            .await
            .unwrap_err();
        assert!(matches!(failure, Error::Config(_)), "{failure:?}");
    }
    for config in [
        provider.clone().streaming(true),
        provider.boolean_threshold(f64::NAN),
    ] {
        assert!(matches!(
            config
                .complete(request(json!({"type":"boolean"})), DeltaSink::default())
                .await,
            Err(Error::Config(_))
        ));
    }
}
#[derive(JsonSchema, Deserialize)]
struct EmbeddedReview {
    /// Is the request valid?
    data: bool,
}

#[tokio::test]
async fn embedded_in_a_struct_name_does_not_turn_data_into_a_scalar() -> Result<(), Error> {
    let mock =
        Server::json(json!({"answers":{"data":{"type":"noul","noul":0.95,"confidence":0.95}}}))
            .await;
    let reply = Agent::new("desk", model(&mock))
        .ask_as::<EmbeddedReview>("check")
        .await?;
    assert!(reply.content.data);
    let questions = mock.finish().await.body["questions"].clone();

    assert_eq!(questions["data"]["instructions"], "Is the request valid?");
    assert!(reply.metadata["answers"]["data"].is_object());
    Ok(())
}

#[tokio::test]
async fn imported_scalar_question_survives_dynamic_provider_and_spec_export() -> Result<(), Error> {
    use ag2_core::{AgentSpec, DynProvider};
    let spec: AgentSpec = serde_json::from_value(json!({"name":"desk","response_schema":{
        "description":"Can we refund?","name":"ResponseSchema","json_schema":{
            "properties":{"data":{"type":"boolean","title":"Data","description":"wrapper instruction"}},
            "required":["data"],"type":"object"
        }
    }}))?;
    let mock =
        Server::json(json!({"answers":{"answer":{"type":"noul","noul":0.95,"confidence":0.95}}}))
            .await;
    let agent = spec.to_agent(DynProvider::new(model(&mock)), []).unwrap();
    let reply = agent.ask("check").await?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&reply.content)?,
        json!({"data":true})
    );
    let questions = mock.finish().await.body["questions"].clone();
    assert_eq!(questions["answer"]["instructions"], "Can we refund?");
    assert_eq!(AgentSpec::from_agent(&agent), spec);
    Ok(())
}
