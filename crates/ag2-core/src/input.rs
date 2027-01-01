//! Typed inputs shared by requests, tool results and provider adapters.
use crate::{Error, Message, Role};
use base64::{Engine, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BinaryType {
    Image,
    Audio,
    Video,
    Document,
    Binary,
}

impl BinaryType {
    pub fn from_media_type(media_type: &str) -> Self {
        match media_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            mime if mime.starts_with("image/") => Self::Image,
            mime if mime.starts_with("audio/") => Self::Audio,
            mime if mime.starts_with("video/") => Self::Video,
            mime if mime.starts_with("text/") || mime == "application/pdf" => Self::Document,
            _ => Self::Binary,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BinaryInput {
    pub kind: BinaryType,
    pub media_type: String,
    #[serde(with = "base64_bytes")]
    #[schemars(with = "String")]
    pub data: Vec<u8>,
    #[serde(default)]
    pub vendor_metadata: Map<String, Value>,
}
impl BinaryInput {
    pub fn base64(&self) -> String {
        STANDARD.encode(&self.data)
    }
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.base64())
    }
    pub fn filename(&self) -> String {
        if let Some(name) = self
            .vendor_metadata
            .get("filename")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        {
            return name.to_owned();
        }
        let suffix = self
            .media_type
            .rsplit('/')
            .next()
            .and_then(|mime| mime.split('+').next())
            .filter(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
            })
            .unwrap_or("bin");
        format!("file.{suffix}")
    }
}
mod base64_bytes {
    use super::*;
    pub fn serialize<S: serde::Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        STANDARD.decode(encoded).map_err(serde::de::Error::custom)
    }
}

/// Each attachment is either inline data, a URL passed through to the
/// provider, or a reference to a file already uploaded to that provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text {
        content: String,
    },
    Data {
        data: Value,
    },
    Binary(BinaryInput),
    Url {
        kind: BinaryType,
        url: String,
    },
    FileId {
        file_id: String,
        filename: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Input {
    #[serde(flatten)]
    pub part: Part,
    #[serde(default)]
    pub metadata: Map<String, Value>,
}
impl Input {
    pub fn new(part: Part) -> Self {
        Self {
            part,
            metadata: Map::new(),
        }
    }
    pub fn text(content: impl Into<String>) -> Self {
        Self::new(Part::Text {
            content: content.into(),
        })
    }
    pub fn data(data: impl Into<Value>) -> Self {
        Self::new(Part::Data { data: data.into() })
    }
    pub fn binary(
        kind: BinaryType,
        data: impl Into<Vec<u8>>,
        media_type: impl Into<String>,
    ) -> Self {
        Self::new(Part::Binary(BinaryInput {
            kind,
            data: data.into(),
            media_type: media_type.into(),
            vendor_metadata: Map::new(),
        }))
    }
    /// Decode one complete inline provider part. Invalid or incomplete
    /// base64 is an error. Never echo the original payload in the diagnostic.
    pub fn from_base64(media_type: &str, data: &str) -> Result<Self, Error> {
        if media_type.trim().is_empty() || data.is_empty() {
            return Err(Error::Provider("incomplete media part".into()));
        }
        let bytes = STANDARD
            .decode(data)
            .map_err(|_| Error::Provider("invalid or truncated base64 media part".into()))?;
        Ok(Self::binary(
            BinaryType::from_media_type(media_type),
            bytes,
            media_type,
        ))
    }
    pub fn media_type(&self) -> Option<&str> {
        match &self.part {
            Part::Binary(b) => Some(&b.media_type),
            _ => self.metadata.get("media_type").and_then(Value::as_str),
        }
    }
    pub fn image(data: impl Into<Vec<u8>>, media_type: impl Into<String>) -> Self {
        Self::binary(BinaryType::Image, data, media_type)
    }
    pub fn audio(data: impl Into<Vec<u8>>, media_type: impl Into<String>) -> Self {
        Self::binary(BinaryType::Audio, data, media_type)
    }
    pub fn video(data: impl Into<Vec<u8>>, media_type: impl Into<String>) -> Self {
        Self::binary(BinaryType::Video, data, media_type)
    }
    pub fn document(data: impl Into<Vec<u8>>, media_type: impl Into<String>) -> Self {
        Self::binary(BinaryType::Document, data, media_type)
    }
    pub fn url(kind: BinaryType, url: impl Into<String>) -> Self {
        Self::new(Part::Url {
            kind,
            url: url.into(),
        })
    }
    pub fn image_url(url: impl Into<String>) -> Self {
        Self::url(BinaryType::Image, url)
    }
    pub fn file_id(file_id: impl Into<String>, filename: Option<String>) -> Self {
        Self::new(Part::FileId {
            file_id: file_id.into(),
            filename,
        })
    }
    /// Plain content for providers with a text-only field. Never flattens
    /// binary data into the text prompt or dereferences a URL.
    pub fn as_text(&self) -> Option<std::borrow::Cow<'_, str>> {
        match &self.part {
            Part::Text { content } => Some(content.as_str().into()),
            Part::Data { data } => Some(data.to_string().into()),
            _ => None,
        }
    }
    pub fn unsupported(&self, provider: &str) -> Error {
        let kind = match self.part {
            Part::Text { .. } => "text",
            Part::Data { .. } => "JSON",
            Part::Binary(_) => "inline media",
            Part::Url { .. } => "URL",
            Part::FileId { .. } => "file reference",
        };
        Error::Config(format!("{provider} does not support this {kind} input"))
    }
}
impl From<String> for Input {
    fn from(value: String) -> Self {
        Self::text(value)
    }
}
impl From<&str> for Input {
    fn from(value: &str) -> Self {
        Self::text(value)
    }
}
impl From<Value> for Input {
    fn from(value: Value) -> Self {
        match value {
            Value::String(s) => Self::text(s),
            other => Self::data(other),
        }
    }
}

/// One user message. A single string and an ordered array of inputs both
/// convert to a Prompt, so text-only callers need no extra wrapping.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Prompt(pub Vec<Input>);
impl From<Input> for Prompt {
    fn from(part: Input) -> Self {
        Self(vec![part])
    }
}
impl From<String> for Prompt {
    fn from(text: String) -> Self {
        Self(vec![Input::text(text)])
    }
}
impl From<&str> for Prompt {
    fn from(text: &str) -> Self {
        Self(vec![Input::text(text)])
    }
}
impl From<&String> for Prompt {
    fn from(text: &String) -> Self {
        Self::from(text.as_str())
    }
}
impl From<Value> for Prompt {
    fn from(value: Value) -> Self {
        Self::from(Input::from(value))
    }
}
impl From<Vec<Input>> for Prompt {
    fn from(parts: Vec<Input>) -> Self {
        Self(parts)
    }
}
impl<const N: usize> From<[Input; N]> for Prompt {
    fn from(parts: [Input; N]) -> Self {
        Self(parts.into())
    }
}

impl Message {
    pub fn from_parts(role: Role, parts: Vec<Input>) -> Self {
        if let [
            Input {
                part: Part::Text { content },
                metadata,
            },
        ] = parts.as_slice()
            && metadata.is_empty()
        {
            return Self::new(role, content);
        }
        let text = parts
            .iter()
            .filter_map(Input::as_text)
            .collect::<Vec<_>>()
            .join("\n");
        Self {
            parts,
            ..Self::new(role, text)
        }
    }
}

/// Returning a final tool result ends the turn without another model call.
/// Final results must contain exactly one text or JSON part.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolResult {
    pub parts: Vec<Input>,
    #[serde(default, rename = "final")]
    pub final_answer: bool,
    #[serde(default)]
    pub metadata: Map<String, Value>,
}
impl ToolResult {
    pub fn new(parts: impl Into<Prompt>) -> Self {
        Self {
            parts: parts.into().0,
            final_answer: false,
            metadata: Map::new(),
        }
    }
    pub fn finish(value: impl Into<Value>) -> Self {
        Self {
            final_answer: true,
            ..Self::new(value.into())
        }
    }
    pub(crate) fn final_body(&self) -> Result<Option<String>, Error> {
        if !self.final_answer {
            return Ok(None);
        }
        if let [part] = self.parts.as_slice()
            && let Some(text) = part.as_text()
        {
            return Ok(Some(text.into_owned()));
        }
        Err(Error::Config(
            "a final tool result needs exactly one text or data part".into(),
        ))
    }
}
impl From<Value> for ToolResult {
    fn from(value: Value) -> Self {
        Self::new(value)
    }
}
impl From<Input> for ToolResult {
    fn from(input: Input) -> Self {
        Self::new(input)
    }
}
