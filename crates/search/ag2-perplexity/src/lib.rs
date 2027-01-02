//! Perplexity web search and Sonar answers, separately or as a pair.
#![forbid(unsafe_code)]
use ag2_core::RegisteredTool;
use ag2_search::{Operation, SearchClient, SearchError, SearchTool, check_link, list, parameters};
use async_trait::async_trait;
use reqwest::Method;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::time::Duration;

pub type PerplexitySearchTool = SearchTool<SearchOptions>;
pub type PerplexityAnswerTool = SearchTool<AnswerOptions>;

const BASE: &str = "https://api.perplexity.ai";

#[derive(Clone)]
pub struct PerplexitySearchToolkit(SearchClient);

impl Default for PerplexitySearchToolkit {
    fn default() -> Self {
        Self(SearchClient::new(BASE))
    }
}
impl PerplexitySearchToolkit {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn base_url(self, url: impl Into<String>) -> Self {
        Self(self.0.base_url(url))
    }
    pub fn http_client(self, http: reqwest::Client) -> Self {
        Self(self.0.http_client(http))
    }
    pub fn timeout(self, timeout: Duration) -> Self {
        Self(self.0.timeout(timeout))
    }
    pub fn api_key(self, key: impl Into<String>) -> Self {
        Self(self.0.api_key(key))
    }
    pub fn search(&self) -> PerplexitySearchTool {
        SearchTool::with_client(self.0.clone())
    }
    pub fn answer(&self) -> PerplexityAnswerTool {
        SearchTool::with_client(self.0.clone())
    }
}
impl IntoIterator for PerplexitySearchToolkit {
    type Item = RegisteredTool;
    type IntoIter = std::array::IntoIter<RegisteredTool, 2>;
    fn into_iter(self) -> Self::IntoIter {
        [self.search().into(), self.answer().into()].into_iter()
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RecencyFilter {
    Hour,
    Day,
    Week,
    Month,
    Year,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    Web,
    Academic,
    Sec,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchContextSize {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SonarModel {
    Sonar,
    SonarPro,
    SonarDeepResearch,
    SonarReasoning,
    SonarReasoningPro,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct SearchOptions {
    pub max_results: Option<usize>,
    pub max_tokens_per_page: Option<u32>,
    pub search_domain_filter: Option<Vec<String>>,
    pub search_recency_filter: Option<RecencyFilter>,
    pub search_after_date_filter: Option<String>,
    pub search_before_date_filter: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AnswerOptions {
    pub model: SonarModel,
    pub max_tokens: u32,
    pub search_domain_filter: Option<Vec<String>>,
    pub search_recency_filter: Option<RecencyFilter>,
    #[serde(skip)]
    pub search_context_size: SearchContextSize,
    pub search_mode: Option<SearchMode>,
    pub return_images: Option<bool>,
    pub return_related_questions: Option<bool>,
    /// Local cap for ranked links. Keep all citations referenced by the answer.
    #[serde(skip)]
    pub max_results: Option<usize>,
}
impl Default for AnswerOptions {
    fn default() -> Self {
        Self {
            model: SonarModel::Sonar,
            max_tokens: 1000,
            search_context_size: SearchContextSize::High,
            search_domain_filter: None,
            search_recency_filter: None,
            search_mode: None,
            return_images: None,
            return_related_questions: None,
            max_results: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PerplexitySearchResult {
    #[serde(default)]
    pub title: String,
    pub url: String,
    pub snippet: Option<String>,
    pub date: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PerplexityImageMeta {
    pub image_url: String,
    pub origin_url: Option<String>,
    pub title: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct PerplexitySearchResponse {
    pub query: String,
    pub results: Vec<PerplexitySearchResult>,
    pub content: Option<String>,
    pub citations: Vec<String>,
    pub images: Vec<PerplexityImageMeta>,
}

async fn post<T: DeserializeOwned>(
    client: &SearchClient,
    path: &str,
    body: Value,
) -> Result<T, SearchError> {
    let request = client
        .request(Method::POST, path, Some("PERPLEXITY_API_KEY"))?
        .header("X-Pplx-Integration", "ag2/1.4.5")
        .json(&body);
    let response = SearchClient::send(request).await?;
    serde_json::from_slice(&response).map_err(|_| SearchError::Malformed)
}

impl PerplexitySearchResponse {
    fn checked(mut self, max: Option<usize>) -> Result<Self, SearchError> {
        if let Some(max) = max {
            self.results.truncate(max);
        }
        for item in &self.results {
            check_link(&item.url)?
        }
        for url in &self.citations {
            check_link(url)?
        }
        for image in &self.images {
            check_link(&image.image_url)?
        }
        Ok(self)
    }
}

#[derive(Deserialize)]
struct Search {
    #[serde(deserialize_with = "list")]
    results: Vec<PerplexitySearchResult>,
}

#[async_trait]
impl Operation for SearchOptions {
    type Response = PerplexitySearchResponse;
    const BASE_URL: &'static str = BASE;
    const NAME: &'static str = "perplexity_search";
    const DESCRIPTION: &'static str = "Search the web with the Perplexity Search API. Returns ranked results with title, URL, snippet, and date.";

    fn set_limit(&mut self, max: usize) {
        self.max_results = Some(max)
    }

    async fn execute(
        &self,
        client: &SearchClient,
        query: &str,
    ) -> Result<Self::Response, SearchError> {
        let mut body = parameters(self, self.max_results)?;
        body["query"] = query.into();
        let data: Search = post(client, "/search", body).await?;
        PerplexitySearchResponse {
            query: query.into(),
            results: data.results,
            content: None,
            citations: vec![],
            images: vec![],
        }
        .checked(self.max_results)
    }
}

#[derive(Deserialize)]
struct Message {
    content: Option<String>,
}
#[derive(Deserialize)]
struct Choice {
    message: Message,
}
#[derive(Deserialize)]
struct Answer {
    #[serde(deserialize_with = "list")]
    choices: Vec<Choice>,
    #[serde(default, deserialize_with = "list")]
    search_results: Vec<PerplexitySearchResult>,
    #[serde(default, deserialize_with = "list")]
    citations: Vec<String>,
    #[serde(default, deserialize_with = "list")]
    images: Vec<Value>,
}

#[async_trait]
impl Operation for AnswerOptions {
    type Response = PerplexitySearchResponse;
    const BASE_URL: &'static str = BASE;
    const NAME: &'static str = "perplexity_answer";
    const DESCRIPTION: &'static str = "Ask Perplexity AI for an LLM-generated answer with web citations. Returns content text plus ranked search results and citations.";

    fn set_limit(&mut self, max: usize) {
        self.max_results = Some(max)
    }

    async fn execute(
        &self,
        client: &SearchClient,
        query: &str,
    ) -> Result<Self::Response, SearchError> {
        if self.max_results == Some(0) {
            return Err(SearchError::Invalid("max_results"));
        }
        if self.max_tokens == 0 {
            return Err(SearchError::Invalid("max_tokens"));
        }
        let mut body = parameters(self, None)?;
        body["messages"] = json!([
            {"role":"system","content":"Be precise and concise."},
            {"role":"user","content":query}
        ]);
        body["web_search_options"] = json!({"search_context_size":self.search_context_size});
        let data: Answer = post(client, "/chat/completions", body).await?;
        let images = data
            .images
            .into_iter()
            .filter(|img| img["image_url"].as_str().is_some_and(|url| !url.is_empty()))
            .map(serde_json::from_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| SearchError::Malformed)?;
        PerplexitySearchResponse {
            query: query.into(),
            results: data.search_results,
            content: data
                .choices
                .into_iter()
                .next()
                .and_then(|choice| choice.message.content),
            citations: data.citations,
            images,
        }
        .checked(self.max_results)
    }

    fn images(response: &Self::Response) -> impl Iterator<Item = &str> {
        response.images.iter().map(|img| img.image_url.as_str())
    }
}
