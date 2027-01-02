//! OpenAI managed containers. Only a handle returned by create can release
//! the remote resource. A borrowed handle never acquires ownership by ID.
use crate::OpenAIResponsesConfig;
use ag2_core::{
    Error, FileContent, Input,
    builtin::{CodeExecutionTool, ShellTool},
};
use ag2_http::{
    Settings,
    builtin::{check, domains, fields, names},
    resource_id,
};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    ops::Deref,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryLimit {
    #[serde(rename = "1g")]
    Gb1,
    #[serde(rename = "4g")]
    Gb4,
    #[serde(rename = "16g")]
    Gb16,
    #[serde(rename = "64g")]
    Gb64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct ExpiresAfter {
    /// Idle minutes, anchored at last_active_at.
    pub minutes: u32,
}

#[derive(Clone, Debug, Default)]
pub struct CreateContainer {
    pub name: String,
    pub expires_after: Option<ExpiresAfter>,
    pub memory_limit: Option<MemoryLimit>,
    /// Already uploaded OpenAI files to copy into the container.
    pub file_ids: Vec<String>,
    /// Empty uses OpenAI's default network isolation.
    pub allowed_domains: Vec<String>,
}

impl CreateContainer {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    fn body(&self) -> Result<Value, Error> {
        check(!self.name.trim().is_empty(), "missing container name")?;
        check(
            self.expires_after.is_none_or(|ttl| ttl.minutes > 0),
            "container lifetime must be positive",
        )?;
        names(&self.file_ids)?;
        for id in &self.file_ids {
            resource_id(id)?;
        }
        domains(&self.allowed_domains, &[])?;
        Ok(fields(json!({
            "name":self.name,
            "memory_limit": self.memory_limit,
            "file_ids":self.file_ids,
            "expires_after":self.expires_after.map(|policy|json!({"anchor":"last_active_at","minutes":policy.minutes})),
            "network_policy":(!self.allowed_domains.is_empty()).then(||json!({"type":"allowlist","allowed_domains":self.allowed_domains}))
        })))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ContainerInfo {
    pub id: String,
    pub name: Option<String>,
    pub status: Option<String>,
    pub created_at: Option<u64>,
    pub last_active_at: Option<u64>,
    pub expires_after: Option<ExpiresAfter>,
    pub memory_limit: Option<MemoryLimit>,
}

impl ContainerInfo {
    /// Estimated Unix seconds based on the latest activity reported by the provider.
    pub fn expires_at(&self) -> Option<u64> {
        self.last_active_at
            .or(self.created_at)?
            .checked_add(u64::from(self.expires_after?.minutes) * 60)
    }

    pub fn expired_at(&self, unix_seconds: u64) -> bool {
        matches!(self.status.as_deref(), Some("expired" | "deleted"))
            || self.expires_at().is_some_and(|end| unix_seconds >= end)
    }

    fn check(&self) -> Result<(), Error> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if self.expired_at(now) {
            return Err(expired());
        }
        Ok(())
    }
}

fn expired() -> Error {
    Error::Provider("OpenAI: container expired or deleted".into())
}

#[derive(Clone)]
pub struct ContainerManager {
    settings: Settings,
}

impl OpenAIResponsesConfig {
    pub fn containers(&self) -> ContainerManager {
        ContainerManager {
            settings: self.0.clone(),
        }
    }
}

impl ContainerManager {
    fn request(&self, method: Method, path: &str) -> Result<RequestBuilder, Error> {
        let url = format!(
            "{}/containers{path}",
            self.settings.base_url.trim_end_matches('/')
        );
        Ok(self
            .settings
            .resource(method, &url)?
            .bearer_auth(self.settings.require_key(&["OPENAI_API_KEY"])?))
    }

    async fn execute(&self, request: RequestBuilder) -> Result<Response, Error> {
        let response = self.settings.execute_with_status(request).await?;
        match response.status() {
            StatusCode::GONE => Err(expired()),
            s if s.is_success() => Ok(response),
            s => Err(self.settings.error(&format!("container request HTTP {s}"))),
        }
    }

    async fn json<T: serde::de::DeserializeOwned>(
        &self,
        request: RequestBuilder,
    ) -> Result<T, Error> {
        self.execute(request)
            .await?
            .json()
            .await
            .map_err(|_| self.settings.error("invalid container response"))
    }

    pub async fn create(&self, options: CreateContainer) -> Result<OwnedContainer, Error> {
        let body = options.body()?;
        let mut info: ContainerInfo = self
            .json(self.request(Method::POST, "")?.json(&body))
            .await?;
        resource_id(&info.id).map_err(|_| self.settings.error("invalid container ID"))?;
        info.expires_after = info.expires_after.or(options.expires_after);
        info.memory_limit = info.memory_limit.or(options.memory_limit);
        Ok(OwnedContainer(Container {
            manager: self.clone(),
            info,
            released: false,
        }))
    }

    /// Fetch metadata, even if the server still lists an expired container.
    pub async fn info(&self, id: &str) -> Result<ContainerInfo, Error> {
        let path = format!("/{}", resource_id(id)?);
        let info: ContainerInfo = self.json(self.request(Method::GET, &path)?).await?;
        if info.id != id {
            return Err(self.settings.error("container identity mismatch"));
        }
        Ok(info)
    }

    pub async fn select(&self, id: &str) -> Result<Container, Error> {
        let info = self.info(id).await?;
        info.check()?;
        Ok(Container {
            manager: self.clone(),
            info,
            released: false,
        })
    }
}

/// Read-only access to the lifecycle. Can be used to configure either
/// execution tool, list artifacts and read their bytes.
pub struct Container {
    manager: ContainerManager,
    info: ContainerInfo,
    released: bool,
}

impl Container {
    pub fn info(&self) -> &ContainerInfo {
        &self.info
    }
    /// Refresh the activity and expiry snapshot after using a container.
    pub async fn refresh(&mut self) -> Result<(), Error> {
        check(!self.released, "container already released")?;
        self.info = self.manager.info(&self.info.id).await?;
        self.info.check()
    }
    fn active(&self) -> Result<&str, Error> {
        check(!self.released, "container already released")?;
        self.info.check()?;
        Ok(&self.info.id)
    }
    pub fn shell(&self) -> Result<ShellTool, Error> {
        Ok(ShellTool::Container(self.active()?.to_owned()))
    }
    pub fn code_interpreter(&self) -> Result<CodeExecutionTool, Error> {
        Ok(CodeExecutionTool::Container(self.active()?.to_owned()))
    }

    pub async fn files(&self) -> Result<Vec<ContainerFile>, Error> {
        #[derive(Deserialize)]
        struct Page {
            data: Vec<ContainerFile>,
            has_more: bool,
            last_id: Option<String>,
        }
        let id = self.active()?;
        let path = format!("/{id}/files");
        let mut after: Option<String> = None;
        let mut files = Vec::new();
        let mut seen = HashSet::new();
        loop {
            let mut request = self.manager.request(Method::GET, &path)?;
            if let Some(cursor) = &after {
                request = request.query(&[("after", cursor)]);
            }
            let page: Page = self.manager.json(request).await?;
            for file in &page.data {
                file.valid_for(id)?;
                if !seen.insert(file.id.clone()) {
                    return Err(self.manager.settings.error("duplicate container file"));
                }
            }
            if !page.has_more {
                files.extend(page.data);
                return Ok(files);
            }
            let last = page
                .data
                .last()
                .ok_or_else(|| self.manager.settings.error("missing container file cursor"))?;
            if page.last_id.as_ref().is_some_and(|v| v != &last.id) {
                return Err(self.manager.settings.error("invalid container file cursor"));
            }
            after = Some(last.id.clone());
            files.extend(page.data);
        }
    }

    /// Downloads use only validated provider IDs, never a model-generated path or URL.
    pub async fn download(&self, file: &ContainerFile) -> Result<FileContent, Error> {
        let id = self.active()?;
        file.valid_for(id)?;
        let path = format!("/{id}/files/{}/content", file.id);
        let response = self
            .manager
            .execute(self.manager.request(Method::GET, &path)?)
            .await?;
        let media_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next())
            .map(|s| s.trim().to_owned());
        let data = response
            .bytes()
            .await
            .map_err(|_| self.manager.settings.error("incomplete container file"))?;
        if file
            .bytes
            .is_some_and(|expected| expected != data.len() as u64)
        {
            return Err(self
                .manager
                .settings
                .error("container file length mismatch"));
        }
        let name = file
            .path
            .as_deref()
            .and_then(|p| p.rsplit(['/', '\\']).next())
            .map(String::from);
        Ok(FileContent {
            name,
            data: data.to_vec(),
            media_type,
        })
    }
}

#[must_use = "call release().await when this application is finished with the container"]
pub struct OwnedContainer(Container);

impl Deref for OwnedContainer {
    type Target = Container;
    fn deref(&self) -> &Container {
        &self.0
    }
}

impl OwnedContainer {
    pub async fn refresh(&mut self) -> Result<(), Error> {
        self.0.refresh().await
    }
    /// Explicit asynchronous cleanup. A failed deletion can be retried.
    pub async fn release(&mut self) -> Result<(), Error> {
        if self.0.released {
            return Ok(());
        }
        let manager = &self.0.manager;
        let request = manager.request(Method::DELETE, &format!("/{}", self.0.info.id))?;
        let status = manager
            .settings
            .execute_with_status(request)
            .await?
            .status();
        if !status.is_success() && !matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
            return Err(manager
                .settings
                .error(&format!("container release HTTP {status}")));
        }
        self.0.released = true;
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ContainerFile {
    pub container_id: String,
    #[serde(alias = "file_id")]
    pub id: String,
    #[serde(alias = "filename")]
    pub path: Option<String>,
    pub bytes: Option<u64>,
    pub created_at: Option<u64>,
    pub source: Option<String>,
}

impl ContainerFile {
    fn valid_for(&self, container: &str) -> Result<(), Error> {
        check(
            self.container_id == container,
            "file belongs to another container",
        )?;
        resource_id(&self.id)?;
        Ok(())
    }

    pub fn citations(parts: &[Input]) -> Result<Vec<Self>, Error> {
        let mut files = Vec::new();
        for part in parts {
            for annotation in part
                .metadata
                .get("annotations")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if annotation["type"] != "container_file_citation" {
                    continue;
                }
                let file: Self = serde_json::from_value(annotation.clone())
                    .map_err(|_| Error::Provider("invalid container citation".into()))?;
                resource_id(&file.container_id)?;
                resource_id(&file.id)?;
                files.push(file);
            }
        }
        Ok(files)
    }
}
