//! DuckDuckGo's non-JavaScript HTML search endpoint.
#![forbid(unsafe_code)]
use ag2_search::{Operation, SearchClient, SearchError, SearchTool, check_link};
use async_trait::async_trait;
use reqwest::{Method, Url};
use scraper::{ElementRef, Html, Selector};
use serde::Serialize;
use std::collections::HashSet;

pub type DuckDuckSearchTool = SearchTool<DuckDuckGoOptions>;

#[derive(Debug, Clone, Copy, Default)]
pub enum SafeSearch {
    On,
    #[default]
    Moderate,
    Off,
}

#[derive(Clone, Debug)]
pub struct DuckDuckGoOptions {
    pub max_results: usize,
    pub region: String,
    pub safesearch: SafeSearch,
}
impl Default for DuckDuckGoOptions {
    fn default() -> Self {
        Self {
            max_results: 5,
            region: "us-en".into(),
            safesearch: SafeSearch::Moderate,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub query: String,
    pub results: Vec<SearchResult>,
}
#[derive(Debug, Serialize)]
pub struct SearchResult {
    pub title: String,
    pub href: String,
    pub body: String,
}

fn destination(href: &str) -> Result<Option<String>, SearchError> {
    let href = if href.starts_with("//") {
        format!("https:{href}")
    } else {
        href.to_owned()
    };
    let url = Url::parse(&href).map_err(|_| SearchError::Malformed)?;
    let link = match (url.host_str(), url.path()) {
        (Some("duckduckgo.com"), "/y.js") => return Ok(None),
        (Some("duckduckgo.com"), "/l/" | "/l") => url
            .query_pairs()
            .find(|(k, _)| k == "uddg")
            .map(|(_, v)| v.into_owned())
            .ok_or(SearchError::Malformed)?,
        _ => href,
    };
    check_link(&link)?;
    Ok(Some(link))
}

fn text(element: ElementRef<'_>) -> String {
    element
        .text()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn page(bytes: &[u8], offset: usize) -> Result<(Vec<SearchResult>, Option<usize>), SearchError> {
    let html =
        Html::parse_document(std::str::from_utf8(bytes).map_err(|_| SearchError::Malformed)?);
    let select = |s: &str| Selector::parse(s).expect("static CSS selector");
    if html
        .select(&select("#anomaly-modal, .anomaly-modal, #challenge-form"))
        .next()
        .is_some()
    {
        return Err(SearchError::RateLimited { retry_after: None });
    }
    let heading = select("a.result__a, h2 a");
    let snippet = select(".result__snippet, .snippet");
    let mut results = Vec::new();
    let rows = select("div:is(.result, .web-result):not(.result--ad, .result--no-result)");
    for row in html.select(&rows) {
        let title = row.select(&heading).next().ok_or(SearchError::Malformed)?;
        let Some(href) = destination(title.attr("href").ok_or(SearchError::Malformed)?)? else {
            continue;
        };
        results.push(SearchResult {
            title: text(title),
            href,
            body: row.select(&snippet).next().map(text).unwrap_or_default(),
        });
    }
    if results.is_empty()
        && html
            .select(&select("#no-results, .no-results, .result--no-result"))
            .next()
            .is_none()
    {
        return Err(SearchError::Malformed);
    }
    // Only read the next offset, never a form action or arbitrary hidden parameters.
    let next = html
        .select(&select("form input[name=s]"))
        .filter_map(|input| input.attr("value")?.parse::<usize>().ok())
        .filter(|s| *s > offset)
        .min();
    Ok((results, next))
}

#[async_trait]
impl Operation for DuckDuckGoOptions {
    type Response = SearchResponse;
    const BASE_URL: &'static str = "https://html.duckduckgo.com";
    const NAME: &'static str = "duckduckgo_search";
    const DESCRIPTION: &'static str =
        "Search the web using DuckDuckGo. Returns titles, URLs, and snippets for each result.";

    fn set_limit(&mut self, max: usize) {
        self.max_results = max
    }

    async fn execute(
        &self,
        client: &SearchClient,
        query: &str,
    ) -> Result<SearchResponse, SearchError> {
        if self.max_results == 0 {
            return Err(SearchError::Invalid("max_results"));
        }
        if self.region.trim().is_empty() {
            return Err(SearchError::Invalid("region"));
        }
        let safe = match self.safesearch {
            SafeSearch::On => "1",
            SafeSearch::Moderate => "-1",
            SafeSearch::Off => "-2",
        };
        let mut results = Vec::new();
        let mut seen = HashSet::new();
        let mut offset = 0;
        loop {
            let mut request = client.request(Method::GET, "/html/", None)?.query(&[
                ("q", query),
                ("b", ""),
                ("l", &self.region),
                ("kl", &self.region),
                ("kp", safe),
            ]);
            if offset > 0 {
                request = request.query(&[("s", offset)])
            }
            let bytes = match SearchClient::send(request).await {
                Err(SearchError::Http(202)) => {
                    return Err(SearchError::RateLimited { retry_after: None });
                }
                result => result?,
            };
            let (items, next) = page(&bytes, offset)?;
            let previous = results.len();
            results.extend(
                items
                    .into_iter()
                    .filter(|item| seen.insert(item.href.clone()))
                    .take(self.max_results - previous),
            );
            if results.len() == previous || results.len() == self.max_results {
                break;
            }
            let Some(s) = next else { break };
            offset = s;
        }
        Ok(SearchResponse {
            query: query.into(),
            results,
        })
    }
}
