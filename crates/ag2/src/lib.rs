//! Strongly typed Rust agents. Start with [Agent::new] and [tool].
//!
//! The output type is part of the agent contract.
//!
//! ```compile_fail,E0308
//! use ag2::Agent;
//! use ag2_testing::TestConfig;
//! async fn invalid() {
//!     let model = TestConfig::new(["42"]);
//!     let agent = Agent::new("solver", model).response_schema::<u32>();
//!     let _: String = agent.ask("answer").await.unwrap().content;
//! }
//! ```
//!
//! Function arguments exposed to a model must have a deserializer and JSON schema.
//!
//! ```compile_fail
//! #[ag2::tool]
//! fn invalid(file: std::fs::File) {}
//! ```
#![forbid(unsafe_code)]
pub use ag2_core::*;
pub use ag2_macros::tool;
pub use froodi::async_impl::{Container, TypedContainer};
pub use froodi::{Inject, InjectTransient};
#[doc(hidden)]
pub mod __private {
    pub use async_trait::async_trait;
    pub use schemars;
    pub use serde;
}
#[cfg(feature = "ag-ui")]
pub use ag2_ag_ui as ag_ui;
#[cfg(feature = "knowledge")]
pub use ag2_knowledge as knowledge;
#[cfg(feature = "mcp")]
pub use ag2_mcp as mcp;
#[cfg(feature = "middleware")]
pub use ag2_middleware as middleware;
#[cfg(feature = "network")]
pub use ag2_network as network;
#[cfg(feature = "testing")]
pub use ag2_testing as testing;
#[cfg(feature = "tools")]
pub use ag2_tools as tools;
pub mod config {
    #[cfg(feature = "anthropic")]
    pub use ag2_anthropic::AnthropicConfig;
    #[cfg(feature = "bedrock")]
    pub use ag2_bedrock::BedrockConfig;
    #[cfg(feature = "dashscope")]
    pub use ag2_dashscope::DashScopeConfig;
    #[cfg(feature = "gemini")]
    pub use ag2_gemini::{GeminiConfig, GeminiDecisionsConfig};
    #[cfg(feature = "mistral")]
    pub use ag2_mistral::MistralConfig;
    #[cfg(feature = "ollama")]
    pub use ag2_ollama::OllamaConfig;
    #[cfg(feature = "openai")]
    pub use ag2_openai::{
        OpenAICompletionsConfig, OpenAIDecisionsConfig, OpenAIResponsesConfig, containers,
    };
    #[cfg(feature = "typesafe")]
    pub use ag2_typesafe::{BoundingBox, TypeSafeConfig};
    #[cfg(feature = "vertexai")]
    pub use ag2_vertexai::VertexAIConfig;
    #[cfg(feature = "xai")]
    pub use ag2_xai::XAIConfig;
    #[cfg(feature = "zai")]
    pub use ag2_zai::ZAIConfig;
}
pub mod storage {
    pub use ag2_core::{
        CheckpointStore, EventBus, History, KnowledgeCheckpoints, KnowledgeStore, MemoryEventBus,
        MemoryHistory, MemoryKnowledgeStore,
    };
    #[cfg(feature = "fs")]
    pub use ag2_fs::*;
    #[cfg(feature = "redis")]
    pub use ag2_redis::*;
    #[cfg(feature = "sqlite")]
    pub use ag2_sqlite::SqliteKnowledgeStore;
}
