//! Mistral HTTP provider for AG2. Set `MISTRAL_API_KEY` or call `api_key`.
#![forbid(unsafe_code)]
use ag2_core::{DeltaSink, Error, ModelRequest, ModelResponse, Provider};
use ag2_http::{chat, provider_config};
use async_trait::async_trait;
use serde_json::{Value, json};

provider_config!(
    /// Mistral HTTP API.
    MistralConfig,
    "Mistral",
    "https://api.mistral.ai/v1"
);

use ag2_core::{BinaryType as Kind, Input, Part};

fn media(input: &Input) -> Result<Value, Error> {
    input.validate_file("mistral")?;
    let (kind, url, metadata) = match &input.part {
        Part::Binary(b) => (b.kind, b.data_url(), &b.vendor_metadata),
        Part::Url { kind, url } => (*kind, url.clone(), &input.metadata),
        Part::FileId { file_id, .. } => return Ok(json!({"type":"file","file_id":file_id})),
        _ => return Err(input.unsupported("Mistral")),
    };
    match kind {
        Kind::Image => {
            let image = match metadata.get("detail") {
                Some(detail) => json!({"url":url,"detail":detail}),
                None => json!(url),
            };
            Ok(json!({"type":"image_url","image_url":image}))
        }
        Kind::Document | Kind::Binary => {
            let mut item = json!({"type":"document_url","document_url":url});
            if let Some(name) = metadata.get("filename").and_then(Value::as_str) {
                item["document_name"] = json!(name);
            }
            Ok(item)
        }
        _ => Err(input.unsupported("Mistral")),
    }
}

#[async_trait]
impl Provider for MistralConfig {
    ag2_http::builtin_tools!(builtin);

    fn files(&self) -> ag2_core::FilesApi {
        ag2_http::files::Protocol::Mistral.files(&self.0)
    }

    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("mistral", &self.0.model))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let mut body = chat::body(&self.0, &request, "max_tokens", |msg| {
            chat::parts(msg, media)
        })?;
        if let Some(schema) = request.response_schema {
            body["response_format"] =
                json!({"type":"json_schema","json_schema":chat::strict_schema(schema,false)});
        }
        chat::send(&self.0, "MISTRAL_API_KEY", "mistral", body, sink).await
    }
}
fn builtin(tool: ag2_core::builtin::BuiltinTool) -> Result<ag2_http::builtin::Declaration, Error> {
    use ag2_core::builtin::BuiltinTool;
    use ag2_http::builtin::{Declaration, check, unsupported};
    Ok(match tool {
        BuiltinTool::ImageGeneration(i) => {
            check(
                i == ag2_core::builtin::ImageGenerationTool::default(),
                "Mistral image generation takes no options",
            )?;
            Declaration {
                alias: Some("generate_image"),
                ..Declaration::new(json!({"type":"image_generation"}))
            }
        }
        _ => return Err(unsupported("mistral", &tool)),
    })
}
