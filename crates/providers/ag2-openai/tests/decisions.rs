use ag2_core::{Agent, DeltaSink, Error, Input, Message, ModelRequest, Provider, Role, ToolSchema};
use ag2_http::testing::Server;
use ag2_openai::OpenAIDecisionsConfig;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

fn model(server: &Server) -> OpenAIDecisionsConfig {
    OpenAIDecisionsConfig::default()
        .http_client(Server::client())
        .base_url(format!("{}/v1", server.url))
        .api_key("local")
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

#[tokio::test]
async fn inclusive_predicate_and_structured_instructions_keep_usage_and_metadata()
-> Result<(), Error> {
    let server = Server::json(json!({
        "model":"deployed","answers":[{"type":"predicate","probability":0.72}],
        "usage":{"input_tokens":11,"output_tokens":5,"total_tokens":16,
            "input_tokens_details":{"cached_tokens":3,"cache_write_tokens":2},
            "output_tokens_details":{"reasoning_tokens":4}}
    }))
    .await;
    let provider = model(&server)
        .boolean_threshold(0.72)
        .safety_identifier("opaque")
        .question_parts([
            Input::text("Use logo"),
            Input::image_url("https://example.test/guide.png"),
        ]);
    let agent = Agent::new("desk", provider)
        .prompt("Urgent?")
        .response_schema::<bool>();
    let reply = agent
        .ask([
            Input::data(json!({"ticket":2})),
            Input::image([0, 255], "image/png"),
        ])
        .await?;
    assert!(reply.content);
    assert_eq!(reply.metadata["answers"], json!({"probability":0.72}));
    assert_eq!(reply.metadata["provider"], "openai-decisions");
    assert_eq!(reply.metadata["model"], "deployed");
    assert_eq!(reply.usage.total(), 16);
    assert_eq!(reply.usage_report.total.cache_read_input_tokens, Some(3));
    assert_eq!(
        reply.usage_report.total.cache_creation_input_tokens,
        Some(2)
    );
    assert_eq!(reply.usage_report.total.thinking_tokens, Some(4));
    let req = server.finish().await;
    assert!(req.headers.starts_with("POST /v1/decisions "));
    assert!(req.headers.contains("authorization: Bearer local"));
    assert_eq!(
        req.body,
        json!({
            "model":"gpt-6-luna","safety_identifier":"opaque",
            "questions":[{"name":"answer","type":"predicate","instructions":[
                {"type":"input_text","text":"Urgent?"},{"type":"input_text","text":"Use logo"},
                {"type":"input_image","image_url":"https://example.test/guide.png"}]}],
            "input":[{"type":"message","role":"user","content":[
                {"type":"input_text","text":"{\"ticket\":2}"},
                {"type":"input_image","image_url":"data:image/png;base64,AP8="}]}]
        })
    );
    Ok(())
}

#[derive(JsonSchema, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Category {
    /// Returns and refunds.
    Billing,
    /// Broken products.
    Support,
}
fn score(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"integer","oneOf":[
        {"const":2,"title":"NEEDS_HELP","description":"No solution."},
        {"const":0,"title":"LOW"},{"const":1,"title":"NORMAL"}]})
}
#[derive(JsonSchema, Deserialize)]
struct Report {
    /// Waiting?
    waiting: bool,
    /// Where?
    category: Category,
    /// Severity?
    #[schemars(schema_with = "score")]
    rank: u8,
    /// Estimated probability?
    #[schemars(range(min = 0., max = 1.))]
    likelihood: f64,
}

#[tokio::test]
async fn documented_fields_are_named_and_reordered_answers_decode_together() -> Result<(), Error> {
    let server = Server::json(json!({"answers":[
        {"name":"category","type":"choice","choice":"support","confidence":0.77},
        {"name":"likelihood","type":"predicate","probability":0.12},
        {"name":"rank","type":"score","score":1.5},
        {"name":"waiting","type":"predicate","probability":0.4}
    ]}))
    .await;
    let reply = Agent::new("desk", model(&server).question_instructions("Now"))
        .prompt("Desk")
        .ask_as::<Report>("Help")
        .await?;
    assert_eq!(reply.content.category, Category::Support);
    assert!(!reply.content.waiting);
    assert_eq!(reply.content.rank, 2);
    assert_eq!(reply.content.likelihood, 0.12);
    assert_eq!(
        reply.metadata["answers"]["category"],
        json!({"choice":"support","confidence":0.77})
    );
    let req = server.finish().await;
    let qs = &req.body["questions"];
    let question = |name: &str| {
        qs.as_array()
            .unwrap()
            .iter()
            .find(|q| q["name"] == name)
            .unwrap()
    };
    assert_eq!(
        question("category")["instructions"],
        "Desk\n\nNow\n\nWhere?"
    );
    assert_eq!(
        question("category")["choices"],
        json!([{"value":"billing","description":"Returns and refunds."},{"value":"support","description":"Broken products."}])
    );
    assert_eq!(
        question("rank")["levels"],
        json!([{"label":"Low"},{"label":"Normal"},{"label":"Needs help","description":"No solution."}])
    );
    assert_eq!(qs.as_array().unwrap().len(), 4);
    Ok(())
}

#[tokio::test]
async fn score_uses_ties_to_even_and_clamps_to_level_range() -> Result<(), Error> {
    for (raw, expected) in [(-0.2, "0"), (0.5, "0"), (1.5, "2"), (6.5, "2")] {
        let server =
            Server::json(json!({"answers":[{"name":"answer","type":"score","score":raw}]})).await;
        let req = request(
            json!({"type":"integer","enum":[2,0,1],"x-enumNames":["FIX_NOW","LOW","MEDIUM"]}),
        );
        let out = model(&server)
            .descriptions([("2", "Priority")])
            .complete(req, DeltaSink::default())
            .await?;
        assert_eq!(out.content, expected);
        assert_eq!(
            server.finish().await.body["questions"][0]["levels"][2],
            json!({"label":"Fix now","description":"Priority"})
        );
    }
    Ok(())
}

#[tokio::test]
async fn choice_override_and_prior_roles_as_tagged_user_messages() -> Result<(), Error> {
    let server =
        Server::json(json!({"answers":[{"name":"answer","type":"choice","choice":"billing"}]}))
            .await;
    let mut req = request(json!({"type":"string","enum":["support","billing"]}));
    req.messages.push(Message::new(Role::Assistant, "seen"));
    req.messages.push(Message::new(Role::Tool, "found"));
    let out = model(&server)
        .descriptions([("billing", "Payments")])
        .complete(req, DeltaSink::default())
        .await?;
    assert_eq!(out.content, "\"billing\"");
    let body = server.finish().await.body;
    assert_eq!(
        body["questions"][0]["choices"][1],
        json!({"value":"billing","description":"Payments"})
    );
    assert_eq!(body["input"][1]["content"][0]["text"], "[Assistant]\nseen");
    assert_eq!(body["input"][2]["content"][0]["text"], "[Tool result]");
    assert!(
        body["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["role"] == "user")
    );
    Ok(())
}

#[tokio::test]
async fn invalid_answers_and_any_refusal_fail_the_entire_result() {
    for answer in [
        json!([]),
        json!([{"name":"answer","type":"choice","choice":"not-an-option"}]),
        json!([{"name":"answer","type":"predicate","probability":0.7}]),
        json!([{"name":"answer","type":"refusal"}]),
        json!([{"name":"answer","type":"choice","choice":"a"},{"name":"answer","type":"choice","choice":"b"}]),
    ] {
        let server = Server::json(json!({"answers":answer})).await;
        let req = request(json!({"type":"string","enum":["a","b"]}));
        assert!(matches!(
            model(&server).complete(req, DeltaSink::default()).await,
            Err(Error::Provider(_))
        ));
        server.finish().await;
    }
    let server = Server::json(json!({"answers":[{"name":"rank","type":"refusal"}]})).await;
    let outcome = Agent::new("desk", model(&server))
        .ask_as::<Report>("hello")
        .await;
    assert!(matches!(outcome,Err(Error::Provider(s)) if s.contains("refused")));
    server.finish().await;
}

#[tokio::test]
async fn invalid_schemas_tools_and_unsupported_media_fail_before_http() {
    let provider = OpenAIDecisionsConfig::default()
        .api_key("local")
        .http_client(Server::client())
        .base_url("http://127.0.0.1:1");
    let mut requests = vec![ModelRequest::default()];
    for schema in [
        json!({"type":"string"}),
        json!({"type":"number"}),
        json!({"type":"integer","enum":[0,2]}),
        json!({"type":"object","properties":{"a":{"type":"boolean"}},"required":["a"]}),
        json!({"properties":{"a":{"type":"boolean","description":"Which?"}},"required":[]}),
        json!({"type":"boolean","enum":[true]}),
        json!({"$ref":"#/loop","loop":{"$ref":"#/loop"}}),
        json!({"type":"object","properties":{"data":{"type":"boolean"}},"additionalProperties":true,"required":["data"]}),
    ] {
        requests.push(request(schema));
    }
    let mut tool = request(json!({"type":"boolean"}));
    tool.tools.push(ToolSchema::default());
    requests.push(tool);
    let mut remote = request(json!({"type":"boolean"}));
    remote.messages.push(Message::from_parts(
        Role::User,
        vec![Input::image_url("https://example.test/x")],
    ));
    requests.push(remote);
    let mut no_question = request(json!({"type":"boolean"}));
    no_question.messages.remove(0);
    requests.push(no_question);
    for req in requests {
        let failure = provider
            .complete(req, DeltaSink::default())
            .await
            .unwrap_err();
        assert!(matches!(failure, Error::Config(_)), "{failure:?}");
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
        Server::json(json!({"answers":[{"name":"data","type":"predicate","probability":0.95}]}))
            .await;
    let reply = Agent::new("desk", model(&mock))
        .ask_as::<EmbeddedReview>("check")
        .await?;
    assert!(reply.content.data);
    let questions = mock.finish().await.body["questions"].clone();
    assert_eq!(questions[0]["name"], "data");
    assert_eq!(questions[0]["instructions"], "Is the request valid?");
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
        Server::json(json!({"answers":[{"name":"answer","type":"predicate","probability":0.95}]}))
            .await;
    let agent = spec.to_agent(DynProvider::new(model(&mock)), []).unwrap();
    let reply = agent.ask("check").await?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&reply.content)?,
        json!({"data":true})
    );
    let questions = mock.finish().await.body["questions"].clone();
    assert_eq!(questions[0]["instructions"], "Can we refund?");
    assert_eq!(AgentSpec::from_agent(&agent), spec);
    Ok(())
}
