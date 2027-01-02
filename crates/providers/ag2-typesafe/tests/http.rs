use ag2_core::{Agent, DeltaSink, Error, Input, ModelRequest, Provider};
use ag2_http::testing::{Server, history};
use ag2_typesafe::{BoundingBox, TypeSafeConfig};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

fn config(server: &Server) -> TypeSafeConfig {
    TypeSafeConfig::default()
        .http_client(Server::client())
        .base_url(&server.url)
        .api_key("example")
}

#[tokio::test]
async fn bool_agent_receives_thresholded_answer_and_structured_state() {
    let server=Server::json(json!({"answers":{"answer":{"type":"noul","noul":0.65}},"model":"jev","usage":{"input_tokens":2,"output_tokens":1}})).await;
    let agent = Agent::new("evaluator", config(&server).boolean_threshold(0.7))
        .prompt("Is this urgent?")
        .response_schema::<bool>();
    let result = agent
        .ask(Input::data(json!({"title":"Hello!"})))
        .await
        .unwrap();
    assert!(!result.content);
    let req = server.finish().await;
    assert!(req.headers.starts_with("POST /systemone "));
    assert!(req.headers.contains("authorization: Bearer example"));
    assert_eq!(
        req.body["state"],
        json!([{"role":"user","content":{"title":"Hello!"}}])
    );
    assert_eq!(
        req.body["questions"]["answer"],
        json!({"type":"noul","instructions":"Is this urgent?"})
    );
}

#[derive(JsonSchema, Deserialize, Debug, PartialEq)]
enum Department {
    /// Handles invoices and payments.
    Billing,
    /// Fixes application issues.
    Support,
}
#[derive(JsonSchema, Deserialize, Debug, PartialEq)]
struct Routing {
    /// Is the customer waiting?
    urgent: bool,
    /// Who should handle this?
    team: Department,
}

#[tokio::test]
async fn required_struct_fields_are_independent_questions_with_local_refs() {
    let server=Server::json(json!({"answers":{"urgent":{"type":"noul","noul":0.5},"team":{"type":"choice","choice":"Billing"}}})).await;
    let result = Agent::new("triage", config(&server))
        .ask_as::<Routing>("payment failed")
        .await
        .unwrap();
    assert_eq!(
        result.content,
        Routing {
            urgent: true,
            team: Department::Billing
        }
    );
    let body = server.finish().await.body;
    assert_eq!(body["questions"]["team"]["type"], "choice");
    assert_eq!(
        body["questions"]["team"]["criteria"]["Billing"],
        "Handles invoices and payments."
    );
    assert_eq!(
        body["questions"]["urgent"]["instructions"],
        "Is the customer waiting?"
    );
}

#[tokio::test]
async fn rubric_scores_round_to_valid_levels_and_preserve_usage() {
    let server=Server::json(json!({"answers":{"answer":{"type":"score","score":1.5}},"usage":{"input_tokens":9,"output_tokens":null}})).await;
    let provider = config(&server).criteria([("0", "bad"), ("1", "fair"), ("2", "good")]);
    let req = ModelRequest {
        tools: vec![],
        response_schema: Some(json!({"type":"integer","enum":[1,2,0]})),
        ..history()
    };
    let result = provider.complete(req, DeltaSink::default()).await.unwrap();
    assert_eq!(result.content, "2");
    assert_eq!(result.usage.total(), 9);
    assert_eq!(result.metadata["answers"]["answer"]["score"], 1.5);
    assert_eq!(
        server.finish().await.body["questions"]["answer"]["criteria"],
        json!(["bad", "fair", "good"])
    );
}

#[tokio::test]
async fn image_assets_are_linked_to_a_typed_box() {
    let server=Server::json(json!({"answers":{"answer":{"type":"box","box":{"top":0.1,"bottom":0.5,"left":0.1,"right":0.9}}}})).await;
    let agent = Agent::new("locations", config(&server)).prompt("Locate the cat");
    let result = agent
        .ask_as::<BoundingBox>(Input::image([255], "image/jpeg"))
        .await
        .unwrap();
    assert_eq!(result.content.right, 0.9);
    let req = server.finish().await;
    let key = req.body["state"][0]["content"].as_str().unwrap();
    assert!(req.headers.contains("typesafe-danger-zone-images: true"));
    assert_eq!(req.body["assets"][key]["data_base64"], "/w==");
    assert_eq!(req.body["questions"]["answer"]["type"], "box");
}

#[tokio::test]
async fn rejects_unsupported_schemas_tools_and_invalid_choices() {
    let provider = TypeSafeConfig::default().api_key("abc").base_url("invalid");
    for schema in [
        json!({"type":"string"}),
        json!({"type":"object","properties":{"a":{"type":"boolean"}}}),
        json!({"type":"integer","enum":[0,3]}),
        json!({"$ref":"#/$defs/X","$defs":{"X":{"$ref":"#/$defs/X"}}}),
        json!({"type":"boolean"}),
    ] {
        let req = ModelRequest {
            response_schema: Some(schema),
            ..Default::default()
        };
        assert!(matches!(
            provider.complete(req, DeltaSink::default()).await,
            Err(Error::Config(_))
        ));
    }
    assert!(matches!(
        provider.complete(history(), DeltaSink::default()).await,
        Err(Error::Config(_))
    ));
    let server =
        Server::json(json!({"answers":{"answer":{"type":"choice","choice":"Other"}}})).await;
    let agent = Agent::new("team", config(&server));
    assert!(matches!(
        agent.ask_as::<Department>("pick").await,
        Err(Error::Provider(_))
    ));
    assert!(server.finish().await.body["questions"].is_object());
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
    let reply = Agent::new("desk", config(&mock))
        .ask_as::<EmbeddedReview>("check")
        .await?;
    assert!(reply.content.data);
    let questions = mock.finish().await.body["questions"].clone();

    assert_eq!(questions["data"]["instructions"], "Is the request valid?");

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
    let agent = spec.to_agent(DynProvider::new(config(&mock)), []).unwrap();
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
