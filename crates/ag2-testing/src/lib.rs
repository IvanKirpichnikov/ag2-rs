//! Reproducible, offline model scripts with request recording.
#![forbid(unsafe_code)]
use ag2_core::{DeltaSink, Error, Input, ModelRequest, ModelResponse, Provider, ToolCall};
use async_trait::async_trait;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Debug, Clone)]
pub enum Step {
    Respond(ModelResponse),
    Stream(Vec<String>),
    StreamParts(Vec<Input>),
    Fail(String),
}
impl From<ModelResponse> for Step {
    fn from(r: ModelResponse) -> Self {
        Self::Respond(r)
    }
}
impl From<&str> for Step {
    fn from(s: &str) -> Self {
        Self::Respond(ModelResponse::text(s))
    }
}
impl From<String> for Step {
    fn from(s: String) -> Self {
        Self::Respond(ModelResponse::text(s))
    }
}
impl From<ToolCall> for Step {
    fn from(call: ToolCall) -> Self {
        Self::Respond(ModelResponse::calls(vec![call]))
    }
}
#[derive(Default)]
struct Script {
    steps: Vec<Step>,
    cursors: HashMap<String, usize>,
    requests: Vec<ModelRequest>,
}

#[derive(Clone, Default)]
pub struct TestConfig {
    script: Arc<Mutex<Script>>,
    bound: Option<u64>,
    persistent: bool,
}
impl TestConfig {
    pub fn new(steps: impl IntoIterator<Item = impl Into<Step>>) -> Self {
        Self {
            script: Arc::new(Mutex::new(Script {
                steps: steps.into_iter().map(Into::into).collect(),
                requests: vec![],
                cursors: Default::default(),
            })),
            bound: None,
            persistent: false,
        }
    }
    /// Share a single script across conversations, like persistent=True in Python.
    pub fn persistent(mut self) -> Self {
        self.persistent = true;
        self
    }
    pub fn with_token_bound(mut self, n: u64) -> Self {
        self.bound = Some(n);
        self
    }
    pub fn requests(&self) -> Vec<ModelRequest> {
        self.script.lock().unwrap().requests.clone()
    }
    pub fn remaining(&self) -> usize {
        let script = self.script.lock().unwrap();
        script
            .steps
            .len()
            .saturating_sub(script.cursors.values().copied().max().unwrap_or_default())
    }
}
#[async_trait]
impl Provider for TestConfig {
    fn model_ref(&self) -> Option<ag2_core::ModelRef> {
        Some(ag2_core::ModelRef::new("testing", "scripted"))
    }

    async fn complete(
        &self,
        request: ModelRequest,
        stream: DeltaSink,
    ) -> Result<ModelResponse, Error> {
        let step = {
            let mut script = self.script.lock().unwrap();
            script.requests.push(request);
            let id = if self.persistent {
                ""
            } else {
                stream.conversation_id().unwrap_or_default()
            };
            let cursor = script.cursors.entry(id.to_owned()).or_default();
            let index = *cursor;
            *cursor += 1;
            script
                .steps
                .get(index)
                .cloned()
                .ok_or_else(|| Error::Provider("TestConfig exhausted".into()))?
        };
        match step {
            Step::Respond(r) => Ok(r),
            Step::Fail(e) => Err(Error::Provider(e)),
            Step::StreamParts(parts) => {
                for part in &parts {
                    stream.part(part.clone()).await?;
                }
                Ok(ModelResponse::from_parts(parts))
            }
            Step::Stream(chunks) => {
                let mut body = String::new();
                for chunk in chunks {
                    body.push_str(&chunk);
                    stream.text(chunk).await?;
                }
                Ok(ModelResponse::text(body))
            }
        }
    }
    fn token_bound(&self, _: &ModelRequest) -> Option<u64> {
        self.bound
    }
}
