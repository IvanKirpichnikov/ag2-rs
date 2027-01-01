use crate::Settings;
use ag2_core::{Error, Input, Part};
use serde_json::{Map, Value, json};

/// Keep signed URLs as opaque references. Never perform a second request.
pub(super) fn image(source: &Value, config: &Settings) -> Result<Input, Error> {
    let bad = || config.error("incomplete image part");
    let url = source
        .as_str()
        .or_else(|| source["url"].as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(bad)?;
    let mut input = if let Some(inline) = url.strip_prefix("data:") {
        let (mime, data) = inline.split_once(";base64,").ok_or_else(bad)?;
        if !mime.starts_with("image/") {
            return Err(bad());
        }
        Input::from_base64(mime, data)?
    } else {
        let mut input = Input::image_url(url);
        let suffix = url
            .split(['?', '#'])
            .next()
            .and_then(|path| path.rsplit_once('.'))
            .map(|(_, ext)| ext.to_ascii_lowercase());
        let mime = source["mime_type"]
            .as_str()
            .or_else(|| source["media_type"].as_str())
            .or(match suffix.as_deref() {
                Some("jpeg" | "jpg") => Some("image/jpeg"),
                Some("png") => Some("image/png"),
                Some("webp") => Some("image/webp"),
                Some("gif") => Some("image/gif"),
                _ => None,
            });
        if let Some(mime) = mime {
            input.metadata.insert("media_type".into(), json!(mime));
        }
        input
    };
    for (key, value) in source.as_object().into_iter().flatten() {
        if key != "url" {
            input.metadata.insert(key.clone(), value.clone());
        }
    }
    Ok(input)
}

#[derive(Default)]
pub(super) struct Audio {
    chunks: Vec<String>,
    transcript: String,
    metadata: Map<String, Value>,
}
impl Audio {
    pub fn push(&mut self, raw: &Value, config: &Settings) -> Result<(), Error> {
        for (k, v) in raw
            .as_object()
            .ok_or_else(|| config.error("invalid audio part"))?
        {
            match k.as_str() {
                "data" => self.chunks.push(
                    v.as_str()
                        .ok_or_else(|| config.error("invalid audio data"))?
                        .into(),
                ),
                "transcript" => self.transcript.push_str(v.as_str().unwrap_or_default()),
                "id" if self.metadata.get(k).is_some_and(|id| id != v) => {
                    return Err(config.error("conflicting audio id"));
                }
                _ => {
                    self.metadata.insert(k.clone(), v.clone());
                }
            }
        }
        Ok(())
    }
    pub fn finish(self, config: &Settings) -> Result<Input, Error> {
        let format = self
            .metadata
            .get("format")
            .and_then(Value::as_str)
            .or_else(|| config.extra_body["audio"]["format"].as_str())
            .unwrap_or("pcm16");
        let mime = match format {
            "mp3" => "audio/mpeg",
            "wav" => "audio/wav",
            "pcm16" => "audio/pcm",
            "opus" => "audio/opus",
            "aac" => "audio/aac",
            "flac" => "audio/flac",
            _ => return Err(config.error("unsupported audio format")),
        };
        // Fragments may end between base64 characters, or each may be padded.
        let mut bytes = Vec::new();
        let mut fragment = String::new();
        let len = self.chunks.len();
        for (n, chunk) in self.chunks.into_iter().enumerate() {
            fragment.push_str(&chunk);
            if n + 1 == len || (fragment.ends_with('=') && fragment.len().is_multiple_of(4)) {
                let input = Input::from_base64(mime, &fragment)?;
                let Part::Binary(b) = input.part else {
                    unreachable!()
                };
                bytes.extend(b.data);
                fragment.clear();
            }
        }
        if bytes.is_empty() {
            return Err(config.error("incomplete audio part"));
        }
        let mut part = Input::audio(bytes, mime);
        part.metadata = self.metadata;
        if !self.transcript.is_empty() {
            part.metadata
                .insert("transcript".into(), json!(self.transcript));
        }
        Ok(part)
    }
}
