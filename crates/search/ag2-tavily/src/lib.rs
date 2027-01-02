//! Tavily web search for AG2.
#![forbid(unsafe_code)]
use ag2_search::{Operation, SearchClient, SearchError, SearchTool, check_link, list, parameters};
use async_trait::async_trait;
use reqwest::Method;
use serde::{Deserialize, Serialize};

pub type TavilySearchTool = SearchTool<TavilyOptions>;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SearchDepth {
    Basic,
    Advanced,
    Fast,
    UltraFast,
}
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Topic {
    General,
    News,
    Finance,
}
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeRange {
    Day,
    Week,
    Month,
    Year,
}
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IncludeAnswer {
    Basic,
    Advanced,
    #[serde(untagged)]
    Enabled(bool),
}
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum IncludeRawContent {
    Markdown,
    Text,
    #[serde(untagged)]
    Enabled(bool),
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TavilyOptions {
    pub max_results: Option<usize>,
    pub search_depth: Option<SearchDepth>,
    pub topic: Option<Topic>,
    pub include_answer: Option<IncludeAnswer>,
    pub include_raw_content: Option<IncludeRawContent>,
    pub include_images: Option<bool>,
    pub time_range: Option<TimeRange>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub days: Option<u32>,
    pub include_domains: Option<Vec<String>>,
    pub exclude_domains: Option<Vec<String>>,
    pub country: Option<String>,
    pub auto_parameters: Option<bool>,
    pub include_favicon: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SearchResult {
    #[serde(default)]
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub content: String,
    pub score: Option<f64>,
    pub raw_content: Option<String>,
    pub favicon: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SearchResponse {
    #[serde(default)]
    pub query: String,
    #[serde(deserialize_with = "list")]
    pub results: Vec<SearchResult>,
    pub answer: Option<String>,
    #[serde(default, deserialize_with = "list")]
    pub images: Vec<String>,
}

#[async_trait]
impl Operation for TavilyOptions {
    type Response = SearchResponse;
    const BASE_URL: &'static str = "https://api.tavily.com";
    const NAME: &'static str = "tavily_search";
    const DESCRIPTION: &'static str = "Search the web using Tavily. Returns titles, URLs, snippets, relevance scores, and optional answer, raw content, and images.";

    fn set_limit(&mut self, max: usize) {
        self.max_results = Some(max)
    }

    async fn execute(
        &self,
        client: &SearchClient,
        query: &str,
    ) -> Result<SearchResponse, SearchError> {
        let mut body = parameters(self, self.max_results)?;
        body["query"] = query.into();
        let request = client
            .request(Method::POST, "/search", Some("TAVILY_API_KEY"))?
            .json(&body);
        let bytes = SearchClient::send(request).await?;
        let mut response: SearchResponse =
            serde_json::from_slice(&bytes).map_err(|_| SearchError::Malformed)?;
        if response.query.is_empty() {
            response.query = query.to_owned();
        }
        if let Some(max) = self.max_results {
            response.results.truncate(max);
        }
        for item in &response.results {
            check_link(&item.url)?;
        }
        for url in &response.images {
            check_link(url)?;
        }
        Ok(response)
    }
}
