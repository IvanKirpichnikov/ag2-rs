//! Map AG2 decisions onto OpenAI's POST /decisions.
use ag2_core::{
    BinaryType, DeltaSink, Error, Input, Message, ModelRef, ModelRequest, ModelResponse, Part,
    Prompt, Provider, Role,
};
use ag2_http::{
    decisions::{self, DecisionSet, Kind, Question},
    provider_config, responses,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const PROVIDER: &str = "openai-decisions";

#[derive(Clone, Default)]
struct Options {
    threshold: Option<f64>,
    descriptions: BTreeMap<String, String>,
    instructions: Option<Instructions>,
    safety_identifier: Option<String>,
}
#[derive(Clone)]
enum Instructions {
    Text(String),
    Parts(Prompt),
}

provider_config!(
    /// OpenAI Decisions. Supply a typed response schema and describe each question.
    OpenAIDecisionsConfig,
    "OpenAI Decisions",
    "https://api.openai.com/v1",
    Options
);
impl Default for OpenAIDecisionsConfig {
    fn default() -> Self {
        Self::new("gpt-6-luna")
    }
}
impl OpenAIDecisionsConfig {
    /// Inclusive threshold for a boolean result. Defaults to 0.5.
    pub fn boolean_threshold(mut self, threshold: f64) -> Self {
        self.1.threshold = Some(threshold);
        self
    }
    /// Override a scalar choice or level description by its serialized value.
    pub fn descriptions<K: Into<String>, V: Into<String>>(
        mut self,
        values: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        self.1.descriptions = values
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        self
    }
    pub fn question_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.1.instructions = Some(Instructions::Text(instructions.into()));
        self
    }
    /// Use ordered instruction parts. The shared prompt comes first, the
    /// individual question comes last. Images here may have hosted URLs.
    pub fn question_parts(mut self, parts: impl Into<Prompt>) -> Self {
        self.1.instructions = Some(Instructions::Parts(parts.into()));
        self
    }
    pub fn safety_identifier(mut self, id: impl Into<String>) -> Self {
        self.1.safety_identifier = Some(id.into());
        self
    }

    fn instructions(&self, prompt: &str, question: &str) -> Result<Value, Error> {
        if let Some(Instructions::Parts(parts)) = &self.1.instructions {
            let mut items = vec![];
            if !prompt.is_empty() {
                items.push(text(prompt));
            }
            for p in &parts.0 {
                items.push(part(p, true)?);
            }
            if !question.is_empty() {
                items.push(text(question));
            }
            if !items.is_empty() {
                return Ok(Value::Array(items));
            }
        } else {
            let extra = match &self.1.instructions {
                Some(Instructions::Text(s)) => s.as_str(),
                _ => "",
            };
            let instructions = [prompt, extra, question]
                .into_iter()
                .filter(|s| !s.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            if !instructions.is_empty() {
                return Ok(json!(instructions));
            }
        }
        Err(Error::Config(
            "OpenAI Decisions requires question instructions".into(),
        ))
    }
    fn question(&self, prompt: &str, question: &Question) -> Result<Value, Error> {
        let mut wire =
            json!({"name":question.name,"instructions":self.instructions(prompt,&question.text)?});
        match &question.kind {
            Kind::Predicate { .. } => wire["type"] = json!("predicate"),
            Kind::Choice(options) | Kind::Score(options) => {
                let score = matches!(question.kind, Kind::Score(_));
                wire["type"] = json!(if score { "score" } else { "choice" });
                wire[if score { "levels" } else { "choices" }] = options
                    .iter()
                    .map(|option| {
                        let mut item = if score {
                            json!({"label":decisions::label(&option.name)})
                        } else {
                            json!({"value":option.value})
                        };
                        if let Some(description) = &option.description {
                            item["description"] = json!(description);
                        }
                        item
                    })
                    .collect();
            }
        }
        Ok(wire)
    }
}

fn text(text: &str) -> Value {
    json!({"type":"input_text","text":text})
}

fn part(input: &Input, instruction: bool) -> Result<Value, Error> {
    Ok(match &input.part {
        Part::Text { content } => text(content),
        Part::Data { data } => text(&data.to_string()),
        Part::Binary(b) if b.kind == BinaryType::Image => {
            let mut image = json!({"type":"input_image","image_url":b.data_url()});
            if let Some(detail) = b.vendor_metadata.get("detail") {
                if !matches!(detail.as_str(), Some("auto" | "low" | "high" | "original")) {
                    return Err(Error::Config("invalid decision image detail".into()));
                }
                image["detail"] = detail.clone();
            }
            image
        }
        Part::Url {
            kind: BinaryType::Image,
            url,
        } if instruction || url.starts_with("data:") => {
            json!({"type":"input_image","image_url":url})
        }
        _ => return Err(input.unsupported(PROVIDER)),
    })
}

fn input(messages: Vec<Message>) -> Result<(String, Value), Error> {
    let mut system = vec![];
    let mut entries = vec![];
    for message in messages {
        let mut content = vec![];
        match message.role {
            Role::System => {
                if !message.content.is_empty() {
                    system.push(message.content);
                }
                continue;
            }
            Role::Assistant => {
                if message.content.is_empty() {
                    continue;
                }
                content.push(text(&format!("[Assistant]\n{}", message.content)));
            }
            Role::User | Role::Tool => {
                if message.role == Role::Tool {
                    content.push(text("[Tool result]"));
                }
                if message.parts.is_empty() {
                    content.push(text(&message.content));
                } else {
                    for p in &message.parts {
                        content.push(part(p, false)?);
                    }
                }
            }
        }
        entries.push(json!({"type":"message","role":"user","content":content}));
    }
    Ok((system.join("\n"), Value::Array(entries)))
}

fn answers(set: &DecisionSet, data: &Value, threshold: f64) -> Result<(String, Value), Error> {
    let invalid = || Error::Provider("OpenAI Decisions: invalid or missing answer".into());
    let answers = data.as_array().ok_or_else(invalid)?;
    let mut named = BTreeMap::new();
    for answer in answers {
        let name = answer["name"].as_str().unwrap_or_default();
        if named.insert(name, answer).is_some() {
            return Err(invalid());
        }
        if answer["type"] == "refusal"
            && (set.questions.iter().any(|q| q.name == name)
                || set.is_scalar() && answers.len() == 1)
        {
            return Err(Error::Provider(
                "OpenAI Decisions refused a question".into(),
            ));
        }
    }
    set.render(|question| {
        let answer = named
            .get(question.name.as_str())
            .copied()
            .or_else(|| {
                if set.is_scalar() && answers.len() == 1 {
                    answers.first()
                } else {
                    None
                }
            })
            .ok_or_else(invalid)?;
        let value = match (&question.kind, answer["type"].as_str()) {
            (Kind::Predicate { boolean }, Some("predicate")) => {
                decisions::probability(&answer["probability"], *boolean, threshold)?
            }
            (Kind::Choice(choices), Some("choice")) => {
                decisions::choice(&answer["choice"], choices)?
            }
            (Kind::Score(levels), Some("score")) => decisions::nearest(&answer["score"], levels)?,
            _ => return Err(invalid()),
        };
        let mut metadata = answer.as_object().ok_or_else(invalid)?.clone();
        metadata.remove("name");
        metadata.remove("type");
        Ok((value, Value::Object(metadata)))
    })
}

#[async_trait]
impl Provider for OpenAIDecisionsConfig {
    fn model_ref(&self) -> Option<ModelRef> {
        Some(ModelRef::new(PROVIDER, &self.0.model))
    }
    async fn complete(
        &self,
        request: ModelRequest,
        _sink: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        if self.0.streaming || !request.tools.is_empty() {
            return Err(Error::Config(
                "OpenAI Decisions requires non-streaming requests without tools".into(),
            ));
        }
        let threshold = self.1.threshold.unwrap_or(0.5);
        if !(0.0..=1.0).contains(&threshold) {
            return Err(Error::Config(
                "boolean threshold must be between 0 and 1".into(),
            ));
        }
        let schema = request.response_schema.ok_or_else(|| {
            Error::Config("OpenAI Decisions requires a typed response schema".into())
        })?;
        let decisions = DecisionSet::parse(&schema, &self.1.descriptions, 400)?;
        let (prompt, messages) = input(request.messages)?;
        let questions = decisions
            .questions
            .iter()
            .map(|q| self.question(&prompt, q))
            .collect::<Result<Vec<_>, _>>()?;
        let mut body = json!({"model":self.0.model,"input":messages,"questions":questions});
        if let Some(id) = &self.1.safety_identifier {
            body["safety_identifier"] = json!(id);
        }
        let builder = self
            .0
            .request("decisions", body)?
            .bearer_auth(self.0.require_key(&["OPENAI_API_KEY"])?);
        let result: Value = self
            .0
            .execute(builder)
            .await?
            .json()
            .await
            .map_err(|_| self.0.error("invalid JSON response"))?;
        let (content, details) = answers(&decisions, &result["answers"], threshold)?;
        let mut output = ModelResponse::text(content);
        output.metadata = json!({"provider":PROVIDER,"model":result["model"].as_str().unwrap_or(&self.0.model),"answers":details});
        output.set_usage(responses::usage(&result["usage"]));
        Ok(output)
    }
}
