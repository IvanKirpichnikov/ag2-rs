//! Check typed Gemini decisions against fixture responses supplied on stdin.
use ag2_core::{Agent, AgentSpec, Error, Input, Output};
use ag2_gemini::GeminiDecisionsConfig;
use ag2_http::testing::Server;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(JsonSchema, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Queue {
    /// Receipts and returns.
    Payments,
    /// Account access.
    Accounts,
}

fn impact(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type":"integer","oneOf":[
        {"const":0,"title":"ONE_USER","description":"An individual."},
        {"const":1,"title":"TEAM"},
        {"const":2,"title":"EVERYONE"}
    ]})
}

#[derive(JsonSchema, Serialize, Deserialize)]
#[serde(transparent)]
struct Impact(#[schemars(schema_with = "impact")] u8);

#[derive(JsonSchema, Serialize, Deserialize)]
struct Ticket {
    /// Who is affected?
    impact: Impact,
    /// Is there a receipt?
    receipt: bool,
    /// Route to?
    queue: Queue,
}

#[derive(JsonSchema, Serialize, Deserialize)]
struct EmbeddedReview {
    /// Is it valid?
    data: bool,
}

async fn ask<T: Output + Serialize>(fixture: Value) -> Result<Value, Error> {
    run(fixture, |model| {
        Agent::new("desk", model)
            .prompt("Triage.")
            .response_schema::<T>()
    })
    .await
}

async fn run<T: Output + Serialize>(
    fixture: Value,
    build: impl FnOnce(GeminiDecisionsConfig) -> Agent<T, GeminiDecisionsConfig>,
) -> Result<Value, Error> {
    let mock = Server::json(fixture).await;
    let model = GeminiDecisionsConfig::default()
        .http_client(Server::client())
        .base_url(format!("{}/v1beta", mock.url))
        .api_key("local")
        .boolean_threshold(0.75)
        .question_instructions("Check the attachment.");
    let agent = build(model);
    let reply = agent
        .ask([
            Input::text("Ticket"),
            Input::text("Refund"),
            Input::image(b"hi".to_vec(), "image/png"),
            Input::image_url("https://cdn.example/receipt.jpeg"),
        ])
        .await?;
    let request = mock.finish().await;
    assert!(request.headers.starts_with("POST /v1beta/decisions "));
    assert!(request.headers.contains("x-goog-api-key: local"));
    Ok(
        json!({"request":request.body,"value":reply.content,"answers":reply.metadata["answers"],
        "usage":reply.usage_report.total}),
    )
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let ([predicate, choice, score, ticket, review, scalar], spec): ([Value; 6], AgentSpec) =
        serde_json::from_reader(std::io::stdin())?;
    let mut imported = run(scalar, |model| spec.to_agent(model, []).unwrap()).await?;
    imported["value"] = serde_json::from_str(imported["value"].as_str().unwrap())?;
    let out = [
        ask::<bool>(predicate).await?,
        ask::<Queue>(choice).await?,
        ask::<Impact>(score).await?,
        ask::<Ticket>(ticket).await?,
        ask::<EmbeddedReview>(review).await?,
        imported,
    ];
    println!("{}", json!(out));
    Ok(())
}
