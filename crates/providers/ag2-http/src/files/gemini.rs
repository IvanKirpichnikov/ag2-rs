use super::{HttpFiles, Method, Url, Value};
use ag2_core::Error;
use serde_json::json;

impl HttpFiles {
    /// Never send an API key or user bytes to a different authority provided
    /// by upload headers or metadata. Redirects are off on the default client.
    pub(super) fn google_url(&self, raw: &str) -> Result<Url, Error> {
        let invalid = || self.config.error("untrusted Gemini file URL");
        let base = Url::parse(&self.config.base_url).map_err(|_| invalid())?;
        let url = Url::parse(raw).map_err(|_| invalid())?;
        if !matches!(url.scheme(), "http" | "https")
            || base.origin() != url.origin()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        Ok(url)
    }

    pub(super) async fn google_upload(
        &self,
        data: Vec<u8>,
        name: &str,
        media: &str,
    ) -> Result<Value, Error> {
        let mut start = self.google_url(&self.endpoint())?;
        let prefix = start.path().strip_suffix("/files").unwrap_or("");
        let path = match prefix.rsplit_once('/') {
            Some((parent, version))
                if version.starts_with('v')
                    && version.as_bytes().get(1).is_some_and(u8::is_ascii_digit) =>
            {
                format!("{parent}/upload/{version}/files")
            }
            _ => format!("{prefix}/upload/files"),
        };
        start.set_path(&path);
        let request = self
            .request(Method::POST, start.as_str())?
            .header("x-goog-upload-protocol", "resumable")
            .header("x-goog-upload-command", "start")
            .header("x-goog-upload-header-content-length", data.len())
            .header("x-goog-upload-header-content-type", media)
            .json(&json!({"file":{"displayName":name}}));
        let response = self.config.execute(request).await?;
        let link = response
            .headers()
            .get("x-goog-upload-url")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| self.config.error("missing resumable upload URL"))?;
        let target = self.google_url(link)?;
        let upload = self
            .request(Method::POST, target.as_str())?
            .header("x-goog-upload-offset", "0")
            .header("x-goog-upload-command", "upload, finalize")
            .header("content-type", media)
            .body(data);
        let mut value = self.json(upload).await?;
        value
            .get_mut("file")
            .map(Value::take)
            .ok_or_else(|| self.config.error("missing file in Gemini upload response"))
    }
}
