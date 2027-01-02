use crate::SearchError;
use reqwest::{Client, Method, RequestBuilder, StatusCode, Url, header::RETRY_AFTER};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::time::Duration;

/// Shared connection pool. Credentials are only applied for authenticated operations.
#[derive(Clone)]
pub struct SearchClient {
    http: Result<Client, SearchError>,
    url: String,
    key: Option<String>,
    timeout: Option<Duration>,
}

impl SearchClient {
    /// Keep the default redirect policy when configuring a proxy or custom TLS roots.
    pub fn http_builder() -> reqwest::ClientBuilder {
        Client::builder().redirect(reqwest::redirect::Policy::none())
    }

    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            http: Self::http_builder()
                .build()
                .map_err(|_| SearchError::Transport),
            url: base_url.into(),
            key: None,
            timeout: None,
        }
    }
    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }
    /// A supplied client controls TLS, proxy and redirect policies.
    pub fn http_client(mut self, http: Client) -> Self {
        self.http = Ok(http);
        self
    }
    pub fn timeout(mut self, value: Duration) -> Self {
        self.timeout = Some(value);
        self
    }

    pub fn request(
        &self,
        method: Method,
        path: &str,
        credential: Option<&'static str>,
    ) -> Result<RequestBuilder, SearchError> {
        let url = Url::parse(&self.url).map_err(|_| SearchError::Invalid("base_url"))?;
        if !is_web(&url)
            || url.query().is_some()
            || url.fragment().is_some()
            || !path.starts_with('/')
        {
            return Err(SearchError::Invalid("base_url"));
        }
        let http = self.http.as_ref().map_err(Clone::clone)?;
        let mut req = http.request(method, format!("{}{path}", self.url.trim_end_matches('/')));
        if let Some(env) = credential {
            let key = self
                .key
                .clone()
                .or_else(|| std::env::var(env).ok())
                .filter(|s| !s.trim().is_empty())
                .ok_or(SearchError::MissingKey(env))?;
            req = req.bearer_auth(key);
        }
        if let Some(value) = self.timeout {
            req = req.timeout(value);
        }
        Ok(req)
    }

    pub async fn send(req: RequestBuilder) -> Result<Vec<u8>, SearchError> {
        let mut response = req.send().await.map_err(|_| SearchError::Transport)?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok());
            return Err(SearchError::RateLimited { retry_after });
        }
        if !status.is_success() || status == StatusCode::ACCEPTED {
            return Err(SearchError::Http(status.as_u16()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| SearchError::Transport)? {
            if body.len() + chunk.len() > 16 * 1024 * 1024 {
                return Err(SearchError::Malformed);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

fn is_web(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
}
pub fn check_link(link: &str) -> Result<(), SearchError> {
    if Url::parse(link).is_ok_and(|url| is_web(&url)) {
        Ok(())
    } else {
        Err(SearchError::Malformed)
    }
}

/// Preserve explicit false and empty lists while omitting unset SDK parameters.
pub fn parameters(
    options: &impl Serialize,
    max_results: Option<usize>,
) -> Result<Value, SearchError> {
    if max_results.is_some_and(|n| !(1..=20).contains(&n)) {
        return Err(SearchError::Invalid("max_results"));
    }
    let mut body = serde_json::to_value(options).map_err(|_| SearchError::Invalid("parameters"))?;
    body.as_object_mut()
        .ok_or(SearchError::Invalid("parameters"))?
        .retain(|_, value| !value.is_null());
    Ok(body)
}

/// A present null list represents no matches. Required fields still reject missing keys.
pub fn list<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Vec<T>, D::Error> {
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}
