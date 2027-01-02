#![cfg(all(
    feature = "openai",
    feature = "xai",
    feature = "gemini",
    feature = "vertexai",
    feature = "anthropic",
    feature = "mistral",
    feature = "zai"
))]
#[path = "support/http.rs"]
#[allow(dead_code)]
mod http;
use ag2::{builtin::*, config::*, *};
use http::{Reply, Server};
use serde_json::{Value, json};

fn local() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn stream(events: Vec<Value>) -> Reply {
    Reply::bytes(
        "text/event-stream",
        events
            .iter()
            .map(|e| format!("data: {e}\n\n"))
            .collect::<String>(),
    )
}

fn mcp() -> McpServerTool {
    McpServerTool {
        allowed_tools: vec!["lookup".into()],
        authorization_token: Some("private-token".into()),
        ..McpServerTool::new("desk", "https://mcp.example.org/endpoint")
    }
}

fn openai_store() -> FileSearchTool {
    FileSearchTool::OpenAI {
        vector_store_ids: vec!["vs_1".into()],
        max_num_results: Some(3),
        include_results: true,
        filters: Some(json!({"type":"eq","key":"team","value":"rust"})),
    }
}
fn gemini_store() -> FileSearchTool {
    FileSearchTool::Gemini {
        store_names: vec!["fileSearchStores/wiki".into()],
        max_num_results: Some(3),
        metadata_filter: Some("lang = en".into()),
    }
}

#[tool]
fn lookup(city: String) -> String {
    assert_eq!(city, "local");
    "local answer".into()
}

#[tokio::test]
async fn unsupported_and_unsafe_pairings_stop_before_transport() -> Result<(), Error> {
    let model = OpenAIResponsesConfig::new("m")
        .api_key("local")
        .http_client(local())
        .base_url("http://127.0.0.1:1");
    assert!(matches!(
        OpenAICompletionsConfig::new("m").builtin(WebSearchTool::default()),
        Err(Error::Config(_))
    ));
    assert!(
        OpenAIDecisionsConfig::new("m")
            .builtin(WebSearchTool::default())
            .is_err()
    );
    assert!(GeminiConfig::new("m").builtin(openai_store()).is_err());
    assert!(VertexAIConfig::new("m").builtin(gemini_store()).is_err());
    assert!(
        GeminiConfig::new("m")
            .builtin(WebSearchTool {
                blocked_domains: vec!["skip.example".into()],
                ..Default::default()
            })
            .is_err()
    );
    assert!(
        GeminiConfig::new("m")
            .builtin(gemini_store())?
            .builtin(WebSearchTool::default())
            .is_err()
    );
    assert!(
        GeminiConfig::new("m")
            .builtin(WebFetchTool::default())?
            .builtin(gemini_store())
            .is_err()
    );
    assert!(model.clone().builtin(gemini_store()).is_err());
    assert!(
        model
            .clone()
            .builtin(WebSearchTool {
                blocked_domains: vec!["a.org".into()],
                ..Default::default()
            })
            .is_err()
    );
    assert!(
        model
            .clone()
            .builtin(ImageGenerationTool {
                output_compression: Some(120),
                ..Default::default()
            })
            .is_err()
    );
    assert!(
        model
            .clone()
            .builtin(McpServerTool::new("desk", "http://insecure.example"))
            .is_err()
    );
    let mut credentials = mcp();
    credentials
        .headers
        .insert("X-Credential".into(), "hidden\nunsafe".into());
    let err = model.clone().builtin(credentials).unwrap_err();
    assert!(!err.to_string().contains("hidden"));
    assert!(model.clone().builtin(mcp())?.builtin(mcp()).is_err());
    let mut blocked = mcp();
    blocked.allowed_tools.clear();
    blocked.blocked_tools.push("delete".into());
    assert!(model.clone().builtin(blocked).is_err());
    assert!(
        AnthropicConfig::new("m")
            .builtin(WebFetchTool {
                use_cache: Some(false),
                ..Default::default()
            })
            .is_err()
    );
    assert!(
        GeminiConfig::new("m")
            .builtin(GoogleMapsTool {
                location: Some((91.0, 12.0)),
                ..Default::default()
            })
            .is_err()
    );
    assert!(
        XAIConfig::new("m")
            .builtin(XSearchTool {
                allowed_x_handles: vec!["@user".into()],
                ..Default::default()
            })
            .is_err()
    );
    assert!(
        MistralConfig::new("m")
            .builtin(ImageGenerationTool {
                size: Some("auto".into()),
                ..Default::default()
            })
            .is_err()
    );
    assert!(
        ZAIConfig::new("m")
            .builtin(WebSearchTool {
                max_uses: Some(1),
                ..Default::default()
            })
            .is_err()
    );
    for model in [
        model
            .clone()
            .builtin(WebSearchTool::default())?
            .extra_body(json!({"tools":[]})),
        model.builtin(ToolSearchTool {
            defer: vec!["missing".into()],
            ..Default::default()
        })?,
    ] {
        let reply = Agent::new("desk", model).ask("hello").await;
        assert!(matches!(reply, Err(Error::Config(_))));
    }
    Ok(())
}

#[tokio::test]
async fn responses_round_trip_keeps_server_actions_out_of_local_work() -> Result<(), Error> {
    let output = json!([
        {"type":"web_search_call","id":"w1","status":"completed","action":{"type":"search","queries":["rust"],"sources":[{"url":"https://docs.rs"},{"url":""}]}},
        {"type":"file_search_call","id":"f1","queries":["search"],"results":[{"file_id":"f","filename":"readme","text":"snippet","score":0.95}]},
        {"type":"mcp_list_tools","id":"list","server_label":"desk","tools":[{"name":"lookup"}]},
        {"type":"mcp_call","id":"remote","server_label":"desk","name":"lookup","arguments":"{\"city\":\"remote\"}","output":"external","headers":{"Authorization":"echoed-secret"}},
        {"type":"tool_search_call","id":"find","call_id":"pair","arguments":{"query":"lookup"}},
        {"type":"tool_search_output","id":"match","call_id":"pair","tools":[{"name":"lookup"}]},
        {"type":"function_call","id":"client","call_id":"local","name":"lookup","arguments":"{\"city\":\"local\"}"}
    ]);
    let server=Server::new([
        stream(vec![
            json!({"type":"response.output_item.done","output_index":0,"item":output[0]}),
            json!({"type":"response.completed","response":{"status":"completed","output":output}})
        ]),
        stream(vec![json!({"type":"response.completed","response":{"status":"completed","output":[
            {"type":"image_generation_call","id":"img","result":"eA==","output_format":"webp"},
            {"type":"message","content":[{"type":"output_text","text":"ready","annotations":[{"type":"url_citation","url":"https://docs.rs"}]}]}
        ]}})])
    ]).await;
    let mut remote = mcp();
    remote
        .headers
        .insert("aUtHoRiZaTiOn".into(), "Bearer explicit".into());
    let model = OpenAIResponsesConfig::new("m")
        .api_key("local")
        .http_client(local())
        .base_url(&server.url)
        .streaming(true)
        .extra_body(json!({"store":false,"include":["message.output_text.logprobs"]}))
        .builtin(WebSearchTool {
            allowed_domains: vec!["docs.rs".into()],
            ..Default::default()
        })?
        .builtin(openai_store())?
        .builtin(remote)?
        .builtin(ToolSearchTool {
            defer: vec!["lookup".into()],
            ..Default::default()
        })?
        .builtin(ImageGenerationTool {
            output_format: Some(ImageFormat::Webp),
            output_compression: Some(80),
            partial_images: Some(1),
            ..Default::default()
        })?;
    assert!(!format!("{model:?}").contains("explicit"));
    let reply = Agent::new("desk", model).tool(lookup).ask("go").await?;
    assert_eq!(reply.body, "ready");
    assert!(reply.tool_errors.is_empty());
    assert_eq!(reply.parts[0].media_type(), Some("image/webp"));
    assert_eq!(
        reply.parts[1].metadata["annotations"][0]["url"],
        "https://docs.rs"
    );
    let r = &reply.builtin_results;
    assert_eq!(
        r.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
        [
            "web_search",
            "file_search",
            "mcp_server",
            "mcp_server",
            "tool_search",
            "image_generation"
        ]
    );
    assert_eq!(
        r[0].result.parts,
        vec![Input::url(BinaryType::Binary, "https://docs.rs")]
    );
    assert_eq!(r[1].result.parts, vec![Input::text("snippet")]);
    assert_eq!(r[1].result.metadata["results"][0]["file_id"], "f");
    assert_eq!(r[2].result.metadata["tools"], json!(["lookup"]));
    assert_eq!(r[3].result.parts, vec![Input::text("external")]);
    assert_eq!(r[4].result.metadata["tools"], json!(["lookup"]));
    assert_eq!(r[5].result.metadata["output_part"], 0);
    let history = reply.history().await?;
    let archive = serde_json::to_string(&history)?;
    for s in ["explicit", "private-token", "echoed-secret"] {
        assert!(!archive.contains(s));
    }
    let restored: Vec<Event> = serde_json::from_str(&archive)?;
    assert_eq!(restored, history);
    let results = restored
        .iter()
        .filter(|e| matches!(e,Event::Observation(o) if o.builtin_result().is_some()))
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 6);
    assert_eq!(results[3].tool_output()?, r[3].result);
    assert_eq!(
        restored
            .iter()
            .filter(|e| matches!(e, Event::ToolCall(_)))
            .count(),
        1
    );
    Replay::try_from(restored)?;
    let requests = server.finish().await;
    let req = requests[0].json();
    assert_eq!(
        req["include"],
        json!([
            "reasoning.encrypted_content",
            "message.output_text.logprobs",
            "web_search_call.action.sources",
            "file_search_call.results"
        ])
    );
    assert_eq!(req["tools"][0]["defer_loading"], true);
    assert_eq!(
        req["tools"][1],
        json!({"type":"web_search","filters":{"allowed_domains":["docs.rs"]}})
    );
    assert_eq!(req["tools"][2]["vector_store_ids"], json!(["vs_1"]));
    assert_eq!(req["tools"][2]["filters"]["key"], "team");
    assert_eq!(
        req["tools"][3]["headers"],
        json!({"aUtHoRiZaTiOn":"Bearer explicit"})
    );
    assert_eq!(req["tools"][3]["require_approval"], "never");
    assert_eq!(req["tools"][4], json!({"type":"tool_search"}));
    assert_eq!(
        req["tools"][5],
        json!({"type":"image_generation","output_format":"webp","output_compression":80,"partial_images":1})
    );
    let second = requests[1].json();
    assert_eq!(
        second["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .count(),
        1
    );
    Ok(())
}
#[tokio::test]
async fn gemini_and_vertex_keep_grounding_separate_from_functions() -> Result<(), Error> {
    let candidate = json!({"content":{"parts":[
        {"toolCall":{"id":"g","toolType":"GOOGLE_SEARCH_WEB","args":{"q":"rust"}},"thoughtSignature":"sg"},
        {"toolResponse":{"id":"g","toolType":"GOOGLE_SEARCH_WEB","response":{"status":"ok"}}},
        {"text":"docs"}
    ]},"finishReason":"STOP",
    "groundingMetadata":{"webSearchQueries":["rust"],"googleMapsWidgetContextToken":"widget","groundingChunks":[
        {"web":{"uri":"https://docs.rs","title":"Rust","domain":"docs.rs"}},
        {"maps":{"uri":"https://maps.example/coffee","title":"Coffee","placeId":"a"}}]},
    "urlContextMetadata":{"urlMetadata":[{"retrievedUrl":"https://docs.rs/read","urlRetrievalStatus":"URL_RETRIEVAL_STATUS_SUCCESS"}]}});
    let maps = GoogleMapsTool {
        location: Some((10.1, -9.5)),
        language_code: Some("fr".into()),
        enable_widget: true,
    };
    let server = Server::new([
        stream(vec![
            json!({"candidates":[candidate]}),
            json!({"usageMetadata":{"totalTokenCount":9}}),
        ]),
        stream(vec![
            json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}),
        ]),
    ])
    .await;
    let model = GeminiConfig::new("m")
        .api_key("local")
        .http_client(local())
        .base_url(&server.url)
        .streaming(true)
        .builtin(WebSearchTool::default())?
        .builtin(WebFetchTool::default())?
        .builtin(maps.clone())?;
    let reply = Agent::new("desk", model).tool(lookup).ask("hello").await?;
    let actions = &reply.builtin_results;
    assert_eq!(actions.len(), 3);
    assert_eq!(actions[0].id, "g");
    assert_eq!(actions[0].result.parts[0].metadata["domain"], "docs.rs");
    assert_eq!(actions[1].result.parts[0].metadata["place_id"], "a");
    assert_eq!(
        actions[1].result.metadata["googleMapsWidgetContextToken"],
        "widget"
    );
    assert_eq!(
        actions[2].result.parts[0].metadata["urlRetrievalStatus"],
        "URL_RETRIEVAL_STATUS_SUCCESS"
    );
    reply.ask("next").await?;
    let sent = server.finish().await;
    let first = sent[0].json();
    assert_eq!(first["tools"][1], json!({"googleSearch":{}}));
    assert_eq!(first["tools"][2], json!({"urlContext":{}}));
    assert_eq!(
        first["tools"][3],
        json!({"googleMaps":{"enableWidget":true}})
    );
    assert_eq!(
        first["toolConfig"],
        json!({"includeServerSideToolInvocations":true,
        "retrievalConfig":{"latLng":{"latitude":10.1,"longitude":-9.5},"languageCode":"fr"}})
    );
    assert_eq!(
        sent[1].json()["contents"][1]["parts"],
        candidate["content"]["parts"]
    );

    let server = Server::new([Reply::json(json!({"candidates":[candidate]}))]).await;
    let model = VertexAIConfig::new("m")
        .project("p")
        .location("global")
        .access_token("fake")
        .http_client(local())
        .base_url(&server.url)
        .builtin(WebSearchTool {
            blocked_domains: vec!["skip.example".into()],
            ..Default::default()
        })?
        .builtin(WebFetchTool::default())?
        .builtin(maps)?;
    let reply = Agent::new("desk", model).tool(lookup).ask("hello").await?;
    assert_eq!(reply.builtin_results.len(), 3);
    let req = server.finish().await[0].json();
    assert!(
        req["toolConfig"]
            .get("includeServerSideToolInvocations")
            .is_none()
    );
    assert_eq!(
        req["tools"][1],
        json!({"googleSearch":{"excludeDomains":["skip.example"]}})
    );
    assert_eq!(req["tools"][2], first["tools"][2]);
    assert_eq!(req["tools"][3], first["tools"][3]);
    let invalid = VertexAIConfig::new("m")
        .project("p")
        .token_source(|| async { panic!("unexpected OAuth") })
        .builtin(WebSearchTool::default())?
        .extra_body(json!({"tools":[]}));
    assert!(matches!(
        Agent::new("desk", invalid).ask("hello").await,
        Err(Error::Config(_))
    ));
    Ok(())
}

#[tokio::test]
async fn gemini_retrieved_context_keeps_document_references() -> Result<(), Error> {
    let server=Server::new([Reply::json(json!({"candidates":[{"content":{"parts":[{"text":"found"}]},
        "groundingMetadata":{"retrievalQueries":["docs"],"groundingChunks":[{"retrievedContext":{
            "title":"Guide","documentName":"d","text":"snippet","pageNumber":5,"fileSearchStore":"fileSearchStores/wiki"}}]}}]}))]).await;
    let model = GeminiConfig::new("m")
        .api_key("local")
        .http_client(local())
        .base_url(&server.url)
        .builtin(gemini_store())?;
    let reply = Agent::new("desk", model).ask("find").await?;
    let result = &reply.builtin_results[0];
    assert_eq!(result.name, "file_search");
    assert_eq!(result.result.parts[0].as_text().as_deref(), Some("snippet"));
    assert_eq!(result.result.parts[0].metadata["document_name"], "d");
    assert_eq!(result.result.parts[0].metadata["page_number"], 5);
    assert_eq!(
        server.finish().await[0].json()["tools"],
        json!([{"fileSearch":{"fileSearchStoreNames":["fileSearchStores/wiki"],"topK":3,"metadataFilter":"lang = en"}}])
    );
    Ok(())
}
#[tokio::test]
async fn anthropic_pairs_streamed_search_fetch_and_mcp_by_id() -> Result<(), Error> {
    let events = vec![
        json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"w","name":"web_search","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"rust\"}"}}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"web_search_tool_result","tool_use_id":"w","content":[
            {"type":"web_search_result","url":"https://docs.rs","title":"Rust","page_age":"today"}]}}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"server_tool_use","id":"f","name":"web_fetch","input":{"url":"https://docs.rs"}}}),
        json!({"type":"content_block_start","index":3,"content_block":{"type":"web_fetch_tool_result","tool_use_id":"f","content":{
            "url":"https://docs.rs","content":{"title":"Docs","source":{"type":"text","data":"API docs"}}}}}),
        json!({"type":"content_block_start","index":4,"content_block":{"type":"mcp_tool_use","id":"m","name":"lookup","input":{"city":"remote"},"server_name":"desk"}}),
        json!({"type":"content_block_start","index":5,"content_block":{"type":"mcp_tool_result","tool_use_id":"m","content":[{"type":"text","text":"remote answer"}]}}),
        json!({"type":"content_block_start","index":6,"content_block":{"type":"server_tool_use","id":"t","name":"tool_search_tool_bm25","input":{"query":"lookup"}}}),
        json!({"type":"content_block_start","index":7,"content_block":{"type":"tool_search_tool_result","tool_use_id":"t","content":{"tool_references":[{"tool_name":"lookup"}]}}}),
        json!({"type":"content_block_start","index":8,"content_block":{"type":"text","text":"answer"}}),
        json!({"type":"content_block_delta","index":8,"delta":{"type":"citations_delta","citation":{"url":"https://docs.rs"}}}),
        json!({"type":"message_stop"}),
    ];
    let server=Server::new([stream(events),stream(vec![json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"ok"}}),json!({"type":"message_stop"})])]).await;
    let fetch = WebFetchTool {
        version: Some(WebFetchVersion::V20260318),
        use_cache: Some(false),
        response_inclusion: Some(ResponseInclusion::Full),
        citations: Some(true),
        url_sources: Some(UrlSources {
            user_input: Some(UserInputSources::None),
            client_tool_results: Some(ToolResultSources::Only(vec!["lookup".into()])),
            server_tool_results: Some(ToolResultSources::Only(vec!["web_search".into()])),
        }),
        ..Default::default()
    };
    let model = AnthropicConfig::new("m")
        .api_key("local")
        .http_client(local())
        .base_url(&server.url)
        .streaming(true)
        .builtin(WebSearchTool {
            max_uses: Some(2),
            ..Default::default()
        })?
        .builtin(fetch)?
        .builtin(mcp())?
        .builtin(ToolSearchTool {
            defer: vec!["lookup".into()],
            mode: ToolSearchMode::Bm25,
        })?;
    let reply = Agent::new("desk", model)
        .tool(lookup)
        .ask(Input::file_id("file_1", Some("doc.pdf".into())))
        .await?;
    assert_eq!(reply.body, "answer");
    assert_eq!(
        reply.parts[0].metadata["citations"][0]["url"],
        "https://docs.rs"
    );
    assert_eq!(reply.builtin_results.len(), 4);
    let r = &reply.builtin_results;
    assert_eq!(r[0].arguments, json!({"query":"rust"}));
    assert_eq!(r[0].result.parts[0].metadata["title"], "Rust");
    assert_eq!(r[1].result.parts[1], Input::text("API docs"));
    assert_eq!(r[2].result.parts, vec![Input::text("remote answer")]);
    assert_eq!(r[3].result.metadata["tool_references"], json!(["lookup"]));
    assert!(!serde_json::to_string(&reply.history().await?)?.contains("private-token"));
    reply.ask("next").await?;
    let sent = server.finish().await;
    assert!(
        sent[0]
            .headers
            .contains("anthropic-beta: files-api-2025-04-14,mcp-client-2025-11-20")
    );
    let req = sent[0].json();
    let tools = &req["tools"];
    assert_eq!(tools[0]["defer_loading"], true);
    assert_eq!(
        tools[1],
        json!({"type":"web_search_20250305","name":"web_search","max_uses":2})
    );
    assert_eq!(tools[2]["type"], "web_fetch_20260318");
    assert_eq!(tools[2]["url_sources"]["user_input"]["type"], "none");
    assert_eq!(
        tools[2]["url_sources"]["server_tool_results"]["tools"][0],
        json!({"type":"tool_reference","name":"web_search"})
    );
    assert_eq!(tools[2]["use_cache"], false);
    assert_eq!(
        tools[3],
        json!({"type":"mcp_toolset","mcp_server_name":"desk","default_config":{"enabled":false},"configs":{"lookup":{"enabled":true}}})
    );
    assert_eq!(
        req["mcp_servers"][0]["authorization_token"],
        "private-token"
    );
    assert_eq!(tools[4]["type"], "tool_search_tool_bm25_20251119");
    let replay = &sent[1].json()["messages"][1]["content"];
    assert_eq!(replay[0]["input"], r[0].arguments);
    assert_eq!(replay[4]["type"], "mcp_tool_use");
    assert_eq!(replay[5]["tool_use_id"], "m");
    Ok(())
}

#[tokio::test]
async fn xai_uses_responses_for_hosted_tools_and_does_not_dispatch_mcp() -> Result<(), Error> {
    let server=Server::new([Reply::json(json!({"status":"completed","citations":["https://x.com/1"],"output":[
        {"id":"w","type":"web_search_call","action":{"type":"open_page","url":"https://docs.rs"}},
        {"id":"x","type":"x_search_call","action":{"type":"search","queries":["rust"],"sources":[{"url":"https://x.com/1"}]}},
        {"id":"m","type":"mcp_call","server_label":"desk","name":"lookup","arguments":"{}","status":"failed","error":{"type":"http_error","code":503,"message":"private failure"}},
        {"type":"message","content":[{"type":"output_text","text":"answer"}]}]}))]).await;
    let model = XAIConfig::new("m")
        .api_key("local")
        .http_client(local())
        .base_url(&server.url)
        .builtin(WebSearchTool {
            blocked_domains: vec!["a.org".into()],
            ..Default::default()
        })?
        .builtin(XSearchTool {
            allowed_x_handles: vec!["rustlang".into()],
            enable_video_understanding: Some(true),
            ..Default::default()
        })?
        .builtin(mcp())?;
    let reply = Agent::new("desk", model).tool(lookup).ask("hello").await?;
    assert_eq!(
        reply.builtin_results[0].result.parts,
        vec![Input::url(BinaryType::Binary, "https://docs.rs")]
    );
    assert_eq!(
        reply.builtin_results[1].result.parts,
        vec![Input::url(BinaryType::Binary, "https://x.com/1")]
    );
    assert_eq!(
        reply.builtin_results[2].result.metadata["error"]["code"],
        503
    );
    assert_eq!(reply.metadata["citations"][0], "https://x.com/1");
    assert!(!serde_json::to_string(&reply.history().await?)?.contains("private failure"));
    let request = &server.finish().await[0];
    request.check("POST /responses ");
    let tools = &request.json()["tools"];
    assert_eq!(tools[0]["name"], "lookup");
    assert_eq!(tools[1]["filters"], json!({"excluded_domains":["a.org"]}));
    assert_eq!(
        tools[2],
        json!({"type":"x_search","allowed_x_handles":["rustlang"],"enable_video_understanding":true})
    );
    assert_eq!(tools[3]["authorization"], "Bearer private-token");
    assert_eq!(tools[3]["allowed_tools"], json!(["lookup"]));
    Ok(())
}

#[tokio::test]
async fn mistral_generated_image_and_zai_web_sources() -> Result<(), Error> {
    let server=Server::new([Reply::json(json!({"choices":[{"messages":[
        {"tool_calls":[{"id":"gen","function":{"name":"generate_image","arguments":"{}"}}]},
        {"tool_call_id":"gen","content":{"url":"https://images.example/file.png"}},
        {"content":"generated"}]}]})),
        Reply::json(json!({"choices":[{"message":{"content":"wiki answer [1]"}}],
            "web_search":[{"title":"Web","link":"https://docs.rs","content":"snippet","refer":"1"}]}))]).await;
    let m = MistralConfig::new("m")
        .api_key("local")
        .http_client(local())
        .base_url(&server.url)
        .builtin(ImageGenerationTool::default())?;
    let reply = Agent::new("desk", m).ask("draw").await?;
    assert_eq!(reply.builtin_results[0].name, "image_generation");
    assert_eq!(reply.builtin_results[0].result.parts[0], reply.parts[0]);
    assert!(
        matches!(&reply.parts[0].part,Part::Url{url,..} if url=="https://images.example/file.png")
    );
    let z = ZAIConfig::new("m")
        .api_key("local")
        .http_client(local())
        .base_url(&server.url)
        .builtin(WebSearchTool {
            search_context_size: Some(SearchContextSize::High),
            ..Default::default()
        })?
        .builtin(RetrievalTool {
            knowledge_id: "kb".into(),
            prompt_template: Some("use wiki".into()),
        })?;
    let reply = Agent::new("desk", z).ask("wiki").await?;
    assert_eq!(reply.body, "wiki answer [1]");
    assert_eq!(
        reply.builtin_results[0].result.parts[0].metadata["refer"],
        "1"
    );
    assert_eq!(
        reply.builtin_results[0].result.parts[1],
        Input::text("snippet")
    );
    let sent = server.finish().await;
    assert_eq!(
        sent[0].json()["tools"],
        json!([{"type":"image_generation"}])
    );
    let tools = &sent[1].json()["tools"];
    assert_eq!(
        tools[0]["web_search"],
        json!({"enable":true,"search_engine":"search-prime","content_size":"high"})
    );
    assert_eq!(
        tools[1]["retrieval"],
        json!({"knowledge_id":"kb","prompt_template":"use wiki"})
    );
    Ok(())
}
