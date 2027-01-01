//! Provider-managed files. Operations are explicit, including deletion.
//! Neither upload bytes nor credentials are serialized into conversation history.
use crate::{Error, Input, Part, Provider};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{path::Path, sync::Arc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FileRead {
    #[default]
    Unsupported,
    Content,
    GeneratedOnly,
    BatchOnly,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileCapabilities {
    pub upload: bool,
    pub list: bool,
    pub read: FileRead,
    pub delete: bool,
    pub reference: bool,
}

/// Owned bytes and an explicit display name. Debug output deliberately omits payloads.
pub struct FileUpload {
    pub filename: String,
    pub data: Vec<u8>,
    pub media_type: Option<String>,
    pub purpose: Option<String>,
    /// Optional target for Z.ai retrieval uploads.
    pub knowledge_id: Option<String>,
}
impl std::fmt::Debug for FileUpload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileUpload")
            .field("bytes", &self.data.len())
            .field("media_type", &self.media_type)
            .finish_non_exhaustive()
    }
}
impl FileUpload {
    pub fn new(filename: impl Into<String>, data: impl Into<Vec<u8>>) -> Self {
        Self {
            filename: filename.into(),
            data: data.into(),
            media_type: None,
            purpose: None,
            knowledge_id: None,
        }
    }
    pub async fn from_path(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| Error::Config("file upload requires a UTF-8 file name".into()))?;
        let data = tokio::fs::read(path)
            .await
            .map_err(|e| Error::Storage(format!("read upload file: {}", e.kind())))?;
        Ok(Self::new(name, data))
    }
    pub fn media_type(mut self, media_type: impl Into<String>) -> Self {
        self.media_type = Some(media_type.into());
        self
    }
    pub fn purpose(mut self, purpose: impl Into<String>) -> Self {
        self.purpose = Some(purpose.into());
        self
    }
    pub fn knowledge_id(mut self, id: impl Into<String>) -> Self {
        self.knowledge_id = Some(id.into());
        self
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct FileContent {
    pub name: Option<String>,
    pub data: Vec<u8>,
    pub media_type: Option<String>,
}

impl std::fmt::Debug for FileContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileContent")
            .field("bytes", &self.data.len())
            .field("media_type", &self.media_type)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UploadedFile {
    pub provider: String,
    pub file_id: String,
    pub filename: Option<String>,
    pub media_type: Option<String>,
    pub bytes_count: Option<u64>,
    /// Whether this purpose supports passing the ID to this provider's model.
    pub referenceable: bool,
    /// Provider processing state, if returned. Re-list to refresh a pending file.
    pub state: Option<String>,
    pub purpose: Option<String>,
    /// Unix timestamps in seconds, when returned by the service.
    pub created_at: Option<f64>,
    pub expires_at: Option<f64>,
}
impl UploadedFile {
    pub fn is_expired(&self) -> bool {
        self.expires_at.is_some_and(|t| t <= crate::event::now())
    }
    /// Keep a typed provider binding and expiration in portable FileIdInput metadata.
    pub fn input(&self) -> Result<Input, Error> {
        if matches!(self.state.as_deref(), Some("PROCESSING" | "FAILED")) {
            return Err(Error::Provider(format!(
                "{}: file is not ready for input",
                self.provider
            )));
        }
        if !self.referenceable {
            return Err(Error::Config(format!(
                "{}: file purpose does not support model input",
                self.provider
            )));
        }
        let mut input = Input::file_id(&self.file_id, self.filename.clone());
        input
            .metadata
            .insert("file_provider".into(), json!(self.provider));
        if let Some(media) = &self.media_type {
            input.metadata.insert("media_type".into(), json!(media));
        }
        if let Some(expires) = self.expires_at {
            input
                .metadata
                .insert("file_expires_at".into(), json!(expires));
        }
        if let Some(purpose) = &self.purpose {
            input.metadata.insert("file_purpose".into(), json!(purpose));
        }
        input.validate_file(&self.provider)?;
        Ok(input)
    }
    pub async fn read(&self, files: &FilesApi) -> Result<FileContent, Error> {
        self.check_client(files)?;
        if self.is_expired() {
            return Err(Error::Provider("file reference expired".into()));
        }
        if files.capabilities().read == FileRead::BatchOnly
            && self.purpose.as_deref().is_some_and(|p| p != "batch")
        {
            return Err(Error::Provider(format!(
                "{}: only batch files can be downloaded",
                self.provider
            )));
        }
        let mut content = files.read(&self.file_id).await?;
        if content.name.is_none() {
            content.name.clone_from(&self.filename);
        }
        if self.media_type.is_some()
            && matches!(
                content.media_type.as_deref(),
                None | Some("application/octet-stream")
            )
        {
            content.media_type.clone_from(&self.media_type);
        }
        Ok(content)
    }
    /// Deletion remains available even if a locally cached expiration has passed.
    pub async fn delete(&self, files: &FilesApi) -> Result<(), Error> {
        self.check_client(files)?;
        files.delete(&self.file_id).await
    }
    fn check_client(&self, files: &FilesApi) -> Result<(), Error> {
        if files.provider() != self.provider {
            return Err(Error::Config("file belongs to a different provider".into()));
        }
        Ok(())
    }
}
impl TryFrom<&UploadedFile> for Input {
    type Error = Error;
    fn try_from(file: &UploadedFile) -> Result<Self, Error> {
        file.input()
    }
}
impl Input {
    /// Recheck a reference at dispatch, including after history recovery.
    /// Bare IDs created with Input::file_id have no local expiration or binding.
    pub fn validate_file(&self, provider: &str) -> Result<(), Error> {
        let Part::FileId { file_id, .. } = &self.part else {
            return Ok(());
        };
        if file_id.trim().is_empty() {
            return Err(Error::Config("empty file ID".into()));
        }
        if self
            .metadata
            .get("file_provider")
            .is_some_and(|p| p != provider)
        {
            return Err(Error::Config("file belongs to a different provider".into()));
        }
        if self
            .metadata
            .get("file_expires_at")
            .and_then(|v| v.as_f64())
            .is_some_and(|t| t <= crate::event::now())
        {
            return Err(Error::Provider("file reference expired".into()));
        }
        Ok(())
    }
}

/// Adapter implemented by providers with remote file storage.
#[async_trait]
pub trait FilesClient: Send + Sync + 'static {
    fn provider(&self) -> &str;
    fn capabilities(&self) -> FileCapabilities;
    async fn upload(&self, upload: FileUpload) -> Result<UploadedFile, Error>;
    async fn list(&self) -> Result<Vec<UploadedFile>, Error>;
    async fn read(&self, id: &str) -> Result<FileContent, Error>;
    async fn delete(&self, id: &str) -> Result<(), Error>;
}

#[derive(Clone)]
pub struct FilesApi {
    provider: String,
    client: Option<Arc<dyn FilesClient>>,
}
impl FilesApi {
    pub fn new(provider: &dyn Provider) -> Self {
        provider.files()
    }
    pub fn with_client(client: impl FilesClient) -> Self {
        Self {
            provider: client.provider().to_owned(),
            client: Some(Arc::new(client)),
        }
    }
    pub fn unsupported(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            client: None,
        }
    }
    pub fn provider(&self) -> &str {
        &self.provider
    }
    pub fn capabilities(&self) -> FileCapabilities {
        self.client
            .as_ref()
            .map(|c| c.capabilities())
            .unwrap_or_default()
    }
    fn require(&self, operation: &str, available: bool) -> Result<&dyn FilesClient, Error> {
        self.client.as_deref().filter(|_| available).ok_or_else(|| {
            Error::Provider(format!(
                "{}: file {operation} is unsupported",
                self.provider
            ))
        })
    }
    pub async fn upload(&self, upload: FileUpload) -> Result<UploadedFile, Error> {
        let client = self.require("upload", self.capabilities().upload)?;
        if upload.filename.trim().is_empty()
            || upload.filename.contains(['/', '\\', '\0', '\n', '\r'])
        {
            return Err(Error::Config(
                "expected a file name without path components".into(),
            ));
        }
        client.upload(upload).await
    }
    pub async fn list(&self) -> Result<Vec<UploadedFile>, Error> {
        self.require("list", self.capabilities().list)?.list().await
    }
    pub async fn read(&self, id: &str) -> Result<FileContent, Error> {
        self.require("read", self.capabilities().read != FileRead::Unsupported)?
            .read(id)
            .await
    }
    pub async fn delete(&self, id: &str) -> Result<(), Error> {
        self.require("delete", self.capabilities().delete)?
            .delete(id)
            .await
    }
}
