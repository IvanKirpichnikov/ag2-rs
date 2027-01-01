//! Human input for a live run. Questions are deliberately separate from tool approvals.
use crate::{Scope, schema};
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HumanInputError {
    #[error("no human input handler was configured")]
    NoHandler,
    #[error("invalid human input request")]
    InvalidRequest,
    #[error("the answer does not match the requested form")]
    InvalidAnswer,
    #[error("this answer is for a different conversation or question")]
    Mismatched,
    #[error("the question has already been answered or withdrawn")]
    Expired,
    #[error("the human declined to answer")]
    Declined,
    #[error("human input timed out")]
    Timeout,
    #[error("the human input channel closed")]
    Closed,
    #[error("human input handler failed")]
    Failed,
}

type Reply<T> = Result<T, HumanInputError>;
type Decoder<T> = Arc<dyn Fn(Value) -> Reply<T> + Send + Sync>;

/// A typed question. The decoder and optional business rules stay local.
pub struct HumanQuestion<T> {
    content: String,
    schema: Value,
    decode: Decoder<T>,
    timeout: Option<Duration>,
}
impl<T: DeserializeOwned + JsonSchema + Send + 'static> HumanQuestion<T> {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            schema: schema::<T>(),
            decode: Arc::new(|value| {
                serde_json::from_value(value).map_err(|_| HumanInputError::InvalidAnswer)
            }),
            timeout: None,
        }
    }
}
impl<T: 'static> HumanQuestion<T> {
    pub fn validate(mut self, check: impl Fn(&T) -> bool + Send + Sync + 'static) -> Self {
        let decode = self.decode;
        self.decode = Arc::new(move |value| {
            let value = decode(value)?;
            if check(&value) {
                Ok(value)
            } else {
                Err(HumanInputError::InvalidAnswer)
            }
        });
        self
    }
    /// The deadline also covers delivery to an overloaded client or an inline callback.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}
impl HumanQuestion<String> {
    pub fn text(content: impl Into<String>) -> Self {
        Self::new(content)
    }
    pub fn choice(
        content: impl Into<String>,
        options: impl IntoIterator<Item = impl Into<String>>,
    ) -> Reply<Self> {
        let options: Vec<String> = options.into_iter().map(Into::into).collect();
        if options.is_empty()
            || options.iter().any(|s| s.trim().is_empty())
            || options.iter().collect::<BTreeSet<_>>().len() != options.len()
        {
            return Err(HumanInputError::InvalidRequest);
        }
        let mut question = Self::text(content);
        question.schema = json!({"type":"string","enum":options});
        Ok(question.validate(move |value| options.contains(value)))
    }
}

/// A serializable client-facing question. The opaque ID is unique to this publication.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct HumanInputRequest {
    pub id: String,
    pub conversation_id: String,
    pub tool_call_id: Option<String>,
    pub content: String,
    pub schema: Value,
    /// Seconds, following AG2's HumanInputRequest.
    pub timeout: Option<f64>,
}

// Erase only the channel's concrete T. The sender receives the validated T
// without decoding twice or retaining a second copy of the submitted form.
trait AnswerSlot: Send + Sync {
    fn send(&self, value: Option<Value>) -> Reply<()>;
    fn pending(&self) -> bool;
}
struct Slot<T> {
    decode: Decoder<T>,
    sender: Mutex<Option<oneshot::Sender<Reply<T>>>>,
}
impl<T: Send> AnswerSlot for Slot<T> {
    fn send(&self, value: Option<Value>) -> Reply<()> {
        if !self.pending() {
            return Err(HumanInputError::Expired);
        }
        // Never run application validation under a lock. A rejected answer
        // leaves this question open, and just one successful submitter wins.
        let result = match value {
            Some(value) => Ok((self.decode)(value)?),
            None => Err(HumanInputError::Declined),
        };
        self.sender
            .lock()
            .unwrap()
            .take()
            .ok_or(HumanInputError::Expired)?
            .send(result)
            .map_err(|_| HumanInputError::Expired)
    }
    fn pending(&self) -> bool {
        self.sender
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| !s.is_closed())
    }
}

/// A local, single-use reply capability. Only serialize `request()` to the client.
#[derive(Clone)]
pub struct PendingInput {
    request: Arc<HumanInputRequest>,
    slot: Arc<dyn AnswerSlot>,
}
impl PendingInput {
    pub fn request(&self) -> &HumanInputRequest {
        &self.request
    }
    pub fn is_pending(&self) -> bool {
        self.slot.pending()
    }
    fn check(&self, conversation_id: &str, id: &str) -> Reply<()> {
        if self.request.conversation_id != conversation_id || self.request.id != id {
            return Err(HumanInputError::Mismatched);
        }
        Ok(())
    }
    /// Use the authenticated conversation ID and the request ID returned by the client.
    pub fn answer(&self, conversation_id: &str, id: &str, value: impl Into<Value>) -> Reply<()> {
        self.check(conversation_id, id)?;
        self.slot.send(Some(value.into()))
    }
    pub fn decline(&self, conversation_id: &str, id: &str) -> Reply<()> {
        self.check(conversation_id, id)?;
        self.slot.send(None)
    }
}

pub struct HumanInbox(mpsc::Receiver<PendingInput>);
impl HumanInbox {
    /// Skip questions withdrawn while the client was busy.
    pub async fn recv(&mut self) -> Option<PendingInput> {
        while let Some(pending) = self.0.recv().await {
            if pending.is_pending() {
                return Some(pending);
            }
        }
        None
    }
}

type Dispatch = Arc<dyn Fn(PendingInput) -> BoxFuture<'static, Reply<()>> + Send + Sync>;

/// A client callback or a bounded channel. There is no automatic answer mode.
#[derive(Clone)]
pub struct HumanInputHandler(Dispatch);
impl HumanInputHandler {
    pub fn new<F, Fut>(handler: F) -> Self
    where
        F: Fn(HumanInputRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Reply<Value>> + Send + 'static,
    {
        Self(Arc::new(move |pending| {
            let answer = handler((*pending.request).clone());
            Box::pin(async move { pending.slot.send(Some(answer.await?)) })
        }))
    }
    pub fn channel(capacity: usize) -> Reply<(Self, HumanInbox)> {
        if capacity == 0 || capacity > tokio::sync::Semaphore::MAX_PERMITS {
            return Err(HumanInputError::InvalidRequest);
        }
        let (tx, rx) = mpsc::channel(capacity);
        let handler = Self(Arc::new(move |pending| {
            let tx = tx.clone();
            Box::pin(async move { tx.send(pending).await.map_err(|_| HumanInputError::Closed) })
        }));
        Ok((handler, HumanInbox(rx)))
    }
}

/// Bound to one conversation and the lifetime of the requesting Froodi scope.
#[derive(Clone)]
pub struct HumanInput {
    handler: Option<HumanInputHandler>,
    conversation_id: Arc<str>,
    call: Option<Arc<str>>,
    closed: CancellationToken,
}
impl HumanInput {
    pub(crate) fn bind(
        handler: Option<&HumanInputHandler>,
        id: &str,
        call: Option<&str>,
        scope: &Scope,
    ) -> Self {
        Self {
            handler: handler.cloned(),
            conversation_id: id.into(),
            call: call.map(Into::into),
            closed: scope.closed.clone(),
        }
    }
    pub async fn input(&self, content: impl Into<String>) -> Reply<String> {
        self.ask(HumanQuestion::text(content)).await
    }
    pub async fn ask<T: Send + 'static>(&self, question: HumanQuestion<T>) -> Reply<T> {
        if question.content.trim().is_empty() {
            return Err(HumanInputError::InvalidRequest);
        }
        let handler = self.handler.as_ref().ok_or(HumanInputError::NoHandler)?;
        let request = HumanInputRequest {
            id: uuid::Uuid::new_v4().to_string(),
            conversation_id: self.conversation_id.to_string(),
            tool_call_id: self.call.as_deref().map(str::to_owned),
            content: question.content,
            schema: question.schema,
            timeout: question.timeout.map(|t| t.as_secs_f64()),
        };
        let (tx, rx) = oneshot::channel();
        let pending = PendingInput {
            request: Arc::new(request),
            slot: Arc::new(Slot {
                decode: question.decode,
                sender: Mutex::new(Some(tx)),
            }),
        };
        let wait = async move {
            (handler.0)(pending).await?;
            rx.await.map_err(|_| HumanInputError::Closed)?
        };
        let deadline = async {
            if let Some(duration) = question.timeout {
                tokio::time::sleep(duration).await
            } else {
                std::future::pending::<()>().await
            }
        };
        tokio::select! {
            biased;
            _=self.closed.cancelled()=>Err(HumanInputError::Expired),
            _=deadline=>Err(HumanInputError::Timeout),
            result=wait=>result,
        }
    }
}

/// Typed tools can wrap errors several times, including in generated code.
/// Keep input failures out of the model's retry path.
pub(crate) fn input_failure(error: &crate::Error) -> Option<HumanInputError> {
    let mut current: &(dyn std::error::Error + 'static) = error;
    for _ in 0..16 {
        if let Some(kind) = current.downcast_ref::<HumanInputError>() {
            return Some(*kind);
        }
        current = current.source()?;
    }
    None
}
