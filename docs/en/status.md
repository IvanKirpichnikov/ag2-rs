# AG2 1.4.5 port status

[Guide](guide.md) · [Roadmap and issues](roadmap.md) · [Русский](../ru/status.md) · [Upstream](https://github.com/ag2ai/ag2/tree/v1.4.5)

Development of version `0.1.0` follows the [port roadmap](roadmap.md). The workspace contains 29 packages with a shared version. The API targets Rust 2024 and Tokio. Only the differential checks require Python.

| Area | Available | Coverage boundary |
| --- | --- | --- |
| Agent | Conversations, typed responses per turn or conversation, streamed text, cancellation | Text, data, files, URLs, multimodal inputs and final tool replies |
| [Model media](guide.md#multimodal-replies) | `reply.parts`, streaming, history and Python round trips | Local Gemini, Vertex AI, OpenAI and Mistral fixtures. Python records without layout metadata yield text first, then files |
| [Usage](guide.md#token-usage) | `UsageReport` by request, conversation, model and child agent | Source `UsageEvent` records, including cache and thinking counters. Whole tokens. Older responses without accounting events are excluded |
| [Response contracts](guide.md#response-schemas-and-transformations) | Native schemas, `PromptedSchema`, `map` and async `then` with Froodi | Per conversation or per run. Supply a one-run handler again after interruptions |
| [Turn context](guide.md#turn-context) | Dynamic instructions, Froodi, agent, conversation and run options | Three variable scopes across delegations. Each turn gets a fresh context |
| [Plugins](guide.md#plugins) | Instructions, dynamic tools, cleanup handlers | The catalog refreshes before each model call. Resumption checks the tool source |
| [AgentSpec](guide.md#portable-agentspec) | Python exchange, tool binding, model selection in `AgentManifest` | Application-supplied configuration and credentials. Imported schemas return the raw text |
| [Human input](guide.md#human-input) | Text, choices, typed forms, bounded inbox and callback | In-process until answered, declined, cancelled or timed out |
| [Tasks](guide.md#tasks-and-checkpoints) | `Task`, events, progress, cancellation, expiry, owner-scoped checkpoints | Standalone or agent-bound. File resumption tested in a separate process |
| [Background agents](guide.md#background-agents) | Task IDs, events, progress, results, targeted cancellation and parent delivery | Stored events survive restart. Workers are never restarted automatically |
| [History selection](guide.md#history-selection) | Conversation filter, sliding window, token estimate and preview | Context targets keep related tools together. Full history stays in storage |
| [Compaction](guide.md#conversation-compaction) | Post-turn window or summary, budgets, usage and persistent boundary | Full journal retained. Python `compaction_verifier` checks resumable cuts |
| [Search](guide.md#search-tools) | DuckDuckGo, Tavily, Perplexity Search and Sonar | Local HTML and JSON, SDK requests, links, citations, images, limits and errors |
| [Skills](guide.md#local-skills) | `SkillsToolkit` and a plugin to read `SKILL.md` and resources | Local directories, name filtering, conflicts and link replacement. No remote installation or script execution |
| Tools | `#[tool]`, `Tool`, Froodi, Tower layers, limits, approvals and recovery | Rust checks input and result types. Missing tool dependencies surface at invocation |
| [Provider files](guide.md#provider-files) | `FilesApi`, ID input, media types and pagination | Six HTTP services with local fixtures. Downloads and references depend on provider and purpose |
| [OpenAI Decisions](guide.md#openai-decisions) | Probability, threshold, choice, scale, multiple questions, answer details and token counts | Local HTTP comparison with AG2. No tools or streaming |
| [Gemini Decisions](guide.md#gemini-decisions) | Probability, categories, scores, multiple fields and media | AG2 request and response comparison, incomplete answers and blocked requests. Gemini Developer API only |
| [Provider built-ins](guide.md#provider-built-in-tools) | Web, files, maps, images, MCP, tool search and retrieval | Seven HTTP adapters, separate observations and policy checks before transport |
| [Hosted execution](guide.md#provider-code-execution) | Code on five providers, OpenAI shell and containers | Local API fixtures cover expiry, file access, release retries and paired actions |
| Models | OpenAI Responses and Chat Completions, Anthropic, Gemini, Ollama, Mistral, xAI, Z.ai, DashScope, Vertex AI, Bedrock and TypeSafe | HTTP tests with local fixtures including SSE, NDJSON and AWS EventStream. Live models and accounts remain unverified |
| [SQLite](guide.md#sqlite-knowledge-storage) | `ag2-sqlite`, byte-oriented `KnowledgeStore`, version snapshots and transactions | Tested a Python database copy and a new Rust file, concurrent appends and rollback. Use UTF-8 for interchange |
| [Cross-conversation memory](guide.md#memory-across-conversations) | `KnowledgeConfig`, working memory, summaries, polling | Owner isolation, write failures and reuse tested. Coordinate writers across processes in the application |
| Storage | Memory, Unix files, Redis, Pub/Sub and JSONL logs | Use one conversation owner for ordinary turns. Atomic approval consumption specifically prevents duplicate decisions |
| Collaboration | Subagents, local `Hub`, four protocols, logging and replay | `Hub` agent registration accepts text output. A server for remote participants is pending |
| AG-UI | Axum router, typed events, media, client tools and approval interrupts | Thread history comes from the client. Outstanding approvals are local to the adapter |
| MCP | Client and `ask` server, stdio, Streamable HTTP, filters, approvals and conversations | Elicitation, client sampling and MCP Apps are pending |
| Compatibility | Requests, responses, tool calls and results | The baseline compares 15 events with Python including media and final tool replies. Timestamps and missing usage counts are normalized |
| [Interrupted conversations](guide.md#migrating-an-interrupted-conversation) | Preflight, partial tool batches and explicit recovery of external results | Four interruption points in each direction with Python. Pending approvals stay in the original conversation |
| Run events | Task start, completion, failure, cancellation, delegation and tool errors | Checks cover archival fidelity and decoding Rust events in Python. Use `capability` to opt in to publication. [Field mapping](guide.md#run-and-delegation-events) |

Unrecognized events are preserved as `Event::Unknown`. Execution stops at unsupported events. `PendingApproval` and additional provider metadata use Rust extensions. Try a copy of your own history before migrating it.

## Remaining work

Each item in the [roadmap](roadmap.md) links to an issue with acceptance criteria. GitHub lists [open issues](https://github.com/IvanKirpichnikov/ag2-rs/issues?q=is%3Aissue+is%3Aopen+label%3Aport-1.4.5) and [issues ready to start](https://github.com/IvanKirpichnikov/ag2-rs/issues?q=is%3Aissue+is%3Aopen+label%3Aport-1.4.5+label%3Aready-for-agent).

The `full` feature enables every available integration in this release. The packages have yet to be published to crates.io.
