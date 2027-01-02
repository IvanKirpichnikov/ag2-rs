use ag2::{
    Agent, AgentManifest, AgentSpec, DynProvider, ModelRef, Plugin, PromptedSchema, ResponseSchema,
    RunOptions, SpecError, UnknownSpecField, VariableScope, tool,
};
use ag2_testing::TestConfig;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

#[tool]
fn zip_code() -> String {
    "000".into()
}
#[tool]
fn area() -> String {
    "district".into()
}
#[tool]
fn private_lookup() -> String {
    "secret-handler".into()
}

/// A short answer.
#[derive(Deserialize, JsonSchema)]
struct Answer {
    value: u32,
}

#[tokio::test]
async fn native_schema_and_declaration_order_round_trip_without_services_or_callbacks() {
    let agent = Agent::new("desk", TestConfig::new(["secret-script"]))
        .prompt("first\nline")
        .append_prompt("second")
        .dynamic_prompt(&[], |_| async { Ok("secret-dynamic".into()) })
        .options(RunOptions::new().scoped("token", "secret-token", VariableScope::Local))
        .plugin(Plugin::new("secret-plugin", |_| async {
            panic!("must not initialize")
        }))
        .tool(zip_code)
        .tool(area)
        .response(ResponseSchema::<Answer>::new().map(|a| Ok::<_, ()>(a.value)));
    let spec = AgentSpec::from_agent(&agent);
    assert_eq!(spec.tool_names, ["zip_code", "area"]);
    assert_eq!(spec.prompt, ["first\nline", "second"]);
    let response = spec.response_schema.as_ref().unwrap();
    assert_eq!(response.name, "Answer");
    assert_eq!(response.description.as_deref(), Some("A short answer."));
    let json = serde_json::to_string(&spec).unwrap();
    assert!(!json.contains("secret"));
    let loaded = AgentSpec::load_json(&json).unwrap();
    assert!(loaded.warnings.is_empty());
    assert_eq!(loaded.spec, spec);
    let provider = TestConfig::new(["unvalidated", r#"{"value":7}"#]);
    let restored = spec
        .to_agent(
            provider.clone(),
            [area.into(), private_lookup.into(), zip_code.into()],
        )
        .unwrap();
    assert_eq!(AgentSpec::from_agent(&restored), spec);
    let reply = restored.ask("raw").await.unwrap();
    assert_eq!(reply.content, "unvalidated");
    let typed = reply.ask_as::<Answer>("typed").await.unwrap();
    assert_eq!(typed.content.value, 7);
    let requests = provider.requests();
    assert_eq!(requests[0].messages[0].content, "first\nline\nsecond");
    assert_eq!(
        requests[0].response_schema.as_ref(),
        Some(&response.json_schema)
    );
    assert_eq!(requests[0].tools.len(), 2);
    assert_eq!(requests[0].tools[0].name, "zip_code");
    assert_eq!(requests[0].tools[1].name, "area");
}

#[test]
fn unknown_fields_are_strict_by_default_or_reported_without_values() {
    let text = r#"{"name":"agent","promt":["secret"],"unknown_feature":1,"response_schema":{
        "name":"Result","descriptin":"secret","json_schema":{"properties":{"promt":{"type":"number"}}}
    }}"#;
    let err = serde_json::from_str::<AgentSpec>(text).unwrap_err();
    assert!(err.to_string().contains("promt"));
    let parsed = AgentSpec::load_json(text).unwrap();
    assert_eq!(
        parsed.warnings,
        [
            UnknownSpecField {
                path: "promt".into(),
                suggestion: Some("prompt")
            },
            UnknownSpecField {
                path: "unknown_feature".into(),
                suggestion: None
            },
            UnknownSpecField {
                path: "response_schema.descriptin".into(),
                suggestion: Some("description")
            },
        ]
    );
    assert!(!format!("{parsed:?}").contains("secret"));
    assert_eq!(
        parsed.spec.response_schema.unwrap().json_schema["properties"]["promt"]["type"],
        "number"
    );
    for invalid in [
        r#"{}"#,
        r#"{"name":"a","prompt":"no"}"#,
        r#"{"name":"a","response_schema":{"name":"bad","json_schema":[]}}"#,
    ] {
        assert!(AgentSpec::load_json(invalid).is_err());
    }
}

#[test]
fn errors_list_missing_and_available_names_and_reject_ambiguous_bindings() {
    let mut spec: AgentSpec =
        serde_json::from_value(json!({"name":"desk","tool_names":["x","area","y"]})).unwrap();
    let Err(SpecError::MissingTools { missing, available }) =
        spec.to_agent(TestConfig::default(), [zip_code.into(), area.into()])
    else {
        panic!()
    };
    assert_eq!(missing, ["x", "y"]);
    assert_eq!(available, ["area", "zip_code"]);
    spec.tool_names = vec!["area".into(), "area".into()];
    assert!(matches!(
        spec.to_agent(TestConfig::default(), [area.into()]),
        Err(SpecError::DuplicateTool(_))
    ));
    spec.tool_names.pop();
    assert!(matches!(
        spec.to_agent(TestConfig::default(), [area.into(), area.into()]),
        Err(SpecError::DuplicateTool(_))
    ));
}

#[tokio::test]
async fn manifest_resolves_only_registered_providers_and_preserves_a_named_raw_schema() {
    let data = json!({"model":{"provider":"testing","name":"scripted"},"agent":{
        "name":"desk","prompt":[],"tool_names":[],"response_schema":{
        "name":"Named","description":"No title in JSON Schema","json_schema":{"type":"object"}
    }}});
    let mut manifest: AgentManifest = serde_json::from_value(data.clone()).unwrap();
    let agent = manifest
        .to_agent(
            |id| {
                assert_eq!(id, &ModelRef::new("testing", "scripted"));
                Some(DynProvider::new(TestConfig::new(["{}"])))
            },
            [],
        )
        .unwrap();
    assert_eq!(agent.ask("go").await.unwrap().content, "{}");
    assert_eq!(
        serde_json::to_value(AgentManifest::from_agent(&agent).unwrap()).unwrap(),
        data
    );
    manifest.model.name = "different".into();
    assert!(matches!(
        manifest.to_agent(|_| None::<TestConfig>, []),
        Err(SpecError::UnknownModel(_))
    ));
    assert!(matches!(
        manifest.to_agent(|_| Some(TestConfig::default()), []),
        Err(SpecError::ModelMismatch)
    ));
    let mut secret = data;
    secret["model"]["api_key"] = Value::String("secret".into());
    assert!(serde_json::from_value::<AgentManifest>(secret).is_err());
}

#[test]
fn python_prompted_schema_and_client_callbacks_have_no_native_binding() {
    let agent = Agent::new("bot", TestConfig::default()).response(PromptedSchema::<Answer>::new());
    let json = serde_json::to_value(AgentSpec::from_agent(&agent)).unwrap();
    assert_eq!(
        json,
        json!({"name":"bot","prompt":[],"tool_names":[],"response_schema":null})
    );
}

#[cfg(feature = "full")]
#[test]
fn only_public_model_identifiers_are_exported_for_every_http_provider() {
    use ag2::config::*;
    macro_rules! check{
        ($provider:ident,$tag:literal)=>{
            let model=$provider::new("model")
                .api_key("secret-key").base_url("https://secret-host")
                .extra_body(json!({"arbitrary":"secret-body"}));
            let agent=Agent::new("public",model);
            let wire=serde_json::to_value(AgentManifest::from_agent(&agent).unwrap()).unwrap();
            assert_eq!(wire,json!({
                "agent":{"name":"public","prompt":[],"tool_names":[],"response_schema":null},
                "model":{"provider":$tag,"name":"model"}
            }));
        };
    }
    check!(OpenAICompletionsConfig, "openai-completions");
    check!(OpenAIResponsesConfig, "openai-responses");
    check!(OpenAIDecisionsConfig, "openai-decisions");
    check!(AnthropicConfig, "anthropic");
    check!(BedrockConfig, "bedrock");
    check!(DashScopeConfig, "dashscope");
    check!(GeminiConfig, "gemini");
    check!(GeminiDecisionsConfig, "gemini-decisions");
    check!(MistralConfig, "mistral");
    check!(OllamaConfig, "ollama");
    check!(TypeSafeConfig, "typesafe");
    check!(VertexAIConfig, "vertexai");
    check!(XAIConfig, "xai");
    check!(ZAIConfig, "zai");
}
#[tokio::test]
async fn the_default_provider_keeps_the_original_wire_schema() {
    let spec: AgentSpec = serde_json::from_value(json!({"name":"desk","response_schema":{
        "name":"ResponseSchema","description":"Is this valid?",
        "json_schema":{"type":"object","properties":{"data":{"type":"boolean","description":"wrapper"}},
            "required":["data"]}
    }})).unwrap();
    let model = TestConfig::new([r#"{"data":true}"#]);
    let agent = spec.to_agent(DynProvider::new(model.clone()), []).unwrap();
    assert_eq!(agent.ask("test").await.unwrap().content, r#"{"data":true}"#);
    assert_eq!(
        model.requests()[0].response_schema.as_ref(),
        Some(&spec.response_schema.unwrap().json_schema)
    );
}

#[test]
fn scalar_envelopes_and_named_data_fields_are_distinct() {
    use ag2::ResponseSchemaSpec;
    #[derive(Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Embedded {
        /// Accepted?
        data: bool,
    }

    let scalar = ResponseSchema::<bool>::new();
    let fields = ResponseSchema::<Embedded>::new();
    assert!(ResponseSchemaSpec::is_embedded(
        scalar.json_schema().unwrap()
    ));
    assert!(!ResponseSchemaSpec::is_embedded(
        fields.json_schema().unwrap()
    ));
    let mut legacy = scalar.json_schema().unwrap().clone();
    legacy["title"] = json!("Embedded");
    assert!(ResponseSchemaSpec::is_embedded(&legacy));
}
