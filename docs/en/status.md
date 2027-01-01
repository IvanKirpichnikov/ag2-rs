# AG2 1.4.5 port status

[Guide](guide.md) · [Русский](../ru/status.md) · [Upstream](https://github.com/ag2ai/ag2/tree/v1.4.5)

Version `0.1.0` is the first milestone. The workspace contains 24 packages with a shared version. The API targets Rust 2024 and Tokio. Only the differential check requires Python.

| Area | Available | Coverage boundary |
| --- | --- | --- |
| Agent | Conversations, typed responses per turn or conversation, streamed text, cancellation | Text, data, files, URLs, multimodal inputs and final tool replies |
| Tools | `#[tool]`, `Tool`, Froodi, Tower layers, limits, approvals and recovery | Rust checks input and result types. Missing tool dependencies surface at invocation |
| Models | OpenAI Responses and Chat Completions, Anthropic, Gemini, Ollama, Mistral, xAI, Z.ai, DashScope, Vertex AI, Bedrock and TypeSafe | HTTP tests with local fixtures including SSE, NDJSON and AWS EventStream. Live models and accounts remain unverified |
| Storage | Memory, Unix files, Redis, Pub/Sub and JSONL logs | Use one conversation owner for ordinary turns. Atomic approval consumption specifically prevents duplicate decisions |
| Collaboration | Subagents, local `Hub`, four protocols, logging and replay | `Hub` agent registration accepts text output. A server for remote participants is pending |
| AG-UI | Axum router, typed events, media, client tools and approval interrupts | Thread history comes from the client. Outstanding approvals are local to the adapter |
| MCP | Client and `ask` server, stdio, Streamable HTTP, filters, approvals and conversations | Elicitation, client sampling and MCP Apps are pending |
| Compatibility | Requests, responses, tool calls and results | 15 events compared with Python including media and final tool replies. Timestamps and missing usage counts are normalized |

Unrecognized events are preserved as `Event::Unknown`. Execution stops at unsupported events. `PendingApproval` and additional provider metadata use Rust extensions. Try a copy of your own history before migrating it.

## Remaining work

- Extend differential coverage to other event formats, errors, multimodal responses and interrupted calls.
- Extend provider support and port A2A and ACP, remote collaboration and observability integrations.
- Add real-time interfaces, voice workflows and the remaining user-facing tools from Python AG2.

The `full` feature enables every available integration in this release. The packages have yet to be published to crates.io.
