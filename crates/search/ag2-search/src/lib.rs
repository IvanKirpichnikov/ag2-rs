//! Shared execution of search tools. Only the query is visible to the model.
#![forbid(unsafe_code)]
mod client;
pub use client::{SearchClient, check_link, list, parameters};

use ag2_core::{Context, Input, Tool, ToolResult, Variables};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};

/// Errors intentionally carry no request URL, response text or SDK error.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SearchError {
    #[error("missing search credential ({0})")]
    MissingKey(&'static str),
    #[error("invalid search option: {0}")]
    Invalid(&'static str),
    #[error("search request failed")]
    Transport,
    #[error("search service returned HTTP {0}")]
    Http(u16),
    #[error("search rate limited")]
    RateLimited { retry_after: Option<u64> },
    #[error("invalid search response")]
    Malformed,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Query {
    /// The search query string.
    pub query: String,
}

#[async_trait]
pub trait Operation: Clone + Default + Send + Sync + 'static {
    type Response: Serialize + Send;
    const BASE_URL: &'static str;
    const NAME: &'static str;
    const DESCRIPTION: &'static str;

    fn set_limit(&mut self, max: usize);
    async fn execute(
        &self,
        client: &SearchClient,
        query: &str,
    ) -> Result<Self::Response, SearchError>;
    fn images(_response: &Self::Response) -> impl Iterator<Item = &str> {
        std::iter::empty()
    }
}

type Configure<O> = dyn Fn(&Variables, &mut O) -> Result<(), SearchError> + Send + Sync;

#[derive(Clone)]
pub struct SearchTool<O: Operation> {
    client: SearchClient,
    options: O,
    configure: Option<Arc<Configure<O>>>,
    name: String,
    description: String,
}

impl<O: Operation> Default for SearchTool<O> {
    fn default() -> Self {
        Self::with_client(SearchClient::new(O::BASE_URL))
    }
}
impl<O: Operation> SearchTool<O> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_client(client: SearchClient) -> Self {
        Self {
            client,
            options: O::default(),
            configure: None,
            name: O::NAME.into(),
            description: O::DESCRIPTION.into(),
        }
    }

    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }
    pub fn described(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.client = self.client.base_url(url);
        self
    }
    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.client = self.client.api_key(key);
        self
    }
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.client = self.client.http_client(client);
        self
    }
    pub fn timeout(mut self, value: Duration) -> Self {
        self.client = self.client.timeout(value);
        self
    }
    pub fn options(mut self, options: O) -> Self {
        self.options = options;
        self
    }
    pub fn max_results(mut self, max: usize) -> Self {
        self.options.set_limit(max);
        self
    }
    /// Resolve per-run options on a fresh copy. The model cannot set them in a call.
    pub fn options_with(
        mut self,
        resolve: impl Fn(&Variables, &mut O) -> Result<(), SearchError> + Send + Sync + 'static,
    ) -> Self {
        self.configure = Some(Arc::new(resolve));
        self
    }

    pub async fn run(&self, query: &str) -> Result<O::Response, SearchError> {
        self.run_with(query, &Variables::default()).await
    }
    pub async fn run_with(
        &self,
        query: &str,
        variables: &Variables,
    ) -> Result<O::Response, SearchError> {
        if query.trim().is_empty() {
            return Err(SearchError::Invalid("query"));
        }
        let mut options = self.options.clone();
        if let Some(resolve) = &self.configure {
            resolve(variables, &mut options)?;
        }
        options.execute(&self.client, query).await
    }
}

#[async_trait]
impl<O: Operation> Tool for SearchTool<O> {
    type Input = Query;
    type Output = ToolResult;
    type Error = SearchError;
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        &self.description
    }
    async fn call(&self, input: Query, context: Context) -> Result<ToolResult, SearchError> {
        let response = self.run_with(&input.query, &context.variables).await?;
        let data = serde_json::to_value(&response).map_err(|_| SearchError::Malformed)?;
        let mut result = ToolResult::new(Input::data(data));
        result
            .parts
            .extend(O::images(&response).map(Input::image_url));
        Ok(result)
    }
}
