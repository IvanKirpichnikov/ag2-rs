//! AG2 keeps message text and binary files in separate fields. Store the
//! interleaving in ordinary message metadata so a Python round trip keeps it.
//! Neither text nor base64 payloads are duplicated in the layout.
use super::*;
use serde_json::Map;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Slot {
    Text(Map<String, Value>),
    File {
        size: usize,
        kind: BinaryType,
        metadata: Map<String, Value>,
        vendor_metadata: Map<String, Value>,
    },
    Inline(Input),
}

impl ModelResponse {
    /// Reject output that could not be decoded after a history round trip.
    /// Check the original bytes and references without re-encoding large files.
    pub(crate) fn validate_output(&self) -> Result<(), Error> {
        if !self.parts.is_empty() && self.content != Self::text_of(&self.parts) {
            return Err(Error::Provider(
                "model text disagrees with output parts".into(),
            ));
        }
        let mut ids = std::collections::HashSet::new();
        for action in &self.builtin_results {
            if action.id.trim().is_empty()
                || action.name.trim().is_empty()
                || !ids.insert(&action.id)
            {
                return Err(Error::Provider(
                    "missing or duplicate hosted action identity".into(),
                ));
            }
        }
        let hosted = self
            .builtin_results
            .iter()
            .flat_map(|action| &action.result.parts);
        for input in self.parts.iter().chain(hosted) {
            let valid = match &input.part {
                Part::Binary(b) => !b.data.is_empty() && !b.media_type.trim().is_empty(),
                Part::Text { .. } => true,
                part => valid_inline(part),
            };
            if !valid {
                return Err(Error::Provider("incomplete model output part".into()));
            }
        }
        Ok(())
    }
}

fn valid_inline(part: &Part) -> bool {
    match part {
        Part::Url { url, .. } => !url.trim().is_empty(),
        Part::FileId { file_id, .. } => !file_id.trim().is_empty(),
        Part::Data { .. } => true,
        _ => false,
    }
}

pub(super) fn encode(response: &ModelResponse) -> (Value, Value) {
    if response.parts.is_empty()
        || matches!(response.parts.as_slice(),
        [Input {part:Part::Text {content},metadata}] if metadata.is_empty() && *content==response.content)
    {
        let message = if response.content.is_empty() && !response.tool_calls.is_empty() {
            Value::Null
        } else {
            json!({"__event__":"ag2.events.types.ModelMessage","metadata":{},"created_at":now(),"content":response.content})
        };
        return (message, json!([]));
    }
    let mut files = vec![];
    let mut text = vec![];
    let mut layout = vec![];
    for input in &response.parts {
        layout.push(match &input.part {
            Part::Text { content } => {
                text.push(content);
                Slot::Text(input.metadata.clone())
            }
            Part::Binary(b) => {
                let mut meta = input.metadata.clone();
                meta.insert("media_type".into(), json!(b.media_type));
                files.push(
                    json!({"__dataclass__":"ag2.events.types.BinaryResult","data":{
                        "data":{"__bytes__":b.base64()}, "metadata":escape(&Value::Object(meta))
                    }}),
                );
                Slot::File {
                    size: b.data.len(),
                    kind: b.kind,
                    metadata: input.metadata.clone(),
                    vendor_metadata: b.vendor_metadata.clone(),
                }
            }
            _ => Slot::Inline(input.clone()),
        });
    }
    let message = json!({"__event__":"ag2.events.types.MultipartModelMessage",
        "parts":text,"metadata":{"ag2_rs_parts":escape(&json!(layout))},"created_at":now()});
    (message, Value::Array(files))
}

fn incomplete() -> Error {
    Error::Config("incomplete or inconsistent model output parts".into())
}

fn file(value: &Value) -> Result<Input, Error> {
    if value["__dataclass__"] != "ag2.events.types.BinaryResult" {
        return Err(Error::UnsupportedEvent(value["__dataclass__"].to_string()));
    }
    let data = &value["data"];
    let meta = metadata(data, "metadata")?;
    let mime = meta
        .get("media_type")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream");
    let mut input =
        Input::from_base64(mime, field(&data["data"], "__bytes__")?).map_err(|_| incomplete())?;
    input.metadata = meta;
    Ok(input)
}

/// Parse the message once for replay and sizing. File payloads stay encoded
/// until a caller actually needs to reconstruct the model output.
struct Layout<'a> {
    texts: Vec<&'a str>,
    files: &'a [Value],
    fields: Map<String, Value>,
    slots: Option<Vec<Slot>>,
}
impl<'a> Layout<'a> {
    fn parse(value: &'a Value) -> Result<Self, Error> {
        let message = &value["message"];
        let mut fields = metadata(message, "metadata")?;
        let texts = if message.is_null() {
            Vec::new()
        } else {
            match field(message, "__event__")? {
                "ag2.events.types.ModelMessage" => vec![field(message, "content")?],
                "ag2.events.types.MultipartModelMessage" => message["parts"]
                    .as_array()
                    .ok_or_else(incomplete)?
                    .iter()
                    .map(|s| s.as_str().ok_or_else(incomplete))
                    .collect::<Result<_, _>>()?,
                kind => return Err(Error::UnsupportedEvent(kind.into())),
            }
        };
        let files = match value.get("files") {
            Some(v) => v.as_array().ok_or_else(incomplete)?.as_slice(),
            None => &[],
        };
        let slots = fields
            .remove("ag2_rs_parts")
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| incomplete())?;
        Ok(Self {
            texts,
            files,
            fields,
            slots,
        })
    }
}

pub(crate) fn output_cost(
    value: &Value,
    scale: std::num::NonZeroUsize,
    inline: impl Fn(Input) -> usize,
) -> Result<usize, Error> {
    let layout = Layout::parse(value)?;
    // AG2's MultipartModelMessage.content joins text without separators
    // before applying integer division. Every response file costs 1000.
    let chars = layout
        .texts
        .iter()
        .map(|t| t.chars().count())
        .fold(0usize, usize::saturating_add);
    let base = (chars / scale).saturating_add(layout.files.len().saturating_mul(1000));
    Ok(layout
        .slots
        .into_iter()
        .flatten()
        .filter_map(|s| match s {
            Slot::Inline(part) => Some(inline(part)),
            _ => None,
        })
        .fold(base, usize::saturating_add))
}

pub(super) fn decode(value: &Value) -> Result<Vec<Input>, Error> {
    let Layout {
        texts,
        files,
        fields,
        slots,
    } = Layout::parse(value)?;
    let mut texts = texts.into_iter();
    let mut files = files.iter().map(file);
    let Some(layout) = slots else {
        // Python does not store interleaving. Preserve each list in source order.
        let mut parts = texts
            .map(|text| {
                let mut input = Input::text(text);
                input.metadata.clone_from(&fields);
                input
            })
            .collect::<Vec<_>>();
        for file in files {
            parts.push(file?);
        }
        return Ok(parts);
    };
    let mut parts = Vec::with_capacity(layout.len());
    for slot in layout {
        parts.push(match slot {
            Slot::Text(metadata) => {
                let mut input = Input::text(texts.next().ok_or_else(incomplete)?);
                input.metadata = metadata;
                input
            }
            Slot::File {
                size,
                kind,
                metadata,
                vendor_metadata,
            } => {
                let mut input = files.next().ok_or_else(incomplete)??;
                let Part::Binary(b) = &mut input.part else {
                    return Err(incomplete());
                };
                if b.data.len() != size {
                    return Err(incomplete());
                }
                b.kind = kind;
                b.vendor_metadata = vendor_metadata;
                input.metadata = metadata;
                input
            }
            Slot::Inline(input) => {
                if !valid_inline(&input.part) {
                    return Err(incomplete());
                }
                input
            }
        });
    }
    if texts.next().is_some() || files.next().is_some() {
        return Err(incomplete());
    }
    Ok(parts)
}
