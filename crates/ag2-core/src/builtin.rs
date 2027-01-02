//! Provider-executed tools. Register on a concrete provider before erasing
//! its type. These declarations are never exposed to local tool dispatch.
use crate::{Input, ToolResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

macro_rules! tools {
    ($($kind:ident($ty:ident) => $name:literal),+ $(,)?) => {
        /// Closed set of hosted declarations. Credentials are deliberately
        /// neither serializable nor printable.
        #[derive(Clone)]
        #[non_exhaustive]
        pub enum BuiltinTool { $($kind($ty)),+ }
        $(impl From<$ty> for BuiltinTool {
            fn from(value: $ty) -> Self { Self::$kind(value) }
        })+
        impl BuiltinTool {
            pub fn name(&self) -> &'static str {
                match self { $(Self::$kind(_) => $name),+ }
            }
        }
    };
}

tools! {
    WebSearch(WebSearchTool) => "web_search",
    WebFetch(WebFetchTool) => "web_fetch",
    FileSearch(FileSearchTool) => "file_search",
    GoogleMaps(GoogleMapsTool) => "google_maps",
    ImageGeneration(ImageGenerationTool) => "image_generation",
    Mcp(McpServerTool) => "mcp_server",
    ToolSearch(ToolSearchTool) => "tool_search",
    XSearch(XSearchTool) => "x_search",
    Retrieval(RetrievalTool) => "retrieval",
    CodeExecution(CodeExecutionTool) => "code_execution",
    Shell(ShellTool) => "shell",
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchContextSize {
    Low,
    Medium,
    High,
}

#[derive(Clone, Default)]
pub struct UserLocation {
    pub city: Option<String>,
    pub region: Option<String>,
    pub country: Option<String>,
    pub timezone: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
pub enum WebSearchVersion {
    #[serde(rename = "web_search_20250305")]
    V20250305,
    #[serde(rename = "web_search_20260209")]
    V20260209,
    #[serde(rename = "web_search_20260318")]
    V20260318,
}

#[derive(Clone, Default)]
pub struct WebSearchTool {
    pub search_context_size: Option<SearchContextSize>,
    pub max_uses: Option<u32>,
    pub user_location: Option<UserLocation>,
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
    /// Anthropic only. The default is web_search_20250305.
    pub version: Option<WebSearchVersion>,
}

#[derive(Clone, Copy, PartialOrd, PartialEq, Eq, Serialize)]
pub enum WebFetchVersion {
    #[serde(rename = "web_fetch_20250910")]
    V20250910,
    #[serde(rename = "web_fetch_20260209")]
    V20260209,
    #[serde(rename = "web_fetch_20260309")]
    V20260309,
    #[serde(rename = "web_fetch_20260318")]
    V20260318,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ResponseInclusion {
    Full,
    Excluded,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UserInputSources {
    All,
    None,
}

#[derive(Clone, PartialEq, Eq)]
pub enum ToolResultSources {
    All,
    None,
    Only(Vec<String>),
    Except(Vec<String>),
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct UrlSources {
    pub user_input: Option<UserInputSources>,
    pub client_tool_results: Option<ToolResultSources>,
    pub server_tool_results: Option<ToolResultSources>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct WebFetchTool {
    pub max_uses: Option<u32>,
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
    pub citations: Option<bool>,
    pub max_content_tokens: Option<u32>,
    pub strict: Option<bool>,
    pub use_cache: Option<bool>,
    pub response_inclusion: Option<ResponseInclusion>,
    pub url_sources: Option<UrlSources>,
    pub version: Option<WebFetchVersion>,
}

/// Store identifiers from the two services are not interchangeable.
#[derive(Clone)]
pub enum FileSearchTool {
    OpenAI {
        vector_store_ids: Vec<String>,
        max_num_results: Option<u32>,
        filters: Option<Value>,
        include_results: bool,
    },
    Gemini {
        store_names: Vec<String>,
        max_num_results: Option<u32>,
        metadata_filter: Option<String>,
    },
}

#[derive(Clone, Default)]
pub struct GoogleMapsTool {
    /// Latitude and longitude in degrees.
    pub location: Option<(f64, f64)>,
    pub language_code: Option<String>,
    pub enable_widget: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageQuality {
    Auto,
    Low,
    Medium,
    High,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageBackground {
    Auto,
    Transparent,
    Opaque,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct ImageGenerationTool {
    pub quality: Option<ImageQuality>,
    pub size: Option<String>,
    pub background: Option<ImageBackground>,
    pub output_format: Option<ImageFormat>,
    pub output_compression: Option<u8>,
    pub partial_images: Option<u8>,
}

/// Opts into provider-side access to a trusted HTTPS MCP server. Local
/// approval policies cannot interpose on remote calls. Limit allowed_tools.
#[derive(Clone, Default)]
pub struct McpServerTool {
    pub server_label: String,
    pub server_url: String,
    pub authorization_token: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub server_description: Option<String>,
    pub allowed_tools: Vec<String>,
    pub blocked_tools: Vec<String>,
}

impl McpServerTool {
    pub fn new(label: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            server_label: label.into(),
            server_url: url.into(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolSearchMode {
    #[default]
    Regex,
    Bm25,
}

#[derive(Clone, Default)]
pub struct ToolSearchTool {
    /// Registered local functions to defer until the model discovers them.
    pub defer: Vec<String>,
    pub mode: ToolSearchMode,
}

#[derive(Clone, Default)]
pub struct XSearchTool {
    pub allowed_x_handles: Vec<String>,
    pub excluded_x_handles: Vec<String>,
    pub from_date: Option<time::Date>,
    pub to_date: Option<time::Date>,
    pub enable_image_understanding: Option<bool>,
    pub enable_video_understanding: Option<bool>,
}

#[derive(Clone)]
pub struct RetrievalTool {
    pub knowledge_id: String,
    pub prompt_template: Option<String>,
}

/// Select the provider's managed code interpreter. A container reference
/// applies only to OpenAI. Anthropic versions are endpoint-specific.
#[derive(Clone, Default)]
pub enum CodeExecutionTool {
    #[default]
    Auto,
    Container(String),
    Anthropic(CodeExecutionVersion),
}

#[derive(Clone, Copy, Serialize)]
pub enum CodeExecutionVersion {
    #[serde(rename = "code_execution_20250825")]
    V20250825,
    #[serde(rename = "code_execution_20260120")]
    V20260120,
    #[serde(rename = "code_execution_20260521")]
    V20260521,
}

/// OpenAI hosted shell. There is deliberately no local execution mode.
/// Reference environments inherit the container's existing network policy.
#[derive(Clone)]
pub enum ShellTool {
    Auto { allowed_domains: Vec<String> },
    Container(String),
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::Auto {
            allowed_domains: Vec::new(),
        }
    }
}

/// A provider action and its outcome. Even a result with an identically
/// named local function is an observation, never a request to invoke it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct BuiltinResult {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    pub result: ToolResult,
}

impl BuiltinResult {
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments,
            result: ToolResult::new(Vec::<Input>::new()),
        }
    }
}

impl std::fmt::Debug for BuiltinResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltinResult")
            .field("id", &self.id)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}
