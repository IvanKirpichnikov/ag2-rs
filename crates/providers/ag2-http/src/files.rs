//! HTTP implementations for AG2's six remote file services.
use crate::Settings;
use ag2_core::{
    Error, FileCapabilities, FileContent, FileRead, FileUpload, FilesApi, FilesClient, UploadedFile,
};
use async_trait::async_trait;
use reqwest::{Method, RequestBuilder, Response, Url, header::CONTENT_TYPE, multipart};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
mod gemini;
mod paging;

/// Each provider opts in explicitly, independent of chat transport compatibility.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    OpenAI,
    Anthropic,
    Gemini,
    Mistral,
    Xai,
    Zai,
}
impl Protocol {
    pub fn files(self, config: &Settings) -> FilesApi {
        FilesApi::with_client(HttpFiles {
            config: config.clone(),
            protocol: self,
        })
    }
}
struct HttpFiles {
    config: Settings,
    protocol: Protocol,
}

fn field<'a>(object: &'a Value, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|k| object[*k].as_str().filter(|s| !s.is_empty()))
}
fn timestamp(raw: &Value) -> Result<Option<f64>, Error> {
    if raw.is_null() {
        return Ok(None);
    }
    raw.as_f64()
        .or_else(|| {
            let s = raw.as_str()?;
            s.parse::<f64>().ok().or_else(|| {
                OffsetDateTime::parse(s, &Rfc3339)
                    .ok()
                    .map(|t| t.unix_timestamp_nanos() as f64 / 1e9)
            })
        })
        .filter(|v| v.is_finite())
        .map(Some)
        .ok_or_else(|| Error::Provider("invalid file timestamp".into()))
}

impl HttpFiles {
    fn endpoint(&self) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if self.protocol == Protocol::Anthropic && !base.ends_with("/v1") {
            format!("{base}/v1/files")
        } else {
            format!("{base}/files")
        }
    }

    fn item(&self, id: &str) -> Result<String, Error> {
        let key = if self.protocol == Protocol::Gemini {
            id.strip_prefix("files/")
                .ok_or_else(|| Error::Config("expected a Gemini files/ resource name".into()))?
        } else {
            id
        };
        // One opaque segment. Avoid any reinterpretation as a path or query.
        if key.is_empty()
            || matches!(key, "." | "..")
            || !key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.~".contains(&c))
        {
            return Err(Error::Config("invalid provider file ID".into()));
        }
        Ok(format!("{}/{key}", self.endpoint()))
    }

    fn request(&self, method: Method, url: &str) -> Result<RequestBuilder, Error> {
        let cfg = &self.config;
        let client = cfg
            .client
            .as_ref()
            .ok_or_else(|| cfg.error("cannot initialize HTTP client"))?;
        let mut builder = client.request(method, url);
        if let Some(timeout) = cfg.timeout {
            builder = builder.timeout(timeout);
        }
        Ok(match self.protocol {
            Protocol::Anthropic => builder
                .header("anthropic-version", "2023-06-01")
                .header("anthropic-beta", "files-api-2025-04-14")
                .header("x-api-key", cfg.key_header(&["ANTHROPIC_API_KEY"])?),
            Protocol::Gemini => builder.header(
                "x-goog-api-key",
                cfg.key_header(&["GEMINI_API_KEY", "GOOGLE_API_KEY"])?,
            ),
            Protocol::OpenAI => builder.bearer_auth(cfg.require_key(&["OPENAI_API_KEY"])?),
            Protocol::Mistral => builder.bearer_auth(cfg.require_key(&["MISTRAL_API_KEY"])?),
            Protocol::Xai => builder.bearer_auth(cfg.require_key(&["XAI_API_KEY"])?),
            Protocol::Zai => builder.bearer_auth(cfg.require_key(&["ZAI_API_KEY"])?),
        })
    }

    async fn json(&self, request: RequestBuilder) -> Result<Value, Error> {
        self.config
            .execute(request)
            .await?
            .json()
            .await
            .map_err(|_| self.config.error("invalid file response"))
    }

    fn metadata(&self, file: &Value) -> Result<UploadedFile, Error> {
        let gemini = self.protocol == Protocol::Gemini;
        let id = file[if gemini { "name" } else { "id" }]
            .as_str()
            .ok_or_else(|| self.config.error("file response missing ID"))?;
        self.item(id)
            .map_err(|_| self.config.error("invalid file ID in response"))?;
        let purpose = field(file, &["purpose"]);
        let size = ["bytes", "size_bytes", "sizeBytes", "size"]
            .iter()
            .find_map(|k| {
                let v = &file[*k];
                v.as_u64().or_else(|| v.as_str()?.parse().ok())
            });
        let expired = file["status"] == "expired" || file["state"] == "EXPIRED";
        Ok(UploadedFile {
            provider: self.provider().to_owned(),
            file_id: id.to_owned(),
            filename: field(file, &["filename", "displayName", "display_name"]).map(str::to_owned),
            purpose: purpose.map(str::to_owned),
            bytes_count: size,
            media_type: field(file, &["mimeType", "mime_type", "mimetype", "media_type"])
                .map(str::to_owned),
            created_at: timestamp(&file[if gemini { "createTime" } else { "created_at" }])?,
            expires_at: if expired {
                Some(0.)
            } else {
                timestamp(
                    &file[if gemini {
                        "expirationTime"
                    } else {
                        "expires_at"
                    }],
                )?
            },
            referenceable: self.referenceable(purpose),
            state: field(file, &["state", "status"]).map(str::to_owned),
        })
    }

    fn referenceable(&self, purpose: Option<&str>) -> bool {
        self.protocol != Protocol::Zai
            && (self.protocol != Protocol::Mistral || purpose == Some("ocr"))
    }

    async fn multipart(
        &self,
        data: Vec<u8>,
        name: &str,
        media: &str,
        purpose: Option<&str>,
        knowledge_id: Option<String>,
    ) -> Result<Value, Error> {
        let part = multipart::Part::bytes(data)
            .file_name(name.to_owned())
            .mime_str(media)
            .map_err(|_| Error::Config("invalid media type".into()))?;
        let mut form = multipart::Form::new();
        if let Some(purpose) = purpose
            && self.protocol != Protocol::Anthropic
        {
            form = form.text("purpose", purpose.to_owned());
        }
        if let Some(id) = knowledge_id {
            form = form.text("knowledge_id", id);
        }
        let request = self
            .request(Method::POST, &self.endpoint())?
            .multipart(form.part("file", part));
        self.json(request).await
    }

    async fn content(
        &self,
        response: Response,
        metadata: Option<UploadedFile>,
    ) -> Result<FileContent, Error> {
        let header = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.split(';').next())
            .map(|s| s.trim().to_owned());
        let media_type = metadata
            .as_ref()
            .and_then(|f| f.media_type.clone())
            .or(header);
        let data = response
            .bytes()
            .await
            .map_err(|_| self.config.error("incomplete file content"))?
            .to_vec();
        Ok(FileContent {
            name: metadata.and_then(|m| m.filename),
            data,
            media_type,
        })
    }
}

#[async_trait]
impl FilesClient for HttpFiles {
    fn provider(&self) -> &str {
        match self.protocol {
            Protocol::OpenAI => "openai",
            Protocol::Anthropic => "anthropic",
            Protocol::Gemini => "gemini",
            Protocol::Mistral => "mistral",
            Protocol::Xai => "xai",
            Protocol::Zai => "zai",
        }
    }
    fn capabilities(&self) -> FileCapabilities {
        FileCapabilities {
            upload: true,
            list: true,
            delete: true,
            reference: self.protocol != Protocol::Zai,
            read: match self.protocol {
                Protocol::Gemini | Protocol::Anthropic => FileRead::GeneratedOnly,
                Protocol::Zai => FileRead::BatchOnly,
                _ => FileRead::Content,
            },
        }
    }

    async fn upload(&self, upload: FileUpload) -> Result<UploadedFile, Error> {
        let FileUpload {
            filename,
            data,
            media_type,
            purpose,
            knowledge_id,
        } = upload;
        let media = media_type.unwrap_or_else(|| {
            mime_guess::from_path(&filename)
                .first_or_octet_stream()
                .to_string()
        });
        let purpose = purpose.or_else(|| match self.protocol {
            Protocol::OpenAI | Protocol::Xai => Some("assistants".into()),
            Protocol::Zai => Some("batch".into()),
            Protocol::Mistral => Some("ocr".into()),
            _ => None,
        });
        let retrieval = self.protocol == Protocol::Zai && purpose.as_deref() == Some("retrieval");
        if retrieval
            && knowledge_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
        {
            return Err(Error::Config("Z.ai retrieval requires knowledge_id".into()));
        }
        if !retrieval && knowledge_id.is_some() {
            return Err(Error::Config(
                "knowledge_id is only valid for Z.ai retrieval".into(),
            ));
        }
        let size = data.len();
        let response = if self.protocol == Protocol::Gemini {
            self.google_upload(data, &filename, &media).await?
        } else {
            self.multipart(data, &filename, &media, purpose.as_deref(), knowledge_id)
                .await?
        };
        let mut file = self.metadata(&response)?;
        file.filename.get_or_insert(filename);
        file.media_type.get_or_insert(media);
        file.bytes_count.get_or_insert(size as u64);
        file.purpose = file.purpose.or(purpose);
        file.referenceable = self.referenceable(file.purpose.as_deref());
        Ok(file)
    }

    async fn list(&self) -> Result<Vec<UploadedFile>, Error> {
        self.pages().await
    }

    async fn read(&self, id: &str) -> Result<FileContent, Error> {
        let item = self.item(id)?;
        let mut content = format!("{item}/content");
        let metadata = if self.protocol == Protocol::Zai {
            None
        } else {
            let value = self.json(self.request(Method::GET, &item)?).await?;
            let metadata = self.metadata(&value)?;
            if metadata.file_id != id {
                return Err(self.config.error("file metadata ID mismatch"));
            }
            if metadata.is_expired() {
                return Err(self.config.error("file reference expired"));
            }
            if self.protocol == Protocol::Gemini {
                let uri = field(&value, &["downloadUri", "download_uri"]).ok_or_else(|| {
                    self.config
                        .error("download unavailable for user uploads without downloadUri")
                })?;
                content = self.google_url(uri)?.to_string();
            }
            if self.protocol == Protocol::Anthropic && value["downloadable"] == false {
                return Err(self.config.error("this file is not downloadable"));
            }
            Some(metadata)
        };
        let response = self
            .config
            .execute(self.request(Method::GET, &content)?)
            .await?;
        self.content(response, metadata).await
    }

    async fn delete(&self, id: &str) -> Result<(), Error> {
        let response = self
            .config
            .execute(self.request(Method::DELETE, &self.item(id)?)?)
            .await?;
        let data = response
            .bytes()
            .await
            .map_err(|_| self.config.error("incomplete delete response"))?;
        if !data.is_empty() {
            let reply: Value = serde_json::from_slice(&data)
                .map_err(|_| self.config.error("invalid delete response"))?;
            if reply["deleted"] == false || reply["id"].as_str().is_some_and(|got| got != id) {
                return Err(self.config.error("file deletion not confirmed"));
            }
        }
        Ok(())
    }
}
