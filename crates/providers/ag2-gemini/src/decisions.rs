//! Typed decisions via the Gemini Developer API.
mod input;
use ag2_core::{DeltaSink, Error, ModelRef, ModelRequest, ModelResponse, Provider, UsageDetails};
use ag2_http::{
    decisions::{self, DecisionSet, Kind, OptionSpec, Question},
    provider_config,
};
use async_trait::async_trait;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const PROVIDER: &str = "gemini-decisions";

#[derive(Clone, Default)]
struct Options {
    instructions: String,
    threshold: Option<f64>,
    descriptions: BTreeMap<String, String>,
}

provider_config!(
    /// Gemini Decisions for a typed predicate, choice, score or flat set of questions.
    GeminiDecisionsConfig,
    "Gemini Decisions",
    "https://generativelanguage.googleapis.com/v1beta",
    Options
);

impl Default for GeminiDecisionsConfig {
    fn default() -> Self {
        Self::new("gemini-decision-1")
    }
}

impl GeminiDecisionsConfig {
    /// Set the inclusive probability threshold for booleans. Defaults to 0.5.
    pub fn boolean_threshold(mut self, threshold: f64) -> Self {
        self.1.threshold = Some(threshold);
        self
    }
    /// Append to the shared prompt before each field's question.
    pub fn question_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.1.instructions = instructions.into();
        self
    }
    /// Describe a scalar decision's options by value, level number or true/false.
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

    fn question(&self, prompt: &str, q: &Question) -> Result<Value, Error> {
        if q.name.len() > 64
            || !q
                .name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(Error::Config(
                "Gemini question names must use up to 64 ASCII letters, digits, _ or -".into(),
            ));
        }
        let text = [prompt, &self.1.instructions, &q.text]
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if text.is_empty() {
            return Err(Error::Config("Gemini Decisions requires a question".into()));
        }
        let mut item = json!({"instructions":text});
        match &q.kind {
            Kind::Predicate { .. } => {
                item["type"] = json!("noul");
                for key in ["true", "false"] {
                    if let Some(description) =
                        self.1.descriptions.get(key).filter(|s| !s.is_empty())
                    {
                        item["criteria"][format!("{key}_description")] = json!(description);
                    }
                }
            }
            Kind::Choice(options) | Kind::Score(options) if !(2..=255).contains(&options.len()) => {
                return Err(Error::Config(
                    "Gemini requires 2 to 255 options per question".into(),
                ));
            }
            Kind::Choice(options) => {
                item["type"] = json!("choice");
                for option in options {
                    let id = &option.value;
                    if id.is_empty()
                        || id.chars().count() > 128
                        || id.trim() != id
                        || id
                            .chars()
                            .any(|c| c.is_control() || (c.is_whitespace() && c != ' '))
                    {
                        return Err(Error::Config("invalid Gemini decision option ID".into()));
                    }
                    item["criteria"][id] = json!(option.description.as_deref().unwrap_or_default());
                }
            }
            Kind::Score(options) => {
                item["type"] = json!("score");
                item["criteria"] = options
                    .iter()
                    .map(|o| {
                        let label = decisions::label(&o.name);
                        if let Some(d) = &o.description {
                            json!(format!("{label}: {d}"))
                        } else {
                            json!(label)
                        }
                    })
                    .collect();
            }
        }
        Ok(item)
    }
}

#[derive(Deserialize)]
struct Decision {
    #[serde(default)]
    prompt_feedback: Value,
    #[serde(default)]
    usage: Value,
    answers: Option<BTreeMap<String, Answer>>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Answer {
    Noul {
        noul: f64,
        confidence: f64,
    },
    Choice {
        choice: String,
        confidence: f64,
        probabilities: IndexMap<String, f64>,
    },
    Score {
        score: f64,
        confidence: f64,
        #[serde(default)]
        legend: BTreeMap<String, String>,
        #[serde(default)]
        probabilities: IndexMap<String, f64>,
    },
}

fn score_level(
    score: f64,
    probabilities: &IndexMap<String, f64>,
    options: &[OptionSpec],
) -> Result<Value, Error> {
    // Keep the first maximum in the order Gemini supplied, including on ties.
    let mut best = None;
    for (key, &p) in probabilities {
        let Ok(i) = key.parse::<usize>() else {
            continue;
        };
        if options.get(i).is_none_or(|o| o.value != *key) {
            continue;
        }
        if !(0.0..=1.0).contains(&p) {
            return Err(Error::Provider("invalid score probability".into()));
        }
        if best.is_none_or(|(_, current)| p > current) {
            best = Some((i, p));
        }
    }
    if let Some((i, _)) = best {
        Ok(json!(i))
    } else {
        decisions::nearest(&json!(score), options)
    }
}

impl Decision {
    fn render(
        self,
        set: &DecisionSet,
        threshold: f64,
        model: &str,
    ) -> Result<ModelResponse, Error> {
        if self.prompt_feedback["block_reason"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
        {
            return Err(blocked());
        }
        let invalid = || Error::Provider("Gemini Decisions: missing or mismatched answer".into());
        let answers = self.answers.ok_or_else(invalid)?;
        let (body, metadata) = set.render(|q| {
            let answer = answers.get(&q.name).ok_or_else(invalid)?;
            let value = match (&q.kind, answer) {
                (Kind::Predicate { boolean }, Answer::Noul { noul, .. }) => {
                    decisions::probability(&json!(noul), *boolean, threshold)?
                }
                (Kind::Choice(options), Answer::Choice { choice, .. }) => {
                    decisions::choice(&json!(choice), options)?
                }
                (
                    Kind::Score(options),
                    Answer::Score {
                        score,
                        probabilities,
                        ..
                    },
                ) => score_level(*score, probabilities, options)?,
                _ => return Err(invalid()),
            };
            let mut details = serde_json::to_value(answer)?;
            details.as_object_mut().ok_or_else(invalid)?.remove("type");
            Ok((value, details))
        })?;
        let mut output = ModelResponse::text(body);
        output.metadata = json!({"provider":PROVIDER,"model":model,"answers":metadata});
        output.set_usage(UsageDetails {
            prompt_tokens: self.usage["total_input_tokens"].as_u64(),
            completion_tokens: self.usage["total_output_tokens"].as_u64(),
            total_tokens: self.usage["total_tokens"].as_u64(),
            cache_read_input_tokens: self.usage["total_cached_tokens"].as_u64(),
            thinking_tokens: self.usage["total_thought_tokens"].as_u64(),
            ..Default::default()
        });
        Ok(output)
    }
}

fn blocked() -> Error {
    Error::Provider("Gemini Decisions blocked the input".into())
}

#[async_trait]
impl Provider for GeminiDecisionsConfig {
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
                "Gemini Decisions requires non-streaming requests without tools".into(),
            ));
        }
        let threshold = self.1.threshold.unwrap_or(0.5);
        if !(0.0..=1.0).contains(&threshold) {
            return Err(Error::Config(
                "boolean threshold must be between 0 and 1".into(),
            ));
        }
        let schema = request.response_schema.ok_or_else(|| {
            Error::Config("Gemini Decisions requires a typed response schema".into())
        })?;
        let set = DecisionSet::parse(&schema, &self.1.descriptions, 1000)?;
        let (prompt, blocks) = input::convert(request.messages)?;
        let mut questions = json!({});
        for q in &set.questions {
            questions[&q.name] = self.question(&prompt, q)?;
        }
        let body = json!({"model":self.0.model,"input":blocks,"questions":questions});
        let req = self.0.request("decisions", body)?.header(
            "x-goog-api-key",
            self.0.key_header(&["GEMINI_API_KEY", "GOOGLE_API_KEY"])?,
        );
        let response = self.0.execute_with_status(req).await?;
        let status = response.status();
        if !status.is_success() {
            if status == reqwest::StatusCode::BAD_REQUEST
                && let Ok(data) = response.json::<Value>().await
                && matches!(
                    data["error"]["code"].as_str(),
                    Some(
                        "safety"
                            | "prohibited_content"
                            | "blocklist"
                            | "image_safety"
                            | "content_blocked"
                    )
                )
            {
                return Err(blocked());
            }
            return Err(self.0.error(&format!("HTTP {status}")));
        }
        let result = response
            .json::<Decision>()
            .await
            .map_err(|_| self.0.error("invalid decision response"))?;
        result.render(&set, threshold, &self.0.model)
    }
}
