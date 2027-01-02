//! Decisions reads a flat stream of typed blocks with no roles.
use super::PROVIDER;
use ag2_core::{BinaryType as Kind, Error, Input, Message, Part, Role};
use serde_json::{Value, json};

pub(super) fn convert(messages: Vec<Message>) -> Result<(String, Vec<Value>), Error> {
    let mut system = vec![];
    let mut input = vec![];
    for message in messages {
        match message.role {
            Role::System => {
                if !message.content.is_empty() {
                    system.push(message.content);
                }
            }
            Role::Assistant => {
                if !message.content.is_empty() {
                    text(&mut input, &format!("[Assistant]\n{}", message.content));
                }
            }
            Role::User | Role::Tool => {
                if message.role == Role::Tool {
                    text(&mut input, "[Tool result]");
                }
                if message.parts.is_empty() {
                    text(&mut input, &message.content);
                } else {
                    for part in message.parts {
                        if let Some(value) = part.as_text() {
                            text(&mut input, &value);
                        } else {
                            input.push(media(&part)?);
                        }
                    }
                }
            }
        }
    }
    if input.is_empty() {
        return Err(Error::Config(
            "Gemini Decisions requires non-empty input".into(),
        ));
    }
    Ok((system.join("\n"), input))
}

fn text(input: &mut Vec<Value>, value: &str) {
    if value.trim().is_empty() {
        return;
    }
    // The API concatenates adjacent text without a separator.
    let prefix = if input.last().is_some_and(|b| b["type"] == "text") {
        "\n\n"
    } else {
        ""
    };
    input.push(json!({"type":"text","text":format!("{prefix}{value}")}));
}

fn media(input: &Input) -> Result<Value, Error> {
    let unsupported = || input.unsupported(PROVIDER);
    match &input.part {
        Part::Binary(b)
            if b.kind != Kind::Binary
                && !b.media_type.is_empty()
                && b.media_type != "application/octet-stream" =>
        {
            Ok(json!({"type":b.kind,"data":b.base64(),"mime_type":b.media_type}))
        }
        Part::Url { kind, url } => {
            let parsed = reqwest::Url::parse(url).map_err(|_| unsupported())?;
            let host = parsed
                .host_str()
                .ok_or_else(unsupported)?
                .trim_end_matches('.');
            if parsed.scheme() != "https"
                || ["youtube.com", "youtu.be", "youtube-nocookie.com"]
                    .iter()
                    .any(|d| host == *d || host.ends_with(&format!(".{d}")))
            {
                return Err(unsupported());
            }
            let (detected, mime) = mime(parsed.path(), Some(*kind)).ok_or_else(unsupported)?;
            if *kind != detected {
                return Err(unsupported());
            }
            Ok(json!({"type":kind,"uri":url,"mime_type":mime}))
        }
        Part::FileId {
            file_id,
            filename: Some(name),
        } => {
            input.validate_file("gemini")?;
            let (kind, mime) = mime(name, None).ok_or_else(unsupported)?;
            let uri = if file_id.starts_with("https://") {
                file_id.to_owned()
            } else {
                format!("https://generativelanguage.googleapis.com/v1beta/{file_id}")
            };
            Ok(json!({"type":kind,"uri":uri,"mime_type":mime}))
        }
        _ => Err(unsupported()),
    }
}

// AG2 treats a .webm upload as video unless an audio URL explicitly specifies its kind.
fn mime(path: &str, kind: Option<Kind>) -> Option<(Kind, &'static str)> {
    use Kind::*;
    let suffix = std::path::Path::new(path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase();
    Some(match suffix.as_str() {
        "png" => (Image, "image/png"),
        "jpg" | "jpeg" => (Image, "image/jpeg"),
        "webp" => (Image, "image/webp"),
        "heic" => (Image, "image/heic"),
        "heif" => (Image, "image/heif"),
        "gif" => (Image, "image/gif"),
        "bmp" => (Image, "image/bmp"),
        "tif" | "tiff" => (Image, "image/tiff"),
        "wav" => (Audio, "audio/wav"),
        "mp3" => (Audio, "audio/mpeg"),
        "aif" | "aiff" => (Audio, "audio/aiff"),
        "aac" => (Audio, "audio/aac"),
        "ogg" => (Audio, "audio/ogg"),
        "flac" => (Audio, "audio/flac"),
        "m4a" => (Audio, "audio/m4a"),
        "opus" => (Audio, "audio/opus"),
        "webm" if kind == Some(Audio) => (Audio, "audio/webm"),
        "webm" => (Video, "video/webm"),
        "mp4" => (Video, "video/mp4"),
        "mpeg" | "mpg" => (Video, "video/mpeg"),
        "mov" => (Video, "video/mov"),
        "avi" => (Video, "video/avi"),
        "wmv" => (Video, "video/wmv"),
        "flv" => (Video, "video/x-flv"),
        "3gp" => (Video, "video/3gpp"),
        "pdf" => (Document, "application/pdf"),
        _ => return None,
    })
}
