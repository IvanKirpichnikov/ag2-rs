# AG2 1.4.5 port to Rust

[Home](../../README.md) · [Guide](guide.md) · [Port status](status.md) · [Русский](../ru/roadmap.md)

**81 issues** · [31 completed](https://github.com/IvanKirpichnikov/ag2-rs/issues?q=is%3Aissue+label%3Aport-1.4.5+is%3Aclosed) · [50 open](https://github.com/IvanKirpichnikov/ag2-rs/issues?q=is%3Aissue+label%3Aport-1.4.5+is%3Aopen) · [27 ready to start](https://github.com/IvanKirpichnikov/ag2-rs/issues?q=is%3Aissue+label%3Aport-1.4.5+is%3Aopen+label%3Aready-for-agent)

The goal is to port the public workflows and persistence formats of [the `ag2` package in AG2 1.4.5](https://github.com/ag2ai/ag2/tree/v1.4.5/ag2). The Rust library runs without Python. Differential tests use Python as the reference. Compatibility with the older `autogen` API has not been assessed separately.

The checklist records the state of [revision `941d1ef`](https://github.com/IvanKirpichnikov/ag2-rs/tree/941d1ef) when the plan was written. Each entry links to one GitHub issue. Completed issues link to implementation evidence. Open issues list acceptance criteria and dependencies. Issue sizes vary, so counts do not measure feature parity.

## Where to start

Start with reproducible builds and CI checks (#32) and event compatibility (#33). Once #33 is complete, work can begin on interrupted conversation recovery (#34). The A2A server and client (#59, #60) can proceed independently.

Stages group work by area. Open dependencies determine the order. When closing an issue, update both checklists and the `ready-for-agent` label on newly unblocked work. [GitHub](https://github.com/IvanKirpichnikov/ag2-rs/issues?q=is%3Aissue+label%3Aport-1.4.5) has the current status.

| Stage | Completed | Open | Ready to start |
| --- | ---: | ---: | ---: |
| [1. Core, tools and offline testing](#1-core-tools-and-offline-testing) | 12 | 0 | 0 |
| [2. Model clients](#2-model-clients) | 11 | 0 | 0 |
| [3. Storage, collaboration and initial integrations](#3-storage-collaboration-and-initial-integrations) | 8 | 0 | 0 |
| [4. Compatibility and reproducible checks](#4-compatibility-and-reproducible-checks) | 0 | 6 | 5 |
| [5. Agent configuration, memory and background tasks](#5-agent-configuration-memory-and-background-tasks) | 0 | 10 | 6 |
| [6. Model capabilities and built-in tools](#6-model-capabilities-and-built-in-tools) | 0 | 9 | 6 |
| [7. Remote agents and client interfaces](#7-remote-agents-and-client-interfaces) | 0 | 13 | 5 |
| [8. Observability, evaluation and voice](#8-observability-evaluation-and-voice) | 0 | 9 | 4 |
| [9. Migration checks and release preparation](#9-migration-checks-and-release-preparation) | 0 | 3 | 1 |

## 1. Core, tools and offline testing

The agent runs on Tokio without Python. An `Agent` can be reused across conversations. Conversations own history and Froodi supplies dependencies. The baseline scenario compares 15 events with Python.

- [x] [#1 Set up the Rust workspace with optional integrations](https://github.com/IvanKirpichnikov/ag2-rs/issues/1)
- [x] [#2 Run conversations with typed replies](https://github.com/IvanKirpichnikov/ag2-rs/issues/2)
- [x] [#3 Stream events and cancel an AgentRun](https://github.com/IvanKirpichnikov/ag2-rs/issues/3)
- [x] [#4 Integrate Froodi with the agent lifecycle](https://github.com/IvanKirpichnikov/ag2-rs/issues/4)
- [x] [#5 Call Rust functions through Tool and `#[tool]`](https://github.com/IvanKirpichnikov/ag2-rs/issues/5)
- [x] [#6 Control tool concurrency, error visibility and Tower layers](https://github.com/IvanKirpichnikov/ag2-rs/issues/6)
- [x] [#7 Separate in-memory history, knowledge and event delivery](https://github.com/IvanKirpichnikov/ag2-rs/issues/7)
- [x] [#8 Approve calls and recover interrupted operations](https://github.com/IvanKirpichnikov/ag2-rs/issues/8)
- [x] [#9 Pass ordered attachments and return a final tool result](https://github.com/IvanKirpichnikov/ag2-rs/issues/9)
- [x] [#10 Resume a mixed batch with client tool results](https://github.com/IvanKirpichnikov/ag2-rs/issues/10)
- [x] [#11 Delegate to agents under shared budgets](https://github.com/IvanKirpichnikov/ag2-rs/issues/11)
- [x] [#12 Test offline conversations and compare 15 events with Python](https://github.com/IvanKirpichnikov/ag2-rs/issues/12)

## 2. Model clients

Each provider has its own crate and Cargo feature. These entries cover clients tested against local HTTP fixtures. Model support for media, tools and streaming varies.

- [x] [#13 Integrate OpenAI Responses and Chat Completions via ag2-openai](https://github.com/IvanKirpichnikov/ag2-rs/issues/13)
- [x] [#14 Integrate Anthropic Messages via ag2-anthropic](https://github.com/IvanKirpichnikov/ag2-rs/issues/14)
- [x] [#15 Integrate Gemini via ag2-gemini](https://github.com/IvanKirpichnikov/ag2-rs/issues/15)
- [x] [#16 Integrate Ollama via ag2-ollama](https://github.com/IvanKirpichnikov/ag2-rs/issues/16)
- [x] [#17 Integrate Mistral via ag2-mistral](https://github.com/IvanKirpichnikov/ag2-rs/issues/17)
- [x] [#18 Integrate xAI via ag2-xai](https://github.com/IvanKirpichnikov/ag2-rs/issues/18)
- [x] [#19 Integrate Z.ai via ag2-zai](https://github.com/IvanKirpichnikov/ag2-rs/issues/19)
- [x] [#20 Integrate DashScope via ag2-dashscope](https://github.com/IvanKirpichnikov/ag2-rs/issues/20)
- [x] [#21 Integrate Vertex AI via ag2-vertexai](https://github.com/IvanKirpichnikov/ag2-rs/issues/21)
- [x] [#22 Integrate Amazon Bedrock Converse via ag2-bedrock](https://github.com/IvanKirpichnikov/ag2-rs/issues/22)
- [x] [#23 Integrate TypeSafe Jev via ag2-typesafe](https://github.com/IvanKirpichnikov/ag2-rs/issues/23)

## 3. Storage, collaboration and initial integrations

State can survive a restart. The current `Hub` runs in process. Python interoperability checks cover MCP over stdio in both directions, plus AG-UI capabilities and text replies.

- [x] [#24 Persist history and knowledge on Unix filesystems](https://github.com/IvanKirpichnikov/ag2-rs/issues/24)
- [x] [#25 Back history, knowledge and Pub/Sub with Redis](https://github.com/IvanKirpichnikov/ag2-rs/issues/25)
- [x] [#26 Read segmented JSONL logs and expose scoped knowledge tools](https://github.com/IvanKirpichnikov/ag2-rs/issues/26)
- [x] [#27 Connect agents over four local Hub protocols](https://github.com/IvanKirpichnikov/ag2-rs/issues/27)
- [x] [#28 Replay channel state from the Hub write-ahead log](https://github.com/IvanKirpichnikov/ag2-rs/issues/28)
- [x] [#29 Consume MCP tools and serve ask over MCP](https://github.com/IvanKirpichnikov/ag2-rs/issues/29)
- [x] [#30 Serve AG-UI 1.0 events over Axum and SSE](https://github.com/IvanKirpichnikov/ag2-rs/issues/30)
- [x] [#31 Document setup and coverage in Russian and English](https://github.com/IvanKirpichnikov/ag2-rs/issues/31)

## 4. Compatibility and reproducible checks

Start with checks on a clean machine and fixtures for the event format. Then exercise recovery at tool-call boundaries and verify that completed operations never run twice.

- [ ] [#32 Run builds, tests and Rust 1.89 checks in CI](https://github.com/IvanKirpichnikov/ag2-rs/issues/32)
- [ ] [#33 Match lifecycle and error events with Python](https://github.com/IvanKirpichnikov/ag2-rs/issues/33)
- [ ] [#34 Resume interrupted conversations across Python and Rust](https://github.com/IvanKirpichnikov/ag2-rs/issues/34) · after #33
- [ ] [#35 Receive multimodal model output in full and as a stream](https://github.com/IvanKirpichnikov/ag2-rs/issues/35)
- [ ] [#36 Report usage by model, conversation and child agent](https://github.com/IvanKirpichnikov/ag2-rs/issues/36)
- [ ] [#37 Support PromptedSchema and custom response conversion](https://github.com/IvanKirpichnikov/ag2-rs/issues/37)

## 5. Agent configuration, memory and background tasks

The goal is to preserve behavior across runs. Applications can configure an agent, isolate conversations, manage history size and continue from a checkpoint.

- [ ] [#38 Resolve prompts and variables per turn](https://github.com/IvanKirpichnikov/ag2-rs/issues/38)
- [ ] [#39 Install plugins and resolve dynamic toolsets](https://github.com/IvanKirpichnikov/ag2-rs/issues/39) · after #38
- [ ] [#40 Build an agent from a portable AgentSpec](https://github.com/IvanKirpichnikov/ag2-rs/issues/40)
- [ ] [#41 Request free-form and structured human input](https://github.com/IvanKirpichnikov/ag2-rs/issues/41)
- [ ] [#42 Track Task progress, cancellation and checkpoints](https://github.com/IvanKirpichnikov/ag2-rs/issues/42)
- [ ] [#43 Run background agents and retrieve their results](https://github.com/IvanKirpichnikov/ag2-rs/issues/43) · after #42
- [ ] [#44 Assemble the model context with history and token policies](https://github.com/IvanKirpichnikov/ag2-rs/issues/44)
- [ ] [#45 Compact history while preserving replay boundaries](https://github.com/IvanKirpichnikov/ag2-rs/issues/45) · after #34, #44
- [ ] [#46 Add a SQLite knowledge store](https://github.com/IvanKirpichnikov/ag2-rs/issues/46)
- [ ] [#47 Maintain working and episodic memory across conversations](https://github.com/IvanKirpichnikov/ag2-rs/issues/47) · after #39, #44

## 6. Model capabilities and built-in tools

Extensions stay optional. Each crate documents supported operations and exercises its limits with local fixtures. Applications explicitly grant tools access to external resources.

- [ ] [#48 Manage provider files through FilesAPI](https://github.com/IvanKirpichnikov/ag2-rs/issues/48)
- [ ] [#49 Add Decisions to the OpenAI crate](https://github.com/IvanKirpichnikov/ag2-rs/issues/49)
- [ ] [#50 Add Decisions to the Gemini crate](https://github.com/IvanKirpichnikov/ag2-rs/issues/50)
- [ ] [#51 Expose provider-hosted retrieval, search and generation tools](https://github.com/IvanKirpichnikov/ag2-rs/issues/51)
- [ ] [#52 Manage provider-hosted code tools and containers](https://github.com/IvanKirpichnikov/ag2-rs/issues/52) · after #48
- [ ] [#53 Add DuckDuckGo, Tavily and Perplexity search tools](https://github.com/IvanKirpichnikov/ag2-rs/issues/53)
- [ ] [#54 Discover and load skills from a directory](https://github.com/IvanKirpichnikov/ag2-rs/issues/54) · after #39
- [ ] [#55 Constrain local filesystem, shell and code tools](https://github.com/IvanKirpichnikov/ag2-rs/issues/55)
- [ ] [#56 Run tools through optional sandbox backends](https://github.com/IvanKirpichnikov/ag2-rs/issues/56) · after #55

## 7. Remote agents and client interfaces

Each client or server can be checked against its Python AG2 counterpart. Bidirectional tests cover conversation identity, participant permissions and cancellation.

- [ ] [#57 Connect remote Hub participants over WebSocket](https://github.com/IvanKirpichnikov/ag2-rs/issues/57)
- [ ] [#58 Mirror tasks, checkpoints and participant roles in the Hub](https://github.com/IvanKirpichnikov/ag2-rs/issues/58) · after #42, #57
- [ ] [#59 Expose a Rust agent as an A2A 1.0 server](https://github.com/IvanKirpichnikov/ag2-rs/issues/59)
- [ ] [#60 Call an A2A 1.0 agent from Rust](https://github.com/IvanKirpichnikov/ag2-rs/issues/60)
- [ ] [#61 Add gRPC transport and A2A task notifications](https://github.com/IvanKirpichnikov/ag2-rs/issues/61) · after #59, #60
- [ ] [#62 Serve an agent to editors over ACP stdio](https://github.com/IvanKirpichnikov/ag2-rs/issues/62) · after #41
- [ ] [#63 Call local and remote ACP agents from Rust](https://github.com/IvanKirpichnikov/ag2-rs/issues/63) · after #41
- [ ] [#64 Expose MCP resources, templates and prompts](https://github.com/IvanKirpichnikov/ag2-rs/issues/64)
- [ ] [#65 Support MCP elicitation and client sampling](https://github.com/IvanKirpichnikov/ag2-rs/issues/65) · after #41
- [ ] [#66 Serve interactive MCP Apps resources and actions](https://github.com/IvanKirpichnikov/ag2-rs/issues/66) · after #64
- [ ] [#67 Stream task updates and input requests over AG-UI](https://github.com/IvanKirpichnikov/ag2-rs/issues/67) · after #41, #42
- [ ] [#68 Render A2UI updates and handle client actions](https://github.com/IvanKirpichnikov/ag2-rs/issues/68) · after #59
- [ ] [#69 Exchange messages with NLIP agents](https://github.com/IvanKirpichnikov/ag2-rs/issues/69)

## 8. Observability, evaluation and voice

Recorded events and fixtures let developers reproduce failures, compare agent variants and test voice interactions without external API calls.

- [ ] [#70 Watch events, repeated calls and token consumption](https://github.com/IvanKirpichnikov/ag2-rs/issues/70) · after #36
- [ ] [#71 Control model retries and early termination through Tower](https://github.com/IvanKirpichnikov/ag2-rs/issues/71)
- [ ] [#72 Export logs, metrics and OpenTelemetry traces](https://github.com/IvanKirpichnikov/ag2-rs/issues/72) · after #36
- [ ] [#73 Apply TealTiger governance to tool calls and outputs](https://github.com/IvanKirpichnikov/ag2-rs/issues/73)
- [ ] [#74 Run evaluation suites and compare agent results](https://github.com/IvanKirpichnikov/ag2-rs/issues/74) · after #36
- [ ] [#75 Evaluate pairs and attribute failures from traces](https://github.com/IvanKirpichnikov/ag2-rs/issues/75) · after #72, #74
- [ ] [#76 Build a voice pipeline with speech recognition and synthesis](https://github.com/IvanKirpichnikov/ag2-rs/issues/76)
- [ ] [#77 Run bidirectional LiveAgent audio sessions](https://github.com/IvanKirpichnikov/ag2-rs/issues/77)
- [ ] [#78 Chat with agents in a terminal](https://github.com/IvanKirpichnikov/ag2-rs/issues/78) · after #41

## 9. Migration checks and release preparation

Before release, verify installation from a separate application and rehearse migration on a copy of the history. Record live model results separately for each provider. Publishing to crates.io is a separate decision.

- [ ] [#79 Verify provider contracts with opt-in live model checks](https://github.com/IvanKirpichnikov/ag2-rs/issues/79)
- [ ] [#80 Rehearse application and history migration from Python to Rust](https://github.com/IvanKirpichnikov/ag2-rs/issues/80) · after #34, #40
- [ ] [#81 Verify downstream installation and prepare a compatibility report](https://github.com/IvanKirpichnikov/ag2-rs/issues/81) · after #32, #80
