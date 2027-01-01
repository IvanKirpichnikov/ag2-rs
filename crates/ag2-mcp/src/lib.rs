//! Model Context Protocol integration for AG2.
#![forbid(unsafe_code)]
pub use rmcp;
mod client;
mod server;
pub use client::{McpClientBuilder, McpToolkit};
pub use server::{CONVERSATION_KEY, McpServer};

/// Transport errors deliberately omit URLs, launch arguments and credentials.
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("MCP connection failed")]
    Connect,
    #[error("MCP operation timed out")]
    Timeout,
    #[error("MCP discovery failed")]
    Discovery,
    #[error("MCP tools/list returned a repeated cursor")]
    RepeatedCursor,
    #[error("MCP tool catalog exceeded the page limit")]
    PageLimit,
    #[error("MCP connection closed")]
    Closed,
    #[error("MCP tool call failed")]
    Call,
    #[error("MCP tool returned an error: {0}")]
    Tool(String),
    #[error("invalid MCP configuration: {0}")]
    Config(&'static str),
    #[error("MCP service stopped unexpectedly")]
    Service,
}
