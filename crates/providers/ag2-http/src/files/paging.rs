use super::{HttpFiles, Method, Protocol, field};
use ag2_core::{Error, UploadedFile};
use std::collections::HashSet;

impl HttpFiles {
    pub(super) async fn pages(&self) -> Result<Vec<UploadedFile>, Error> {
        if self.protocol == Protocol::Zai {
            // The unfiltered endpoint omits files. Retrieval also requires a
            // knowledge base ID. As in AG2, tolerate a single unavailable purpose.
            let mut first_error = None;
            let mut any = false;
            let mut all = vec![];
            for purpose in ["batch", "fine-tune", "voice-clone-input"] {
                match self.collect(Some(purpose)).await {
                    Ok(files) => {
                        any = true;
                        all.extend(files);
                    }
                    Err(e) => {
                        first_error.get_or_insert(e);
                    }
                }
            }
            if !any && let Some(error) = first_error {
                return Err(error);
            }
            return Ok(all);
        }
        self.collect(None).await
    }

    async fn collect(&self, purpose: Option<&str>) -> Result<Vec<UploadedFile>, Error> {
        let mut all = vec![];
        let mut seen = HashSet::new();
        let mut cursor: Option<(&str, String)> = None;
        let mut page = 0usize;
        loop {
            let mut req = self.request(Method::GET, &self.endpoint())?;
            if self.protocol == Protocol::Mistral {
                req = req.query(&[("page", page), ("page_size", 100)]);
            }
            if let Some(p) = purpose {
                req = req.query(&[("purpose", p)]);
            }
            if let Some((key, value)) = &cursor {
                req = req.query(&[(key, value)]);
            }
            let response = self.json(req).await?;
            let key = if self.protocol == Protocol::Gemini {
                "files"
            } else {
                "data"
            };
            let entries = match response.get(key) {
                Some(serde_json::Value::Array(entries)) => entries.as_slice(),
                None if self.protocol == Protocol::Gemini
                    && response.is_object()
                    && response.get("error").is_none() =>
                {
                    &[]
                }
                _ => return Err(self.config.error("invalid file listing")),
            };
            for entry in entries {
                let mut file = self.metadata(entry)?;
                if file.purpose.is_none() {
                    file.purpose = purpose.map(str::to_owned);
                }
                all.push(file);
            }
            // Stop even on an endpoint ignoring cursors. A repeated first
            // resource is also a stalled page on numeric pagination.
            if let Some(head) = entries.first() {
                let id = field(head, &["id", "name"]).unwrap_or_default();
                if !seen.insert(id.to_owned()) {
                    return Err(self.config.error("repeated files page"));
                }
            }
            let more = response["has_more"] == true;
            let next = match self.protocol {
                Protocol::Mistral if entries.len() >= 100 => {
                    page += 1;
                    continue;
                }
                Protocol::Gemini => {
                    field(&response, &["nextPageToken"]).map(|token| ("pageToken", token))
                }
                Protocol::Xai => {
                    field(&response, &["pagination_token"]).map(|token| ("pagination_token", token))
                }
                Protocol::Anthropic if more => {
                    field(&response, &["last_id"]).map(|id| ("after_id", id))
                }
                Protocol::OpenAI if more => field(&response, &["last_id"]).map(|id| ("after", id)),
                _ => None,
            };
            match next {
                Some((key, value)) if !entries.is_empty() => cursor = Some((key, value.to_owned())),
                Some(_) => return Err(self.config.error("empty files page with cursor")),
                None if more => return Err(self.config.error("missing files cursor")),
                None => return Ok(all),
            }
        }
    }
}
