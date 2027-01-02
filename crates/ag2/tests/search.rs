#![cfg(all(feature = "duckduckgo", feature = "tavily", feature = "perplexity"))]
#[path = "support/http.rs"]
#[allow(dead_code)]
mod http;

use ag2::{
    Agent, Event, Input, RegisteredTool, RunOptions, ToolCall, Variables,
    tools::{
        DuckDuckSearchTool, PerplexitySearchToolkit, TavilySearchTool,
        duckduckgo::{DuckDuckGoOptions, SafeSearch},
        perplexity::{
            AnswerOptions, RecencyFilter, SearchContextSize, SearchMode, SearchOptions, SonarModel,
        },
        search::{Query, SearchClient, SearchError},
        tavily::{IncludeAnswer, IncludeRawContent, SearchDepth, TavilyOptions, TimeRange, Topic},
    },
};
use ag2_testing::{Step, TestConfig};
use http::{Reply, Server};
use serde_json::json;

fn client(server: &Server) -> SearchClient {
    SearchClient::new(&server.url)
        .http_client(reqwest::Client::builder().no_proxy().build().unwrap())
        .api_key("local-only")
}
fn perplexity(server: &Server) -> PerplexitySearchToolkit {
    PerplexitySearchToolkit::new()
        .http_client(reqwest::Client::builder().no_proxy().build().unwrap())
        .base_url(&server.url)
        .api_key("local-only")
}

#[test]
fn the_agent_can_supply_only_the_query() {
    let tools = [
        RegisteredTool::new(DuckDuckSearchTool::new()),
        RegisteredTool::new(
            TavilySearchTool::new()
                .api_key("local-only")
                .named("docs")
                .described("lookup"),
        ),
    ];
    assert_eq!(tools[1].schema.description, "lookup");
    let mut names = vec![];
    for tool in tools.into_iter().chain(PerplexitySearchToolkit::new()) {
        let parameters = tool.schema.parameters;
        assert_eq!(parameters["required"], json!(["query"]));
        assert_eq!(parameters["properties"].as_object().unwrap().len(), 1);
        assert_eq!(parameters["properties"]["query"]["type"], "string");
        assert_eq!(parameters["additionalProperties"], false);
        names.push(tool.schema.name);
    }
    assert_eq!(
        names,
        [
            "duckduckgo_search",
            "docs",
            "perplexity_search",
            "perplexity_answer"
        ]
    );
    for bad in [
        json!({}),
        json!({"query":"x","base_url":"https://other.invalid"}),
        json!({"query":"x","max_results":50}),
    ] {
        assert!(serde_json::from_value::<Query>(bad).is_err());
    }
}

#[tokio::test]
async fn duckduckgo_decodes_links_skips_ads_and_stops_at_the_local_limit() {
    let first = r#"<div class='result result--ad'><a class='result__a' href='https://ad.test'>ad</a></div>
        <div class='result'><h2><a class='result__a' href='//duckduckgo.com/l/?uddg=https%3A%2F%2Fdoc.test%2F%3Fa%3D1%26b%3D2&amp;rut=x'>R&amp;D <b>guide</b></a></h2>
        <a class='result__snippet'>read <b>this</b></a></div>
        <form action="https://other.test"><input type=hidden name=s value=10></form>"#;
    let more = r#"<div class='result'><a class='result__a' href='https://doc.test/?a=1&amp;b=2'>same</a></div>
        <div class='web-result'><h2><a href='https://two.test'>second</a></h2></div>
        <div class='result'><a class='result__a' href='https://extra.test'>third</a></div>
        <form><input name=s value=25></form>"#;
    let server = Server::new([
        Reply::bytes("text/html", first),
        Reply::bytes("text/html", more),
    ])
    .await;
    let tool = DuckDuckSearchTool::with_client(client(&server)).options(DuckDuckGoOptions {
        max_results: 2,
        region: "fr-fr".into(),
        safesearch: SafeSearch::On,
    });
    let result = tool.run("a+b & поиск").await.unwrap();
    assert_eq!(result.query, "a+b & поиск");
    assert_eq!(result.results.len(), 2);
    assert_eq!(result.results[0].href, "https://doc.test/?a=1&b=2");
    assert_eq!(result.results[0].title, "R&D guide");
    assert_eq!(result.results[0].body, "read this");
    assert_eq!(result.results[1].href, "https://two.test");
    let sent = server.finish().await;
    sent[0]
        .check("GET /html/?q=a%2Bb+%26+%D0%BF%D0%BE%D0%B8%D1%81%D0%BA&b=&l=fr-fr&kl=fr-fr&kp=1 ");
    assert!(
        sent[1]
            .headers
            .lines()
            .next()
            .unwrap()
            .ends_with("&s=10 HTTP/1.1")
    );
    assert!(sent.iter().all(|r| !r.headers.contains("local-only")));
}

#[tokio::test]
async fn tavily_preserves_explicit_false_and_resolves_settings_for_each_call() {
    let server = Server::new([
        Reply::json(json!({"query":"amended","answer":"A","images":["https://a.test/pic"],"results":[
            {"url":"https://a.test","title":"A","content":"read","score":0.93,"raw_content":"# A","favicon":"https://a.test/icon"},
            {"url":"https://b.test"}]})),
        Reply::json(json!({"results":[]}))
    ]).await;
    let tool = TavilySearchTool::with_client(client(&server))
        .options(TavilyOptions {
            max_results: Some(3),
            search_depth: Some(SearchDepth::UltraFast),
            topic: Some(Topic::News),
            include_answer: Some(IncludeAnswer::Advanced),
            include_raw_content: Some(IncludeRawContent::Markdown),
            include_images: Some(true),
            time_range: Some(TimeRange::Month),
            start_date: Some("2025-01-01".into()),
            end_date: Some("2025-01-20".into()),
            days: Some(5),
            include_domains: Some(vec!["a.test".into()]),
            exclude_domains: Some(vec![]),
            country: Some("france".into()),
            auto_parameters: Some(false),
            include_favicon: Some(true),
        })
        .options_with(|vars, options| {
            if let Some(value) = vars.get("limit") {
                options.max_results =
                    Some(value.as_u64().ok_or(SearchError::Invalid("limit"))? as usize);
            }
            Ok(())
        });
    let vars = Variables::default();
    vars.set("limit", 1).unwrap();
    let data = tool.run_with("rust", &vars).await.unwrap();
    assert_eq!(data.query, "amended");
    assert_eq!(data.answer.as_deref(), Some("A"));
    assert_eq!(data.images, ["https://a.test/pic"]);
    assert_eq!(data.results.len(), 1);
    assert_eq!(data.results[0].score, Some(0.93));
    assert_eq!(data.results[0].raw_content.as_deref(), Some("# A"));
    assert_eq!(
        data.results[0].favicon.as_deref(),
        Some("https://a.test/icon")
    );
    assert_eq!(tool.run("next").await.unwrap().query, "next");
    let sent = server.finish().await;
    sent[0].check("POST /search ");
    assert!(sent[0].headers.contains("authorization: Bearer local-only"));
    assert_eq!(
        sent[0].json(),
        json!({
            "query":"rust","max_results":1,"search_depth":"ultra-fast","topic":"news",
            "include_answer":"advanced","include_raw_content":"markdown","include_images":true,
            "time_range":"month","start_date":"2025-01-01","end_date":"2025-01-20","days":5,
            "include_domains":["a.test"],"exclude_domains":[],"country":"france",
            "auto_parameters":false,"include_favicon":true
        })
    );
    assert_eq!(sent[1].json()["max_results"], 3);
}

#[tokio::test]
async fn perplexity_preserves_filter_syntax_and_citation_numbers_when_limiting_links() {
    let links = json!([{"title":"A","url":"https://a.test","snippet":"read","date":"2025-01-02"},{"url":"https://b.test"}]);
    let server = Server::new([
        Reply::json(json!({"results":links})),
        Reply::json(json!({"choices":[{"message":{"content":"see [2]"}}],
            "search_results":links, "citations":["https://a.test","https://b.test"],
            "images":[{},{"image_url":null},{"image_url":"https://b.test/pic","height":20}]})),
    ])
    .await;
    let kit = perplexity(&server);
    let search = kit
        .search()
        .options(SearchOptions {
            max_results: Some(1),
            max_tokens_per_page: Some(1000),
            search_domain_filter: Some(vec!["-ads.test".into()]),
            search_recency_filter: Some(RecencyFilter::Day),
            search_after_date_filter: Some("1/1/2025".into()),
            search_before_date_filter: Some("1/3/2025".into()),
        })
        .run("today")
        .await
        .unwrap();
    assert_eq!(search.results.len(), 1);
    assert_eq!(search.results[0].snippet.as_deref(), Some("read"));
    assert_eq!(search.results[0].date.as_deref(), Some("2025-01-02"));
    let answer = kit
        .answer()
        .options(AnswerOptions {
            model: SonarModel::SonarReasoningPro,
            max_tokens: 300,
            search_domain_filter: Some(vec!["doc.test".into()]),
            search_context_size: SearchContextSize::Low,
            search_mode: Some(SearchMode::Academic),
            search_recency_filter: Some(RecencyFilter::Year),
            return_images: Some(true),
            return_related_questions: Some(false),
            max_results: Some(1),
        })
        .run("why")
        .await
        .unwrap();
    assert_eq!(answer.results.len(), 1);
    assert_eq!(answer.citations, ["https://a.test", "https://b.test"]);
    assert_eq!(answer.content.as_deref(), Some("see [2]"));
    assert_eq!(answer.images.len(), 1);
    assert_eq!(answer.images[0].height, Some(20));
    let sent = server.finish().await;
    sent[0].check("POST /search ");
    sent[1].check("POST /chat/completions ");
    for req in &sent {
        assert!(req.headers.contains("authorization: Bearer local-only"));
        assert!(req.headers.contains("x-pplx-integration: ag2/1.4.5"));
    }
    assert_eq!(
        sent[0].json(),
        json!({"query":"today","max_results":1,"max_tokens_per_page":1000,
        "search_domain_filter":["-ads.test"],"search_recency_filter":"day","search_after_date_filter":"1/1/2025",
        "search_before_date_filter":"1/3/2025"})
    );
    assert_eq!(
        sent[1].json(),
        json!({"model":"sonar-reasoning-pro","messages":[
        {"role":"system","content":"Be precise and concise."},{"role":"user","content":"why"}],
        "max_tokens":300,"search_domain_filter":["doc.test"],"search_mode":"academic",
        "search_recency_filter":"year","return_images":true,"return_related_questions":false,
        "web_search_options":{"search_context_size":"low"}})
    );
}

#[tokio::test]
async fn no_results_and_request_defaults() {
    let server = Server::new([
        Reply::bytes("text/html", "<div class='no-results'>nothing</div>"),
        Reply::json(json!({"results":null,"images":null})),
        Reply::json(json!({"results":[]})),
        Reply::json(json!({"choices":[],"citations":["https://a.test"]})),
    ])
    .await;
    let http = client(&server);
    let kit = perplexity(&server);
    assert!(
        DuckDuckSearchTool::with_client(http.clone())
            .run("nothing")
            .await
            .unwrap()
            .results
            .is_empty()
    );
    let data = TavilySearchTool::with_client(http)
        .run("nothing")
        .await
        .unwrap();
    assert!(data.results.is_empty() && data.images.is_empty());
    assert_eq!(data.query, "nothing");
    assert!(
        kit.search()
            .run("nothing")
            .await
            .unwrap()
            .results
            .is_empty()
    );
    let answer = kit.answer().run("nothing").await.unwrap();
    assert!(answer.results.is_empty() && answer.content.is_none());
    assert_eq!(answer.citations, ["https://a.test"]);
    let sent = server.finish().await;
    sent[0].check("GET /html/?q=nothing&b=&l=us-en&kl=us-en&kp=-1 ");
    assert_eq!(sent[1].json(), json!({"query":"nothing"}));
    assert_eq!(sent[2].json(), json!({"query":"nothing"}));
    assert_eq!(
        sent[3].json(),
        json!({"model":"sonar","messages":[
        {"role":"system","content":"Be precise and concise."},{"role":"user","content":"nothing"}],
        "max_tokens":1000,"web_search_options":{"search_context_size":"high"}})
    );
}

#[tokio::test]
async fn response_failures_are_distinct_and_never_echo_credentials() {
    let limit = || {
        Reply::bytes("text/plain", "local-only")
            .status("429 Too Many Requests")
            .header("Retry-After", "12")
    };
    let server = Server::new([
        limit(),
        limit(),
        limit(),
        limit(),
        Reply::bytes("text/html", "<html>local-only</html>"),
        Reply::json(json!({"results":[{"url":"javascript:local-only"}]})),
        Reply::bytes("application/json", "local-only"),
        Reply::json(json!({"choices":"local-only"})),
        Reply::bytes("text/html", "challenge").status("202 Accepted"),
        Reply::json(json!({"error":"local-only"})).status("401 Unauthorized"),
        Reply::json(json!({"error":"local-only"})),
    ])
    .await;
    let ddg = DuckDuckSearchTool::with_client(client(&server));
    let tav = TavilySearchTool::with_client(client(&server));
    let kit = perplexity(&server);
    for expected in [
        SearchError::RateLimited {
            retry_after: Some(12),
        },
        SearchError::Malformed,
    ] {
        let errors = [
            ddg.run("q").await.unwrap_err(),
            tav.run("q").await.unwrap_err(),
            kit.search().run("q").await.unwrap_err(),
            kit.answer().run("q").await.unwrap_err(),
        ];
        for e in errors {
            assert_eq!(e, expected);
            assert!(!format!("{e} {e:?}").contains("local-only"));
        }
    }
    assert_eq!(
        ddg.run("q").await.unwrap_err(),
        SearchError::RateLimited { retry_after: None }
    );
    assert_eq!(tav.run("q").await.unwrap_err(), SearchError::Http(401));
    assert_eq!(
        kit.search().run("q").await.unwrap_err(),
        SearchError::Malformed
    );
    assert_eq!(server.finish().await.len(), 11);
}

#[tokio::test]
async fn challenges_are_specific_to_duckduckgo_and_redirects_do_not_leak_the_key() {
    let server = Server::new([
        Reply::bytes("text/html", "<form id='challenge-form'></form>"),
        Reply::json(json!({})).status("202 Accepted"),
        Reply::json(json!({}))
            .status("307 Temporary Redirect")
            .header("Location", "{{origin}}/redirected"),
    ])
    .await;
    let duck = DuckDuckSearchTool::with_client(client(&server));
    let web = TavilySearchTool::with_client(client(&server));
    assert_eq!(
        duck.run("q").await.unwrap_err(),
        SearchError::RateLimited { retry_after: None }
    );
    assert_eq!(web.run("q").await.unwrap_err(), SearchError::Http(202));
    let default_client = TavilySearchTool::new()
        .http_client(SearchClient::http_builder().no_proxy().build().unwrap())
        .base_url(&server.url)
        .api_key("local-only");
    assert_eq!(
        default_client.run("q").await.unwrap_err(),
        SearchError::Http(307)
    );
    assert_eq!(server.finish().await.len(), 3);
}

#[tokio::test]
async fn invalid_settings_fail_before_network() {
    let server = Server::new([]).await;
    let tool = TavilySearchTool::with_client(client(&server));
    assert_eq!(
        tool.run("  ").await.unwrap_err(),
        SearchError::Invalid("query")
    );
    assert_eq!(
        tool.clone().max_results(21).run("q").await.unwrap_err(),
        SearchError::Invalid("max_results")
    );
    assert_eq!(
        tool.clone().api_key("").run("q").await.unwrap_err(),
        SearchError::MissingKey("TAVILY_API_KEY")
    );
    assert_eq!(
        tool.base_url("http://local-only@host")
            .run("q")
            .await
            .unwrap_err(),
        SearchError::Invalid("base_url")
    );
    assert_eq!(
        perplexity(&server)
            .search()
            .max_results(0)
            .run("q")
            .await
            .unwrap_err(),
        SearchError::Invalid("max_results")
    );
    assert_eq!(
        DuckDuckSearchTool::with_client(client(&server))
            .max_results(0)
            .run("q")
            .await
            .unwrap_err(),
        SearchError::Invalid("max_results")
    );
    assert!(server.finish().await.is_empty());
}

#[tokio::test]
async fn model_gets_data_then_image_parts_and_only_redacted_failures_in_history() {
    let server=Server::new([
        Reply::json(json!({"error":"local-only"})).status("403 Forbidden"),
        Reply::json(json!({"choices":[{"message":{"content":"look"}}],
            "images":[{"image_url":"https://img.test/one"},{"title":"skip"},{"image_url":"https://img.test/two"}]})),
    ]).await;
    let model = TestConfig::new([
        Step::from(ToolCall::new("web", json!({"query":"a"}))),
        Step::from(ToolCall::new("perplexity_answer", json!({"query":"b"}))),
        Step::from("done"),
    ]);
    let web = TavilySearchTool::with_client(client(&server))
        .named("web")
        .options_with(|vars, o| {
            o.include_answer = Some(IncludeAnswer::Enabled(
                vars.get("answer")
                    .and_then(|v| v.as_bool())
                    .ok_or(SearchError::Invalid("answer"))?,
            ));
            Ok(())
        });
    let reply = Agent::new("desk", model.clone())
        .tools(perplexity(&server))
        .tool(web)
        .options(RunOptions::new().variable("answer", false))
        .ask("ask")
        .await
        .unwrap();
    assert_eq!(reply.tool_errors.len(), 1);
    let history = reply.history().await.unwrap();
    assert!(
        !format!("{history:?} {:?} {:?}", reply.tool_errors, model.requests())
            .contains("local-only")
    );
    let output = history
        .iter()
        .rev()
        .find(|e| matches!(e, Event::ToolResult(_)))
        .unwrap()
        .tool_output()
        .unwrap();
    assert!(matches!(&output.parts[0].part,ag2::Part::Data{data} if data["content"]=="look"));
    assert_eq!(
        output.parts[1..],
        [
            Input::image_url("https://img.test/one"),
            Input::image_url("https://img.test/two")
        ]
    );
    assert_eq!(
        server.finish().await[0].json(),
        json!({"query":"a","include_answer":false})
    );
}
