//! Shared interpretation of a required flat response schema as AG2 questions.
//! Providers own the wire format, supported inputs and score selection.
use crate::Settings;
use ag2_core::{Error, ModelRequest, ResponseSchemaSpec};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

pub struct DecisionSet {
    pub questions: Vec<Question>,
    shape: Shape,
}
enum Shape {
    Scalar,
    Embedded,
    Fields,
}

pub struct Question {
    pub name: String,
    pub text: String,
    pub kind: Kind,
}
pub enum Kind {
    Predicate { boolean: bool },
    Choice(Vec<OptionSpec>),
    Score(Vec<OptionSpec>),
}
pub struct OptionSpec {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
}

fn invalid() -> Error {
    Error::Config("decisions require bool, a number constrained to 0..1, a string enum, consecutive integer levels from zero or a flat struct of documented required fields".into())
}

/// Keep the request independent of the stored AgentSpec. In an AG2 scalar
/// envelope, the data property's description describes the encoding. The
/// question belongs to the enclosing response contract.
pub fn request_schema(spec: &ResponseSchemaSpec) -> Value {
    let mut schema = spec.json_schema.clone();
    let description = spec.description.as_deref().filter(|s| !s.trim().is_empty());
    if ResponseSchemaSpec::is_embedded(&schema) {
        if let Some(data) = schema["properties"]["data"].as_object_mut() {
            data.remove("description");
            if let Some(question) = description {
                data.insert("description".into(), json!(question));
            }
        }
    } else if schema.get("properties").is_none()
        && let Some(question) = description
        && let Some(root) = schema.as_object_mut()
    {
        root.insert("description".into(), json!(question));
    }
    schema
}

/// Common admission checks for the three non-streaming decision APIs.
pub fn prepare(
    config: &Settings,
    request: &mut ModelRequest,
    threshold: Option<f64>,
) -> Result<(Value, f64), Error> {
    if config.streaming || !request.tools.is_empty() {
        return Err(Error::Config(format!(
            "{} requires non-streaming requests without tools",
            config.provider
        )));
    }
    let threshold = threshold.unwrap_or(0.5);
    if !(0.0..=1.0).contains(&threshold) {
        return Err(Error::Config(
            "boolean threshold must be between 0 and 1".into(),
        ));
    }
    let schema = request.response_schema.take().ok_or_else(|| {
        Error::Config(format!(
            "{} requires a typed response schema",
            config.provider
        ))
    })?;
    Ok((schema, threshold))
}

/// Resolve bounded, local references without retrieving any other document.
pub fn resolve<'a>(schema: &'a Value, mut node: &'a Value) -> Result<&'a Value, Error> {
    for _ in 0..16 {
        let Some(reference) = node.get("$ref") else {
            return Ok(node);
        };
        let path = reference
            .as_str()
            .and_then(|s| s.strip_prefix('#'))
            .filter(|s| s.starts_with('/'))
            .ok_or_else(invalid)?;
        node = schema.pointer(path).ok_or_else(invalid)?;
    }
    Err(invalid())
}

impl DecisionSet {
    pub fn parse(
        schema: &Value,
        descriptions: &BTreeMap<String, String>,
        limit: usize,
    ) -> Result<Self, Error> {
        let root = resolve(schema, schema)?;
        if root["type"] != "object" && root.get("properties").is_none() {
            return Ok(Self {
                questions: vec![Question::parse("answer", schema, root, descriptions)?],
                shape: Shape::Scalar,
            });
        }
        let fields = root["properties"].as_object().ok_or_else(invalid)?;
        let required = root["required"].as_array().ok_or_else(invalid)?;
        if fields.is_empty()
            || fields.len() != required.len()
            || !matches!(
                root.get("additionalProperties"),
                None | Some(Value::Bool(false))
            )
        {
            return Err(invalid());
        }
        if fields.len() > limit {
            return Err(Error::Config(format!(
                "a decision request supports at most {limit} questions"
            )));
        }
        let embedded = ResponseSchemaSpec::is_embedded(root);
        if !embedded && !descriptions.is_empty() {
            return Err(Error::Config(
                "option descriptions require a scalar decision schema".into(),
            ));
        }
        let mut questions = Vec::with_capacity(fields.len());
        let mut seen = HashSet::new();
        // Preserve the schema's required order, even with sorted JSON object keys.
        for value in required {
            let key = value
                .as_str()
                .filter(|n| !n.trim().is_empty())
                .ok_or_else(invalid)?;
            if !seen.insert(key) {
                return Err(invalid());
            }
            let property = fields.get(key).ok_or_else(invalid)?;
            let question = Question::parse(
                if embedded { "answer" } else { key },
                schema,
                property,
                descriptions,
            )?;
            if !embedded && question.text.trim().is_empty() {
                return Err(Error::Config(format!(
                    "decision field {key} requires a question in its description"
                )));
            }
            questions.push(question);
        }
        Ok(Self {
            questions,
            shape: if embedded {
                Shape::Embedded
            } else {
                Shape::Fields
            },
        })
    }

    pub fn is_scalar(&self) -> bool {
        !matches!(self.shape, Shape::Fields)
    }

    /// The first value is the typed JSON body. The second retains the
    /// probabilities, confidence and other provider answer details.
    pub fn render(
        &self,
        mut answer: impl FnMut(&Question) -> Result<(Value, Value), Error>,
    ) -> Result<(String, Value), Error> {
        let mut result = json!({});
        let mut metadata = json!({});
        for question in &self.questions {
            let (value, info) = answer(question)?;
            match self.shape {
                Shape::Scalar => return Ok((value.to_string(), info)),
                Shape::Embedded => return Ok((json!({"data":value}).to_string(), info)),
                Shape::Fields => {
                    result[&question.name] = value;
                    metadata[&question.name] = info;
                }
            }
        }
        Ok((result.to_string(), metadata))
    }
}

impl Question {
    fn parse(
        name: &str,
        schema: &Value,
        node: &Value,
        descriptions: &BTreeMap<String, String>,
    ) -> Result<Self, Error> {
        let definition = resolve(schema, node)?;
        let text = node["description"]
            .as_str()
            .or_else(|| definition["description"].as_str())
            .unwrap_or_default();
        let kind = if definition["type"] == "boolean"
            && definition.get("enum").is_none_or(|e| {
                e.as_array().is_some_and(|a| {
                    a.len() == 2
                        && a.contains(&Value::Bool(true))
                        && a.contains(&Value::Bool(false))
                })
            }) {
            Kind::Predicate { boolean: true }
        } else if definition["type"] == "number"
            && definition["minimum"].as_f64() == Some(0.)
            && definition["maximum"].as_f64() == Some(1.)
        {
            Kind::Predicate { boolean: false }
        } else {
            options(definition, descriptions)?
        };
        Ok(Self {
            name: name.to_owned(),
            text: text.to_owned(),
            kind,
        })
    }
}

fn options(node: &Value, descriptions: &BTreeMap<String, String>) -> Result<Kind, Error> {
    // schemars emits enum for plain variants and oneOf + const for documented ones.
    let values = node["enum"].as_array();
    let raw = values
        .or_else(|| node["oneOf"].as_array())
        .filter(|v| !v.is_empty())
        .ok_or_else(invalid)?;
    let mut options = vec![];
    let mut seen = HashSet::new();
    let mut integers = None;
    for (i, option) in raw.iter().enumerate() {
        let value = if values.is_some() {
            option
        } else {
            &option["const"]
        };
        let numeric = value.is_u64();
        if integers
            .replace(numeric)
            .is_some_and(|prev| prev != numeric)
        {
            return Err(invalid());
        }
        let value = if numeric {
            value.to_string()
        } else {
            value.as_str().ok_or_else(invalid)?.to_owned()
        };
        if !seen.insert(value.clone()) {
            continue;
        }
        let name = option["title"]
            .as_str()
            .or_else(|| node["x-enumNames"][i].as_str())
            .or_else(|| node["enumNames"][i].as_str())
            .unwrap_or(&value)
            .to_owned();
        let description = descriptions
            .get(&value)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| option["description"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        options.push(OptionSpec {
            value,
            name,
            description,
        });
    }
    if integers == Some(true) {
        options.sort_by_key(|v| v.value.parse::<u64>().unwrap());
        if options.len() < 2
            || options
                .iter()
                .enumerate()
                .any(|(i, o)| o.value != i.to_string())
        {
            return Err(invalid());
        }
        Ok(Kind::Score(options))
    } else {
        Ok(Kind::Choice(options))
    }
}

pub fn probability(p: &Value, boolean: bool, threshold: f64) -> Result<Value, Error> {
    let value = p
        .as_f64()
        .filter(|v| (0.0..=1.0).contains(v))
        .ok_or_else(|| Error::Provider("invalid decision probability".into()))?;
    Ok(if boolean {
        json!(value >= threshold)
    } else {
        json!(value)
    })
}

pub fn choice(value: &Value, options: &[OptionSpec]) -> Result<Value, Error> {
    if !options.iter().any(|o| value == &o.value) {
        return Err(Error::Provider(
            "decision selected an unknown option".into(),
        ));
    }
    Ok(value.clone())
}

pub fn nearest(score: &Value, levels: &[OptionSpec]) -> Result<Value, Error> {
    let number = score
        .as_f64()
        .ok_or_else(|| Error::Provider("missing decision score".into()))?;
    let max = levels.len().checked_sub(1).ok_or_else(invalid)?;
    Ok(json!(number.round_ties_even().clamp(0.0, max as f64) as u64))
}

pub fn label(name: &str) -> String {
    let words = name.replace('_', " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str().to_lowercase()),
        None => String::new(),
    }
}
