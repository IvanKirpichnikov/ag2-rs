# AG2 for Rust guide

[Home](../../README.md) · [Port status](status.md) · [Roadmap and issues](roadmap.md) · [Русский](../ru/guide.md)

## Conversations and types

Use Rust 1.89 or newer. Construct an `Agent` once and clone it across handlers. Each `agent.ask` opens a fresh conversation. Continue with `reply.ask` or pass a stable ID to `agent.conversation_with_id`. Scope IDs to the user and project. Within one agent, turns on the same live conversation run in sequence.

By default `reply.content` is a `String`. Use `.response_schema::<Answer>()` on the agent or `reply.ask_as::<Answer>(...)` for a single turn. Derive `serde::Deserialize` and `schemars::JsonSchema` on your response struct. The raw text remains available in `reply.body`. Schema support varies across providers. A struct with required fields is a good starting point for external models.

In the [multiplication example](../../crates/ag2/examples/agent.rs) the model requests a tool call, receives the product and replies. The next turn returns a `u32`. For your own script, enable `testing` and use `ag2::testing::{Step, TestConfig}`. Each conversation starts at the beginning of the script. Use `.persistent()` to share one cursor. Inspect the requests received by the model via `.requests()`.

## History selection

Before each model call, `Assembler` applies policies from left to right to copies of events and instructions. The next iteration after tool execution starts from full history again. Trimming and `transparent` notes stay out of persistent history.

```rust
use ag2::{Assembler, ConversationPolicy, SlidingWindowPolicy, TokenBudgetPolicy};

let policies = Assembler::new()
    .policy(ConversationPolicy)
    .policy(SlidingWindowPolicy::new(24).transparent(true))
    .policy(TokenBudgetPolicy::new(2_000));
let preview = policies.assemble(&["Count".into()], &events).await?;
let messages = preview.messages()?;
let agent = agent.prompt("Count").assembler(policies);
```

- `ConversationPolicy` retains messages and tool events. The agent already filters telemetry before assembly. Add this step when inspecting an archive.
- `SlidingWindowPolicy` counts events, including individual calls and results. A cut that excludes a call drops its result too. If no message survives, the window widens to include the last message or its tool round. Separate local and client batches of the active round stay together.
- `TokenBudgetPolicy` works from the end. Each text part contributes one token per four characters by default, rounded down. Adjust this with `chars_per_token`. Image and audio inputs cost 1000, video and document inputs 2000, and a response file 1000. Individual dispatch records use an approximate compact representation that can differ for binary data and errors. The estimate excludes system instructions and schemas. The latest round can exceed the target. Use `Limits` to control spending.

`Agent::policy`, `RunOptions::policy` and `PluginSession::policy` add steps in that order. Custom implementations of `AssemblyPolicy` can read Froodi dependencies with `AssemblyContext::get` during execution. Standalone previews have no request scope. Inspect `TestConfig::requests()` for actual calls including schemas and settings. The [example](../../crates/ag2/examples/assembly.rs) prints the request after a two-tool round.

## Memory across conversations

Enable `knowledge`. Create one `KnowledgeConfig` per user with an `Arc<dyn KnowledgeStore>` and an ID from the authenticated application. Data lives under `/users/<id>`. Give conversations distinct IDs and authorize history access separately. Clones serialize working memory updates in one process. Coordinate independent writers for the same owner in the application.

```rust
use ag2::{Agent, knowledge::{AggregateStrategy, AggregateTrigger, KnowledgeConfig}};

let memory = KnowledgeConfig::new(store, &user_id)?
    .seed("/memory/working.md", "Use metric units.")?
    .aggregate(AggregateTrigger::on_end(), AggregateStrategy::working_memory(summary_model))
    .episodes(3, false);
let agent = Agent::new("desk", model).plugin(memory.plugin());
let mut changes = memory.subscribe("/memory").await?;
let reply = agent.ask("My preferred unit is km.").await?;
let paths = changes.poll().await?;
let next = agent.ask("Which unit should we use?").await?;
```

- On first use the plugin creates missing `SKILL.md` files and missing `seed` entries. Use `bootstrap(false)` to disable the default layout. Existing entries are preserved.
- Before a model request, `WorkingMemoryPolicy` reads `/memory/working.md` and `EpisodicMemoryPolicy` adds the last five summaries from `/memory/conversations/` in filename order. Use `episodes(n, transparent)` to set the limit and visibility notice. Disable either with `working_memory(false)` and `episodes(0, false)`. These entries become system instructions. Use trusted sources.
- Aggregation is opt-in. Add `AggregateStrategy::conversation_summary(model)` to save episodes. Each triggered strategy makes one tool-free request against the shared budget. `on_end` runs after a successful turn. `every_n_turns` counts logical turns and `every_n_events` detects crossings in work events. Suspended turns wait for completion. Failures emit `AggregationFailed` and the reply remains available. Custom stores should implement atomic `put`. Each strategy updates its file independently.
- Rust disables logging and tool exposure by default. `write_event_log(true)` writes JSONL after a turn. `expose_tool(true)` allows the model to read all files for the owner, including logs. `writable_under("/artifacts")?` enables mutations below the selected directory. The tool protects the root, `/log` and `/memory` from writes.
- `subscribe` takes a snapshot of a file or subtree. `poll` reports changed paths since the previous snapshot. `changed().await` waits for changes at the configured `poll_interval` (default 500 ms). Polling can coalesce intermediate writes. Call `close()` or drop the subscription.

The [offline example](../../crates/ag2/examples/memory.rs) and [Python check](../../tests/compatibility/compare_memory.py) compare three trigger schedules and the instructions sent in a new conversation.

## Conversation compaction

`Agent::compact` checks the thresholds after a successful turn. Exceeding either one triggers compaction. Zero disables a threshold. Incomplete calls, pending approvals and client handoffs leave the history intact.

```rust
use ag2::{CompactStrategy, CompactTrigger};

let chat = agent
    .compact(
        CompactTrigger { max_events: 80, max_tokens: 8_000, ..Default::default() },
        CompactStrategy::summarize(24, summary_model),
    )
    .conversation_with_id("trip")?;
let reply = chat.ask("Choose a destination").await?;
let original = chat.history().await?;
let active = chat.compacted_history().await?;
let boundary = chat.compaction_boundary().await?;
```

`CompactStrategy::tail_window(24)` keeps the last 24 conversation events, advancing the cut past a whole tool round if needed. If that leaves an empty context, the previous history stays in place. `summarize` also calls the selected model without tools and prepends a `CompactionSummary` to the remaining turns. Providers see the summary as a user message. The summarizer sees text, call arguments, public results and media type placeholders. Choose a provider appropriate for that data. Maintenance uses the same limits and appears in `UsageReport` under `compaction`.

`History` keeps the complete original journal. Compaction reduces model context while disk usage still reflects the full transcript. The boundary and summary use a separate key under `ag2-rs.compaction.`. Reopen the same ID with the same store and configure `compact` again. The runtime verifies the original prefix checksum before applying the boundary, ignoring stale summaries after a transcript replacement.

On a failed write the reply remains available, `reply.compaction` is `Some(CompactionOutcome::Failed)`, and subscribers receive `CompactionFailed`. History implementations should replace the boundary atomically. `Replay::actions()` reads outcomes in call order. `resumable_cuts()` returns offsets after complete batches in the validated transcript. Neither operation runs tools.

Run the [compaction example](../../crates/ag2/examples/compact.rs) with `cargo run -p ag2 --example compact`.

## Turn context

`RunOptions` configures the agent, a conversation handle or a single run. Each layer overrides only the fields it supplies. Here the first turn uses `ru` and 128 tokens, the second gets `it` and 512 tokens, and a fresh conversation starts with `en`.

```rust
use ag2::{Agent, RunOptions};

let agent = Agent::new("desk", model)
    .options(RunOptions::new().variable("lang", "en").max_output_tokens(512))
    .dynamic_prompt(&["lang"], |ctx| async move {
        let lang = ctx.variable("lang").and_then(|v| v.as_str()).unwrap_or("en");
        Ok(format!("Answer in {lang}"))
    });
let chat = agent.conversation()?.options(RunOptions::new().variable("lang", "it"));
let reply = chat.run("Hello")
    .options(RunOptions::new().variable("lang", "ru").max_output_tokens(128))?
    .result().await?;
let next = reply.ask("Ciao").await?;
```

`dynamic_prompt` receives the triggering `ctx.event`, earlier `ctx.instructions`, the output limit and only the named variables. Resolve services in Froodi's Request scope via `ctx.get::<Service>().await`. Fragments run in order once per run, including each new `reply.ask`. All model calls in a tool loop reuse the rendered text. `RunOptions::prompt` replaces static and dynamic instructions. Output schema guidance always comes last.

The [delegation example](../../crates/ag2/examples/context.rs) changes `ctx.variables` from a tool. `VariableScope::Local` stays with the parent, `Copied` passes an independent copy by default and `Shared` lets children update a common binding. Only the root can declare shared variables. Synchronize compound updates across parallel tools, for example through a Froodi service. Children retain their own model settings.

Each run starts with fresh bindings. Read final values through `reply.variables`. History omits variables and system instructions. Supply the desired options again when recovering. The prefixes `ag:` and `a2a:` are reserved. Build instructions and options from trusted data only. The model sees everything returned by the prompt callback.

## Plugins

Attach a plugin through `Agent::plugin` or enable it for one run with `RunOptions::plugin`. Return `Ok(None)` to skip a run. In the [example](../../crates/ag2/examples/plugins.rs), `lookup` is a function annotated with `#[tool]`.

```rust
use ag2::{Plugin, PluginSession, RunOptions};

let inventory = Plugin::new("inventory", |ctx| async move {
    if ctx.variables.get("catalog") != Some(true.into()) {
        return Ok(None);
    }
    Ok(Some(PluginSession::new()
        .prompt("Use inventory")
        .dynamic_tools(|ctx| async move {
            if ctx.variables.get("locked") == Some(true.into()) {
                return Ok(vec![]);
            }
            Ok(vec![lookup.into()])
        })
        .on_close(|status| async move { println!("{status:?}"); })))
});
let agent = agent.plugin(inventory);
let reply = agent.run("check")?
    .options(RunOptions::new().variable("catalog", true))?
    .result().await?;
```

- `PluginContext` exposes the current event, variables and Froodi Request services to trusted code. The `dynamic_tools` factory runs before each model request. Dispatch uses the exact catalog shown to the model. Variable changes during a batch take effect on the next request.
- Local agent tools and explicitly registered client tools take priority. Next comes the first plugin offering an ordinary tool, then the first discovered catalog, including MCP. Mark remote tools with `.discovered()`. The `agent.tool_schemas()` method returns the static part.
- Initializers run in registration order. Completion, failure, cancellation and interruption await the `on_close` handlers of successfully opened plugins in reverse order, after tools finish and before Request closes. For resources acquired before the initializer returns, use a Froodi service or a type with `Drop`.
- Choose a stable public plugin name. History records that name, the schema, discovery and approval flags in `ag2_rs_plugins`. Supply per-run plugins again on recovery or approval. A mismatch stops the run before consuming approval. History omits callback code and variable values.

## Portable AgentSpec

Python AG2 1.4.5 exports `AgentSpec.from_agent(agent).model_dump_json()` with four fields, `name`, `prompt`, `tool_names` and `response_schema`. Applications supply the model separately. Use `AgentManifest` to persist a model choice alongside the specification. It contains `agent` with the original spec and `model` with public `provider` and `name` fields.

```rust
use ag2::{AgentManifest, AgentSpec, ModelRef};

let spec: AgentSpec = serde_json::from_str(&python_json)?;
let agent = spec.to_agent(test_model.clone(), [multiply.into()])?;
let manifest = AgentManifest::from_agent(&agent)?;
let json = serde_json::to_string(&manifest)?;

let saved: AgentManifest = serde_json::from_str(&json)?;
let restored = saved.to_agent(
    |id| (id == &ModelRef::new("testing", "scripted")).then(|| test_model.clone()),
    [multiply.into()],
)?;
```

The [example](../../crates/ag2/examples/spec.rs) and [Python comparison](../../tests/compatibility/compare_spec.py) use a scripted model. In an application, resolve identifiers from an allowlist. HTTP settings, keys, Froodi services, variables and executable functions stay out of the document. Review the instructions and JSON Schema before sharing. They preserve literal values.

- `AgentSpec::from_agent` preserves the order of static instructions and registered tool names. Attach handlers, client and dynamic tools, plugins and `PromptedSchema` again when rebuilding.
- Like Python's `RawSchema`, the imported schema guides the provider. The response is a string with no local schema validation. Set `.response_schema::<Answer>()` for local typed validation.
- `serde_json::from_str` rejects unknown fields. `AgentSpec::load_json` skips them and returns `warnings` with paths and suggested corrections. Fields inside `json_schema` pass through unchanged.
- Supply only authorized tools. `SpecError::MissingTools` lists missing and available names. Unknown models and mismatched model identifiers have distinct errors.

## Response schemas and transformations

`response_schema::<T>()` sends the JSON schema as a native model option. For a provider that accepts instructions only, use `PromptedSchema::<T>::new()`. It appends the schema to the system message and leaves the request's `response_schema` empty. Use `.template("Return JSON matching {schema}")` for custom wording. Rust validates both modes during deserialization.

```rust
use ag2::{Agent, PromptedSchema, ResponseSchema};

let agent = Agent::new("desk", model).response(PromptedSchema::<u32>::new());
let parse_count = ResponseSchema::<String>::new().map(|text| {
    text.trim().parse::<u32>()
});
let reply = agent.ask_with("Return a number", parse_count).await?;
let next = reply.ask("One more number").await?;
```

`response` sets the agent's default. `ask_with` and `run_with` select a contract for one run. Here the first turn expects plain text and the next one returns to prompted JSON with a `data` field. `reply.body` retains the raw text and `reply.content` contains the converted value.

- `ResponseSchema::<Wire>::new().map(...)` describes `Wire` to the model. The handler returns `Result<T, E>`. The application type `T` only requires `Send + 'static`.
- For asynchronous processing use `.then(|value, ctx| async move { ... })`. Access Froodi services with `ctx.get::<Service>().await`, plus `ctx.body()`, `ctx.metadata` and `ctx.conversation_id` while the request scope is open. Call `.prompted()` after the transformation to put the `Wire` schema in the system message.
- After an approval, a client request or a restart, explicitly pass the same contract to the conversation's `approve_with`, `client_results_with`, `recover_with` or `resume_with`. History never stores executable handlers.

`Error::Response(e)` identifies the failure category and the JSON position when available. `Display` and `Debug` omit both the model text and application errors. Restrict access to `e.body()`, history and model events because they contain the original response. Validation failures do not trigger automatic retries.

Run the [four-turn example](../../crates/ag2/examples/responses.rs) with `cargo run -p ag2 --example responses`.

## Token usage

`reply.usage` provides the basic counters used for the current run's limits. `reply.usage_report` includes the individual calls made in this run, including those by child agents. Read the report from history to cover multiple turns.

```rust
let reply = chat.ask("Prepare a summary").await?;
let turn = &reply.usage_report;
let conversation = chat.usage_report().await?;
for (model, usage) in &conversation.by_model {
    println!("{model} {:?} {:?}", usage.prompt_tokens, usage.completion_tokens);
}
println!("{} calls", turn.records.len());
```

`UsageReport::from_events(&events)?` can combine transcripts. Each entry in `records` retains its original `event_id`, stage and available attribution. The `by_model`, `by_provider`, `by_kind`, `by_agent` and `by_conversation` maps include only known keys. The conversation ID identifies the source. A child's charge contributes to the parent's total under the same event ID.

As in AG2, the report counts only `UsageEvent` records. It ignores duplicates, streaming chunks, response copies and details inside legacy `subtask` rollups. Older transcripts with only `ModelResponse` lack original accounting IDs. Inspect each response with `event.usage_details()?`.

`UsageDetails` fields are optional. A sum remains `None` until a source reports a number. Rust preserves explicit zero even on an all-zero record, which Python skips. `total_tokens` is aggregated independently and can be partial. Input already includes cache reads and writes. Extended writes are a subset of cache writes. Output includes thinking tokens. A custom provider can set whole token counts using `ModelResponse::with_usage`.

Run the [delegation example](../../crates/ag2/examples/usage.rs) with `cargo run -p ag2 --example usage` without API credentials. The [Python comparison](../../tests/compatibility/compare_usage.py) checks matching calls on AG2 1.4.5.

## Client tools

Register schemas via `agent.client_tools([schema])?` and keep an explicit `agent.conversation()?`. On `Error::ClientToolsRequired(calls)`, forward those calls to the client. Local calls in the same batch have already completed. Submit the client responses with `conversation.client_results([(call.id, ToolResult::new("ok"))]).await?`. Include every pending ID in one batch. Duplicate submissions, missing answers and attempts to replace a local result fail.

Use `resume_run`, `approve_run` or `client_results_run` to subscribe before continuing. Inspect `reply.metadata` for the final model or tool metadata.

## Attachments and tool results

`ask`, `ask_as` and `run` accept a string, a single `Input` or an ordered array of inputs. Use `Vec<Input>` for a dynamic list. This example reads bytes from a trusted source.

```rust
use ag2::Input;

let bytes = tokio::fs::read("chart.png").await?;
let reply = agent.ask([
    Input::text("What changed on this chart?"),
    Input::image(bytes, "image/png"),
    Input::data(serde_json::json!({"units":"km"})),
]).await?;
```

`Input::url` passes the URL to the provider without fetching it locally. `Input::file_id` references a previously uploaded file. Inline attachment bytes become part of the persisted history and can increase its size considerably. When writing a provider, consume `Message.parts` or use `Message.content` if the list is empty.

| Client | Examples of supported inputs |
| --- | --- |
| OpenAI Responses and Chat | Images, WAV and MP3, documents and file IDs. Responses also accepts document URLs |
| Anthropic | JPEG, PNG, GIF, WebP, PDF, UTF-8 plain text, image and document URLs, file IDs |
| Gemini | Inline bytes including audio and video, URLs and file IDs |
| Ollama | Inline images in user messages |

Individual models may accept fewer inputs. Adapters reject unsupported kinds before sending the request. To return attachments from a tool, use `Input` or `ToolResult::new([Input::text("Map"), Input::image(bytes, "image/png")])`. To end the turn without another model request, return `ToolResult::finish("Done")`. The agent records every result from the batch.

For numbers, lists and other non-object outputs the agent requests an AG2-style `{"data": ...}` envelope and exposes the typed value directly in `reply.content`.

## Provider files

`Provider::files()` returns a `FilesApi` using the client's endpoint, credentials and timeout. Check `capabilities()` for supported operations. Upload bytes with `FileUpload::new("note.txt", bytes)` or read a file into memory with `from_path`. Set `media_type` explicitly or use the filename-based default.

```rust
use ag2::{Agent, FileUpload, Input, Provider, config::OpenAIResponsesConfig};

let model = OpenAIResponsesConfig::new(model_name);
let files = model.files();
let upload = FileUpload::from_path("report.pdf").await?.purpose("user_data");
let remote = files.upload(upload).await?;
let result = async {
    Agent::new("desk", model)
        .ask([Input::text("Summarize"), remote.input()?])
        .await
}.await;
let cleanup = remote.delete(&files).await;
let reply = result?;
cleanup?;
```

The example requests deletion even on a model error. If the task is cancelled or the process exits, the owner must arrange cleanup. Retain the ID for `files.delete(id)`. A deleted reference may prevent replaying a conversation.

| Client | Upload, list and delete | Read and model input |
| --- | --- | --- |
| [OpenAI](https://developers.openai.com/api/reference/resources/files/methods/create) Chat and Responses | All three, AG2 defaults to `assistants` | `read` retrieves metadata and content. Use `user_data` for PDF input in Responses |
| [Anthropic](https://platform.claude.com/docs/en/build-with-claude/files) | All three | File ID input. Downloads depend on `downloadable` |
| [Gemini](https://ai.google.dev/api/files) | All three, two-stage upload | Reference by `files/…` name. If `PROCESSING`, refresh the list later. Downloads require `downloadUri`. Byte and key transfers require the same scheme, host and port |
| [Mistral](https://docs.mistral.ai/api/endpoint/files) | All three, defaults to `ocr` | Metadata and content. File ID input for `ocr` |
| [xAI](https://docs.grok.com/developers/files/managing-files) | All three | Metadata and content. Requests with file IDs use [Responses](https://docs.grok.com/developers/files) |
| [Z.ai](https://github.com/ag2ai/ag2/blob/v1.4.5/ag2/config/zai/files.py) | Defaults to `batch`. Supply `knowledge_id` for `retrieval`. Listing merges available `batch`, `fine-tune` and `voice-clone-input` categories | Read `batch` files. No file ID input |
| Ollama, Vertex AI, Bedrock, DashScope, TypeSafe | All `FilesApi` operations unavailable | Local error before networking |

`files.list().await?` follows pages. `remote.read(&files).await?` returns bytes with the name and MIME type when known. For references created by `remote.input()?`, the client checks the provider and known expiration on dispatch. Manually supplied `Input::file_id` values may lack this information. The service enforces permissions, purpose and retention independently. [Local HTTP tests](../../crates/ag2/tests/files.rs) require no provider accounts.

## Multimodal replies

`reply.parts` holds the last response as ordered `Input` values. `reply.body` concatenates the text without separators. An image-only reply has an empty text projection. Pass all or some of the parts to the next turn.

```rust
use ag2::Part;

for (index, input) in reply.parts.iter().enumerate() {
    match &input.part {
        Part::Binary(b) => println!("{index} {} {} bytes", b.media_type, b.data.len()),
        Part::Url { .. } => println!("{index} {:?}", input.media_type()),
        _ => {}
    }
}
let next = reply.ask(reply.parts.clone()).await?;
```

Read `Event::TextDelta` and `Event::PartDelta` from an `AgentRun` subscription with `event.output_parts()?`. The closing `Event::ModelResponse` contains the complete output. Treat it as the final snapshot to avoid duplicating deltas. Direct provider calls can use `DeltaSink::parts_channel` for all parts or `DeltaSink::channel` for text only.

| Client | Local HTTP test coverage |
| --- | --- |
| Gemini and Vertex AI | Inline bytes, MIME types, links, part signatures and order on the next request |
| OpenAI Responses and Chat | Final image after previews, fragmented audio and transcripts in metadata |
| Mistral | A generated image URL without a download. Calls already executed on the server stay out of local tool dispatch |
| Anthropic and Bedrock | Text block boundaries |

For OpenAI and xAI Responses, text following an image preview waits for the finished image. Conflicting types, IDs or arguments at the same index cause an error before any tools run. Subscribers can still have earlier text deltas. Use the completed response to make decisions.

AG2 1.4.5 stores text in `MultipartModelMessage` and bytes in `files`. The `message.metadata.ag2_rs_parts` field preserves interleaving and URLs across Python round trips. Without it, the reader returns text in source order followed by the files. Signed URLs may expire. Protect them like other private conversation data. Malformed Base64, missing files and interrupted streams produce errors. Envelope validation does not inspect the actual media format.

Run [the example](../../crates/ag2/examples/media.rs) with `cargo run -p ag2 --example media`. It checks the same reply in buffered and streaming modes, reads the archive and sends the next turn without API credentials.

## Local skills

Enable `skills` to read [Agent Skills](https://agentskills.io/specification) from application-selected directories. Each skill occupies a directory such as `report/SKILL.md`. Start the file with a YAML header between `---` lines containing `name` and a brief `description`, followed by Markdown instructions.

```rust
use ag2::{Agent, Provider, tools::{SkillsToolkit, skills::{LocalRuntime, SkillError}}};

async fn editor<P: Provider>(model: P) -> Result<Agent<String, P>, SkillError> {
    let skills = SkillsToolkit::from_runtimes([
        LocalRuntime::new("shared/skills"),
        LocalRuntime::new(".agents/skills"),
    ]).await?;
    let allowed = skills.select(&["report"])?;
    Ok(Agent::new("editor", model).plugin(allowed.plugin()))
}
```

For a single directory use `SkillsToolkit::discover(path).await?`. Use `search` for case-insensitive name and description matching. `select` restricts both advertised names and runtime lookup. The last `LocalRuntime` wins name conflicts. Inside each runtime the main directory takes precedence over `extra_path`. Missing directories yield an empty list. By default the loader skips malformed entries and uses the directory name for an omitted name. `.strict()` requires a matching name and fails on invalid metadata.

Use `.tools(skills)` to expose `list_skills`. The plugin embeds the same catalog in the system prompt. The model sees names, descriptions and `SKILL.md` paths. An empty plugin contributes nothing. `load_skill` retrieves instructions and `read_skill_resource` is available only for catalogued resources. Repeat discovery after a metadata change. Instructions and resources are read from disk on each call.

Choose trusted directories free of secrets. Discovery skips hidden files, `scripts/`, symlinks and, on Unix, files with multiple hard links. Each component opens [relative to its parent directory](https://docs.rs/cap-fs-ext/latest/cap_fs_ext/trait.DirExt.html). Headers have a 64 KiB limit and instructions a 1 MiB limit. Discovery lists up to 50 resources at a depth of up to 32 directories. Reads return up to 100,000 characters. The [example](../../crates/ag2/examples/skills.rs) and [Python comparison](../../tests/compatibility/compare_skills.py) use temporary directories.

## Search tools

Enable the feature for the service you need. Each package provides an ordinary `Tool` with a single `query` argument. For example, with `tavily` the application can offer a news search and limit it to three links.

```rust
use ag2::{Agent, Provider, tools::{TavilySearchTool, tavily::{TavilyOptions, Topic}}};

fn researcher<P: Provider>(model: P) -> Agent<String, P> {
    let news = TavilySearchTool::new()
        .options(TavilyOptions { topic: Some(Topic::News), ..Default::default() })
        .max_results(3);
    Agent::new("desk", model).tool(news)
}
```

| Feature | Tool | Source and result |
| --- | --- | --- |
| `duckduckgo` | `DuckDuckSearchTool` | [DuckDuckGo HTML](https://duckduckgo.com/duckduckgo-help-pages/features/non-javascript) without a key. Up to five links with titles and snippets by default, using `us-en` and `Moderate` for [region and safe search](https://duckduckgo.com/duckduckgo-help-pages/settings/params/). The page markup can change. A challenge stops the search. |
| `tavily` | `TavilySearchTool` | [Tavily Search](https://docs.tavily.com/documentation/api-reference/endpoint/search) uses `TAVILY_API_KEY`. Results include scores and optionally raw content, an answer and image URLs. |
| `perplexity` | `PerplexitySearchToolkit` | `PERPLEXITY_API_KEY`. Use `.search()` for [ranked links](https://docs.perplexity.ai/api-reference/search-post), `.answer()` for a Sonar answer with citations and separate image parts, or `.tools(kit)` for both. |

Set the credential in the environment or with `.api_key(...)`. Supply the base URL and HTTP client from trusted configuration only. Resolve run variables in `.options_with(|vars, options| ...)`. For direct access use `.run("rust").await`. On `SearchError::RateLimited`, `retry_after` holds the delay in seconds if the service supplied one. The tool does not retry automatically.

Like [AG2 1.4.5](https://github.com/ag2ai/ag2/tree/v1.4.5/ag2/tools/search), Sonar sends a synchronous request to `/chat/completions`. Perplexity [translates these requests to its Agent API](https://docs.perplexity.ai/docs/agent-api/migrate-from-sonar/overview). For Sonar, `.max_results(...)` caps only the returned list of pages to preserve citation numbering. The [local example](../../crates/ag2/examples/search.rs) and [Python comparison](../../tests/compatibility/compare_search.py) run offline.

## Provider built-in tools

Enable the provider feature, for example `openai`. Register the tool on the concrete configuration before creating an agent or a `DynProvider`. Each call using this configuration carries the declarations, including subsequent rounds.

```rust
use ag2::{Agent, Error, Provider, builtin::WebSearchTool, config::OpenAIResponsesConfig};

async fn sources(model: &str) -> Result<(), Error> {
    let provider = OpenAIResponsesConfig::new(model).builtin(WebSearchTool {
        allowed_domains: vec!["docs.rs".into()],
        ..Default::default()
    })?;
    let reply = Agent::new("desk", provider).ask("Find the Tokio docs").await?;
    for action in reply.builtin_results {
        println!("{} ({}): {} parts", action.name, action.id, action.result.parts.len());
    }
    Ok(())
}
```

The table covers adapter support based on [AG2 1.4.5](https://github.com/ag2ai/ag2/tree/v1.4.5/ag2/tools/builtin). Availability also depends on the selected model, account and region.

| API | `ag2::builtin` | Options and result |
| --- | --- | --- |
| [OpenAI Responses](https://developers.openai.com/api/docs/guides/tools-web-search) | `WebSearchTool`, `FileSearchTool::OpenAI`, `ImageGenerationTool`, `McpServerTool`, `ToolSearchTool` | Allowed domains and source URLs. [Vector stores](https://developers.openai.com/api/docs/guides/tools-file-search) return snippets and scores with `include_results`. The [image](https://developers.openai.com/api/docs/guides/tools-image-generation) is in the corresponding response’s `parts` at `output_part`. |
| [Anthropic Messages](https://platform.claude.com/docs/en/agents-and-tools/mcp-connector) | `WebSearchTool`, `WebFetchTool`, `McpServerTool`, `ToolSearchTool` | Use caps, domain filters, URLs, text or PDF. `use_cache` requires 20260309 or later, `response_inclusion` requires 20260318. MCP supports allowlists or blocklists. |
| [Gemini](https://ai.google.dev/gemini-api/docs/file-search) | `WebSearchTool`, `WebFetchTool`, `GoogleMapsTool`, `FileSearchTool::Gemini` | [URL Context](https://ai.google.dev/gemini-api/docs/url-context) takes no options. Maps accepts coordinates and a widget. Use `store_names` for file search with filters and page numbers, separately from other built-ins. |
| [Vertex AI](https://cloud.google.com/vertex-ai/generative-ai/docs/grounding/grounding-with-google-maps) | `WebSearchTool`, `WebFetchTool`, `GoogleMapsTool` | Domain exclusions for search. Results include URLs, titles and place IDs. |
| [xAI Responses](https://docs.grok.com/developers/tools/web-search) | `WebSearchTool`, `XSearchTool`, `McpServerTool` | Up to five domains or 20 [X handles](https://docs.grok.com/developers/tools/x-search) without @, dates, source links and citations. |
| [Z.ai](https://docs.z.ai/api-reference/llm/chat-completion) | `WebSearchTool`, `RetrievalTool` | Context size and links from `web_search`. Knowledge retrieval by `knowledge_id` may return only the answer text. |
| [Mistral Chat](https://github.com/ag2ai/ag2/blob/v1.4.5/ag2/config/mistral/mistral_client.py) | `ImageGenerationTool` | No options. The client returns the image URL and leaves downloading to the application. |

Other configurations, including OpenAI Chat Completions and Decisions, reject `.builtin(...)`. Checks before HTTP cover the tool type, option combinations, overrides in `extra_body` and references to this round’s functions. For [tool search](https://developers.openai.com/api/docs/guides/tools-tool-search), list registered functions in `ToolSearchTool.defer`. The service discovers functions. Invoking a selected function still goes through local checks and approval.

Only connect a trusted HTTPS [remote MCP](https://developers.openai.com/api/docs/guides/tools-connectors-mcp) server. The provider receives credentials and can invoke tools without local approval. OpenAI uses `require_approval: never`. Set a nonempty `allowed_tools` to restrict access. All server tools are available by default. Local tool-call limits do not cover provider actions.

Read `builtin_results` for one model response on `ModelResponse` or all rounds of a run on `AgentReply`. History records paired call and result observations. Replaying these observations cannot invoke local functions. Returned content, arguments and retrieved documents can be sensitive. The [loopback checks](../../crates/ag2/tests/builtin.rs) and [Python comparison](../../tests/compatibility/compare_builtins.py) need no paid credentials.

## Provider code execution

Pass `ag2::builtin::CodeExecutionTool::Auto` to `.builtin(...)?`. The service executes the code. Read `builtin_results` for commands, stdout, stderr and files where supported. The assistant’s answer stays in `body`.

| Provider | Tool | Result |
| --- | --- | --- |
| [OpenAI Responses](https://developers.openai.com/api/docs/guides/tools-code-interpreter) | Interpreter with an automatic or selected container | Logs, images, container ID and file citations from annotations |
| [OpenAI Responses shell](https://developers.openai.com/api/docs/guides/tools-shell) | `ShellTool::default()`, `ShellTool::Auto { allowed_domains }` or `container.shell()?` | Outputs paired by `call_id`, exit code or timeout. Subscribers see `ShellCommandChunk` and `ShellOutputChunk` only during execution |
| [Anthropic](https://platform.claude.com/docs/en/agents-and-tools/tool-use/code-execution-tool) | `Auto` or `CodeExecutionTool::Anthropic(version)` | Output, return code, errors, files and container details in `reply.metadata["container"]` |
| [Gemini](https://ai.google.dev/gemini-api/docs/code-execution) and Vertex AI | `Auto` | Code, language, outcome and output |
| [xAI Responses](https://docs.grok.com/developers/tools/code-execution) | `Auto` | Code and any outputs the service returns |

### OpenAI containers

`ag2-openai` provides [container management](https://developers.openai.com/api/reference/resources/containers/methods/create). Enable the `openai` feature on `ag2`. Live containers and model calls may incur charges.

```rust
use ag2::{Agent, Error, Provider, config::{OpenAIResponsesConfig, containers::*}};

async fn report(provider: OpenAIResponsesConfig) -> Result<String, Error> {
    let manager = provider.containers();
    let mut owned = manager.create(CreateContainer {
        expires_after: Some(ExpiresAfter { minutes: 20 }),
        memory_limit: Some(MemoryLimit::Gb4),
        ..CreateContainer::new("workspace")
    }).await?;
    let result = async {
        let model = provider.builtin(owned.code_interpreter()?)?;
        let reply = Agent::new("analyst", model).ask("Compute 6 * 7").await?;
        for file in ContainerFile::citations(&reply.parts)? {
            let bytes = owned.download(&file).await?;
            println!("{} bytes", bytes.data.len());
        }
        Ok(reply.body)
    }.await;
    owned.release().await?;
    result
}
```

`create` returns the owner. Call `release().await` explicitly and retry on the same handle if deletion fails. Dropping a handle never deletes a remote resource. Use `manager.select(id).await?` to borrow an existing container for execution and file access. Only the owner can release it.

`info().expires_at()` estimates expiration in Unix seconds based on the last known activity. `refresh().await` updates status and expiry. `files().await` reads all pages and `download` checks the container ID. Keep history private because it can contain source code, execution output and filenames.

Run the [loopback example](../../crates/ag2/examples/managed_code.rs) with `cargo run -p ag2 --features openai --example managed_code`. The [tests](../../crates/ag2/tests/managed_code.rs) and [AG2 comparison](../../tests/compatibility/compare_containers.py) need no paid accounts.

## Providers

Pass a model name to a constructor in `ag2::config`, for example `OllamaConfig::new("my-model")`. Use `.base_url(...)` to select a custom endpoint and `.streaming(true)` for streamed text. Only select trusted endpoints because requests can include credentials and conversation history.

| Package | Configuration | Environment |
| --- | --- | --- |
| `ag2-openai` | `OpenAIResponsesConfig`, `OpenAICompletionsConfig`, [`OpenAIDecisionsConfig`](#openai-decisions) | `OPENAI_API_KEY` |
| `ag2-anthropic` | `AnthropicConfig` | `ANTHROPIC_API_KEY` |
| `ag2-gemini` | `GeminiConfig`, [`GeminiDecisionsConfig`](#gemini-decisions) | `GEMINI_API_KEY` or `GOOGLE_API_KEY` |
| `ag2-ollama` | `OllamaConfig` | Local use needs no key. `OLLAMA_API_KEY` is optional |
| [`ag2-mistral`](https://docs.mistral.ai/api/endpoint/chat) | `MistralConfig` | `MISTRAL_API_KEY` |
| [`ag2-xai`](https://docs.grok.com/developers/rest-api-reference/inference/chat-completions) | `XAIConfig` | `XAI_API_KEY` |
| [`ag2-zai`](https://docs.z.ai/api-reference/llm/chat-completion) | `ZAIConfig` | `ZAI_API_KEY` |
| [`ag2-dashscope`](https://www.alibabacloud.com/help/en/model-studio/qwen-api-via-dashscope) | `DashScopeConfig` | `DASHSCOPE_API_KEY` |
| [`ag2-vertexai`](https://docs.cloud.google.com/vertex-ai/generative-ai/docs/reference/rest/v1/projects.locations.publishers.models/generateContent) | `VertexAIConfig` | `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION`, `GOOGLE_OAUTH_ACCESS_TOKEN` |
| [`ag2-bedrock`](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html) | `BedrockConfig` | `AWS_REGION`, [`AWS_BEARER_TOKEN_BEDROCK`](https://docs.aws.amazon.com/bedrock/latest/userguide/api-keys-use.html) |
| [`ag2-typesafe`](https://github.com/typesafe-docs/typesafeai/blob/main/docs/09-api-reference.md) | `TypeSafeConfig` | `TYPESAFE_API_KEY` |

For classification use `TypeSafeConfig::default()`, `.prompt("Is this urgent?")` and `.response_schema::<bool>()`. A struct with documented fields (`///`) asks multiple questions together. The adapter also handles string enums, numbers constrained to 0 through 1, documented score levels and `BoundingBox` with a PNG or JPEG. TypeSafe does not run tools or stream output.

Each provider has a separate feature. For example, `features = ["mistral"]` selects `ag2-mistral`. Mistral accepts images, documents and file IDs. xAI uses HTTP Chat Completions with text and user images and Responses for file IDs. Z.ai uses JSON mode with the requested schema in the system prompt. It accepts text and JSON data and supports `.thinking(false)` and `.tool_stream(true)`. DashScope uses the native multimodal API for text and images. Pass your workspace and region URL up to and including `/api/v1` via `.base_url(...)`.

Vertex AI accepts `.project(...)`, `.location("global")` and `.access_token(...)`. For long-running services provide `.token_source(|| async { ... })` returning `Result<String, ag2::Error>` to refresh tokens using your auth client. Include the API version when setting `.base_url(...)`.

Bedrock requires a region via `.region(...)`, `AWS_REGION` or `AWS_DEFAULT_REGION`. For [SigV4 signing](https://docs.rs/aws-sigv4/latest/aws_sigv4/http_request/) pass an AWS SDK provider via `.credentials_provider(...)`. Otherwise the client checks for a Bedrock API key, then `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and optional `AWS_SESSION_TOKEN`. Use the SDK provider to resolve AWS profiles or roles. With `.streaming(true)` the client reads binary [ConverseStream](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_ConverseStream.html) frames. It accepts inline images, documents and videos.

Use `DynProvider::new` to select a provider at runtime. A custom client implements `Provider` and sends text chunks through `DeltaSink`.

## OpenAI Decisions

OpenAI Decisions, Gemini Decisions and TypeSafe distinguish a scalar from a named struct with one field called `data`. The struct keeps the question name `data`. A scalar uses `answer`. When importing a scalar from a Python `AgentSpec`, set the question in `response_schema.description`. The JSON wrapper instructions on `data` stay out of the question. Exporting the specification preserves the original schema. Rust reserves the schema title `ag2::Embedded` for newly generated scalar envelopes.

With the `openai` feature, the output type determines the questions sent to `POST /v1/decisions`. This example checks whether a customer is asking for a refund.

```rust
use ag2::{Agent, config::OpenAIDecisionsConfig};

let model = OpenAIDecisionsConfig::default().boolean_threshold(0.7);
let desk = Agent::new("desk", model).prompt("Is this a refund request?");
let reply = desk.ask_as::<bool>("Please return my payment").await?;
let refund = reply.content;
let details = &reply.metadata["answers"];
```

A `bool` is true at or above the threshold (0.5 by default). A number bounded by 0 and 1 returns the probability itself. A string enum defines a choice. For a scale, use consecutive integer values starting at zero and give each level a `const` and `title` in JSON Schema `oneOf`. Scores round to the nearest level with ties going to the even level.

For multiple questions, use a flat struct with up to 400 required fields. Use `///` comments to ask each field's question and describe enum variants. The [example](../../crates/providers/ag2-openai/examples/openai_decisions.rs) covers all four forms. Read the answer details or a map keyed by field name from `metadata["answers"]` and token counts from `usage_report.total`.

`question_instructions` extends the shared prompt. Use `question_parts` to add hosted images to a question. Message inputs accept text, JSON as text and inline images. Tools and streaming are unavailable. Unsupported schemas fail before sending the request. An unknown label or a model refusal returns an error. The [AG2 comparison](../../tests/compatibility/compare_openai_decisions.py) runs locally without a key.

## Gemini Decisions

With the `gemini` feature, use `GeminiDecisionsConfig` for the Gemini Developer API. The default model is `gemini-decision-1`. Each call sends one `POST /v1beta/decisions` request.

```rust
use ag2::{Agent, config::GeminiDecisionsConfig};

let model = GeminiDecisionsConfig::default()
    .boolean_threshold(0.75)
    .descriptions([("true", "The receipt is visible."), ("false", "No receipt.")]);
let desk = Agent::new("desk", model).prompt("Has the customer sent a receipt?");
let reply = desk.ask_as::<bool>("I lost my receipt").await?;
let probability = &reply.metadata["answers"]["noul"];
```

Use the same output types as [OpenAI Decisions](#openai-decisions). Gemini scores select the most probable level. If no valid level has a probability, the score rounds to the nearest level. The [example](../../crates/providers/ag2-gemini/examples/gemini_decisions.rs) covers four question shapes and mixed inputs. Up to 1000 field names are supported, each made of 1–64 ASCII letters, digits, `_` or `-`. Choices and scales accept 2 to 255 options.

Messages carry text, JSON, images, audio, video and PDF in order. HTTPS URLs and Gemini Files uploads need a matching filename extension. Upload files with `GeminiConfig::files()`. Answers are matched by field name. Missing fields, type mismatches and blocked input return errors. Streaming and tools are unavailable. The [AG2 comparison](../../tests/compatibility/compare_gemini_decisions.py) uses local responses.

## Streaming

Subscribe before starting the run. A full `Wait` queue pauses the publisher, so drain the queue while the agent runs. This snippet fits inside an async function returning `Result<(), ag2::Error>` with the `testing` feature enabled.

```rust
use ag2::{Agent, Event, OverflowPolicy, testing::{Step, TestConfig}};

let model = TestConfig::new([Step::Stream(vec!["Hello".into(), "!".into()])]);
let agent = Agent::new("demo", model);
let mut run = agent.run("Start")?;
let mut events = run.subscribe(8, OverflowPolicy::Wait).await?;
run.start();
while let Some(event) = events.recv().await {
    if let Event::TextDelta(text) = event {
        print!("{text}");
    }
}
let reply = run.result().await?;
assert_eq!(reply.body, "Hello!");
reply.conversation.close().await;
```

`run.subscribe` receives events for one run and ends after the queue drains. `conversation.subscribe` stays active across turns. `DropNewest` counts skipped events in `missed()`. `Error` reports delivery failures. Dropping `AgentRun` requests cancellation. Use `cancel().await` to wait for cleanup or `detach()` to obtain a background task handle.

## AG-UI

Use `ag2::ag_ui::AGUIStream::new(agent).router()` for an Axum endpoint. GET returns capabilities and POST emits [AG-UI events](https://docs.ag-ui.com/concepts/events) via SSE. The loopback demo uses a scripted agent. Start the server and run the request in a second terminal.

```bash
cargo run -p ag2 --features ag-ui --example ag_ui
```

```bash
curl -N http://127.0.0.1:8080/ -H 'Content-Type: application/json' \
  -d '{"threadId":"t","runId":"r","protocolVersion":"1.0","messages":[{"role":"user","id":"u","content":"Hi"}]}'
```

Send the full transcript on each new turn. Each ordinary run uses a private history. To finish a client tool, include the assistant call and the matching tool message in the next request. Local calls are never replayed from incoming history. Dropping the stream cancels an active model call. The adapter sends the incoming state as a snapshot and treats context and client system instructions as user data by default.

Authenticate clients before exposing this endpoint. Use separate instances across trust domains. Only enable `.trusted_prompts(true)` for trusted instruction authors and `.client_approvals(true)` for clients authorized to approve server tools. To answer an interrupt, submit another run with the same thread, a new run ID, `messages: []` and `"resume":[{"interruptId":"…","status":"resolved","payload":true}]`. Use `false` to deny. Approval IDs are single use. By default the adapter holds up to 256 interrupted turns for 15 minutes and checks expiry on access.

With `ag2[ag-ui]==1.4.5` installed, run `python3 tests/compatibility/compare_ag_ui.py` to validate the Rust events with the Python SDK.

## MCP

The `mcp` feature enables `ag2-mcp`, built on the [official SDK](https://github.com/modelcontextprotocol/rust-sdk). The [example](../../crates/ag2/examples/mcp.rs) launches another agent as a child process and calls it over stdio. Run `cargo run -j 1 -p ag2 --features mcp --example mcp -- --serve` to start just the server. Reserve stdout for protocol messages.

To connect an existing agent to a trusted HTTP endpoint in async code, load its tools once.

```rust
use ag2::mcp::McpToolkit;

let tools = McpToolkit::http("http://127.0.0.1:8000/mcp")
    .allowed_tools(["lookup", "search"])
    .prefix("docs_")
    .connect().await?;
let agent = agent.tools(tools.clone());
```

`connect` loads the full catalog. `allowed_tools` and `blocked_tools` match original names. The model sees `docs_lookup` and the server receives `lookup`. Local definitions win over remote tools. The first server wins among remote tools. Call `approval_required()` before `connect` to gate the whole catalog. Use `tools.close().await` when done to disable every clone.

The client opens a separate session for each invocation. For stdio, supply `McpToolkit::stdio` with a `tokio::process::Command` factory using fixed arguments and a restricted environment. By default the client sends `initialize`. Use `auto_discover()` to try `server/discover` first. Default limits are 30 seconds per operation, 1 MiB per message and 1000 catalog pages.

`McpServer::new(agent)` exposes an `ask` tool with required `message` and optional `context`. In handshake mode a session shares conversation history. In modern mode, pass the previous result's `_meta["ai.ag2/conversation"]` as `conversation` to continue. The server stores up to 1024 conversations in memory. Configure `conversations` for capacity and idle expiry or `stateless()` for independent calls without handles.

`http_service` returns a Tower service for mounting on `/mcp`. Authenticate users before routing requests. Use separate servers for distinct trust domains. Possession of a conversation handle grants access to its history. Requests with an `Origin` header require an explicitly allowed origin. The SDK is available through `ag2::mcp::rmcp`.

## Tools and Froodi

`#[tool]` derives a schema from named function arguments and a description from doc comments. For a manual implementation, define `Tool` with associated types `Input`, `Output` and `Error`. Synchronous functions run on the Tokio thread. Move blocking I/O or heavy computation into `spawn_blocking`.

`Inject<T>`, `InjectTransient<T>` and `Context` stay out of the model schema. Register dependencies in Froodi. Pass a cloned container via `.typed_container(app.clone())` or `.container(app.clone())` and close the external container after all conversations. Froodi checks the typed registration graph. Individual tool dependencies are resolved at invocation. The [lifecycle tests](../../crates/ag2/tests/lifecycle.rs) demonstrate both container types.

A conversation owns a `Session`, each turn gets a `Request`, and each tool invocation gets an `Action`. Use `context.step(|step| async move { ... })` for a nested operation. Call `conversation.close().await` to wait for session cleanup.

Tools run concurrently by default. `Concurrency::Limited` caps simultaneous calls and `Sequential` runs one at a time. Results reach the model in call order. Error details stay in `reply.tool_errors` by default. A `ToolErrors::Public` renderer is responsible for sanitizing text sent to the model. Add Tower layers through `Agent::model_layer` and `RegisteredTool::layer`.

## Human input

Install an async callback with `HumanInputHandler::new` or create a bounded inbox with `let (handler, mut inbox) = HumanInputHandler::channel(8)?;`. Pass the handler to the agent via `.human_input(handler)` or to a single run through `RunOptions`. The [terminal example](../../crates/ag2/examples/human.rs) reads the client's answer from stdin.

```rust
use ag2::{Context, HumanInputError, HumanQuestion, tool};
use std::time::Duration;

#[tool]
async fn delivery(ctx: Context) -> Result<String, HumanInputError> {
    let city = ctx.input("Destination?").await?;
    let speed = ctx.ask(HumanQuestion::choice("Delivery?", ["normal", "fast"])?
        .timeout(Duration::from_secs(60))).await?;
    Ok(format!("{city} / {speed}"))
}
```

- For a form use `HumanQuestion::<Address>::new("Address?").validate(|a| a.valid())`. Derive `Deserialize` and `JsonSchema`. Add `#[serde(deny_unknown_fields)]` to forbid extra fields. The schema describes the data. Deserialization and application rules enforce validity.
- `inbox.recv().await` yields a `PendingInput`. Send `pending.request()` to the client with the question, schema, IDs and timeout in seconds. Authorize the client for a conversation. Supply that conversation ID, the returned question ID and the JSON value to `pending.answer(chat.id(), &id, value)`. Call `pending.decline(chat.id(), &id)` to decline.
- Invalid submissions can be corrected until the deadline. Cancellation, explicit conversation closure for a direct request and successful submission invalidate later answers. The timeout covers queue delivery or the inline callback.
- Ask directly via `chat.human().input(...)` or use `ctx.human.ask(...)` in dynamic prompts and plugins. Pending questions are process-local. History omits the exchange itself. A tool result reaches the model and history, so return only the necessary data.
- Missing handlers, declines and timeouts produce a `HumanInputError`. A tool that propagates the error stops the run without inventing an answer. Normal tool recovery rules apply to interrupted calls. Tool approval is a separate operation.

## SQLite knowledge storage

Enable the `sqlite` feature on `ag2` or depend on `ag2-sqlite` directly. The package builds a bundled SQLite library. Reopen the same file after a restart.

```rust
use ag2::{KnowledgeStore, storage::SqliteKnowledgeStore};

let db = SqliteKnowledgeStore::open("data/agent.db").await?;
let offset = db.append("/notes/log", "ёж\n".as_bytes()).await?;
let notes = db.read_range("/notes/log", offset, None).await?;
let versions = db.list_versions_under("/notes").await?;
```

Clones share a connection. Writes reserve the SQLite writer with `BEGIN IMMEDIATE` before reading the size and version. Even across independent connections, `append` returns the byte offset of its own fragment. Tokio's blocking pool runs the database operations. Cancelling a wait after dispatch can still allow a write to commit.

The [AG2 1.4.5 check](../../tests/compatibility/compare_sqlite.py) modifies a copy of a closed database and compares its `entries(path TEXT PRIMARY KEY, content BLOB NOT NULL, version INTEGER NOT NULL DEFAULT 0)` table with a new file. Use UTF-8 and ranges aligned to code points for interchange. Rust accepts arbitrary bytes, collapses `.` and rejects `..`, backslashes and NUL. The root is always an existing directory. Python can return `False` for an empty root.

`list_versions_under` returns a snapshot without Python's `on_change` callbacks. Rust uses the maximum version in the table and on the current connection. Python uses a local counter, so version numbers may differ after opening. Values may be reused after deletion and reopening.

## Approval and recovery

Register `RegisteredTool::new(tool).approval_required()`. A Tower service in `.approval_handler(...)` can answer during a turn. Without a handler the agent persists the batch and returns `Error::ApprovalRequired(pending)`. Check the user's permissions and review all arguments. Resume via `agent.approve(*pending, allow).await`. The decision applies to all gated calls in the batch. Built-in histories consume the marker atomically to prevent duplicate decisions. External effects still need their own idempotency guarantees.

Pass `Arc::new(ag2::storage::FsHistory::new(path))` to `.history(...)` or use `RedisHistory::connect(url).await?`. To recover after a restart, reopen the same conversation and call `recover()`. By default only tools marked `.idempotent()` are eligible for automatic retry. On `Error::Unresolved` check the external operation before proceeding. Use a copy of the original history and a fresh conversation for migration.

`KnowledgeStore` stores bytes separately from `History`. `EventBus` provides live delivery. Keep `FsHistory` and `FsKnowledgeStore` in separate private directories. Restrict access to `knowledge::EventLogWriter` logs because they can include messages and tool arguments.

## Migrating an interrupted conversation

Pass a copy of trusted events to `Replay::inspect`. It performs no model calls, tool calls or writes. For JSONL use `knowledge::decode_checked` or `EventLogWriter::load_checked` with the `knowledge` feature. These readers stop at a damaged line. The regular `decode` skips such lines for browsing.

```rust
use ag2::{Error, Event, Replay, ReplayPoint};

fn inspect_copy(copy: &[Event]) -> Result<(), Error> {
    let replay = Replay::inspect(copy)?;
    if let ReplayPoint::Tools { completed, pending } = replay.point() {
        println!("{} completed, {} unresolved", completed.len(), pending.len());
        for call in pending {
            println!("{} {}", call.id, call.name);
        }
    }
    Ok(())
}
```

| Replay point | Next step |
| --- | --- |
| `Model` or `FinalTool` | Pass `replay.into_events()` to `agent.resume(...)`. A final tool answer bypasses the model |
| `Tools` | Review the pending calls. Rust skips recorded results and retries only idempotent operations by default. Client tools still need a client answer |
| `PendingApproval` | Reopen the original conversation, call `recover()` and check authorization before deciding. Pending approvals cannot be imported |
| `Finished` | A reply already exists. Continue the original conversation or add a new `Event::request` to the copy for another turn |

If a remote service completed an operation before the crash, verify its outcome by ID and call `replay.resolve([(id, result)])?` with a `ToolResult`. This cannot overwrite saved results. Leave irreversible actions pending until their outcome is known. After a later crash use `conversation.recover()` at the destination. An old copy imported into a new conversation cannot know about later effects.

The [Rust example](../../crates/ag2/examples/replay.rs) and [Python comparison](../../tests/compatibility/compare_replay.py) exercise four interruption points. On the Python side the application chooses trusted decoders and combines known and reconciled results in call order before `Agent.resume`.

## Multiple agents

`parent.tool(child.as_tool("Check the calculation"))` adds a `task_<name>` tool with an `objective` and optional `context`. By default children share `App` and get independent sessions. Set `Inheritance` to share a session or use an independent container.

`Limits` covers depth, model and tool calls, time and tokens for a run including its children. A child's own limit can be isolated or propagated through `ChildFailure`. Reaching a parent limit stops that run. Soft token accounting uses actual consumption and may overshoot on the final request. Strict accounting requires a certified upper bound from `Provider::token_bound` before dispatch.

Admission uses the larger of `total_tokens` and the sum of reported input and output tokens. If the total is unknown and either counter is missing, strict mode retains the full reservation for that call. Usage reports keep only the actual measurements. The same rules apply to summaries and memory updates.

For peer collaboration enable `network`. The [team example](../../crates/ag2/examples/team.rs) registers agents in a `Hub`, opens a `Discussion` and runs three turns. Other options include `Consulting`, `ConversationProtocol`, `Workflow` and custom implementations of `ChannelProtocol`. `FileWal` supports channel recovery. Register the handlers again after restarting.

## Tasks and checkpoints

A `Task` can run without a Hub. Its owner supplies a public description and uses `subscribe()` to observe the start, progress and exactly one terminal event. Progress updates merge by key. The application decides what to persist in a separate checkpoint.

```rust
use ag2::{KnowledgeCheckpoints, MemoryKnowledgeStore, Task};
use serde_json::json;
use std::sync::Arc;

let store = Arc::new(KnowledgeCheckpoints(Arc::new(MemoryKnowledgeStore::default())));
let task = Task::builder("owner", "index").checkpoint_store(store.clone()).build();
let mut events = task.subscribe();
task.run(|t| async move {
    t.progress(json!({"files": 2})).await?;
    t.checkpoint(json!({"offset": 2})).await?;
    Ok("saved")
}).await?;

let next = Task::builder("owner", "continue")
    .checkpoint_store(store).resume_from(task.id()).build();
let state = next.run(|t| async move { Ok(t.resumed_state()) }).await?;
```

- The [example](../../crates/ag2/examples/tasks.rs) uses process-local `MemoryKnowledgeStore`. For restart support, pass a dedicated `FsKnowledgeStore` or `RedisKnowledgeStore` to `KnowledgeCheckpoints` or implement `CheckpointStore`. Keep that namespace inaccessible to model tools. Derive the owner ID from the authenticated application. Resuming allocates a fresh ID and checks the previous ID and owner before invoking the operation.
- Attach a task with `agent.run("go")?.with_task(task.clone())?`. In a `#[tool]` function, take `task: ag2::Task` or read `ctx.task` as `Option<Task>`. The argument is hidden from the model. Delegation gives the child its own ID and progress, with the path, parent ID and tool call ID in its metadata.
- The task lifetime and `Limits.timeout` include waiting for the conversation. A cancellation in the queue skips the model and tools. If the deadline expires while delivering an already completed outcome, the owner keeps it in `terminal()`. Froodi cleanup runs to completion.
- `task.cancel()` requests cancellation, `task.expire()` signals early expiry and `.ttl(duration)` on the builder sets a deadline. Use `metadata()` to read state and `terminal()` to retrieve the final observation. The local channel retains 64 events. A slow reader can receive `Lagged` and still access the outcome.
- The task description, progress and returned result are public to observers. Keep secrets out of the return value of `run`. Resumption passes stored state to a fresh operation. The application decides how to continue from it.

## Background agents

Register `worker.as_background_tool("Search the catalogue")`.
The `background_task_worker` tool accepts an `objective` and optional `context`.
It immediately returns `Background task started: <id>`. The next model request
includes any available outcomes. Between turns they wait for the next `ask`
and precede the new input. A completion alone never invokes the parent model.

```rust
let jobs = chat.background_tasks().await?;
for job in jobs {
    if job.live && job.objective == "Find X" {
        chat.cancel_background(&job.task_id).await?;
    } else if job.live || job.state.is_terminal() {
        let outcome = chat.wait_background(&job.task_id).await?;
        println!("{:?} {:?}", outcome.state, outcome.result);
    }
}
```

- `chat.background(id)` reads status and progress. `chat.background_events(id)`
  returns only the events of that job. Call `chat.subscribe` before starting
  work. `Observation::Child` carries the task ID, path and `source_event()`.
  Streaming chunks arrive as live-only `TransientChild` events.
- The parent history stores a separate journal under the reserved prefix
  `ag2-rs.background.`. Protect it like the main transcript. After reopening
  a conversation, `Running` with `live == false` means this process has no
  worker handle. Reading the journal never retries actions. In a server,
  authorize access to the conversation ID before opening it.
- Installing a different store with `.history(...)` creates independent
  sessions and a private default event bus. An explicit `.event_bus(...)`
  stays shared. Keep conversation IDs unique across users on that bus.
- If the store fails to acknowledge an outcome, retry `wait_background` on
  the same session. Reading the journal checks the event ID and retries the
  write if needed. The task runs only once. Keep a conversation handle alive
  until confirmation. A process crash can lose an unsaved outcome.
- Workers share ancestor limits, parent task deadlines and the configured
  `Inheritance` policy. Read late and nested charges with `chat.usage_report()`
  even after reopening a conversation.
  `chat.close()` cancels active workers and waits for Froodi cleanup.

Run the [two-search example](../../crates/ag2/examples/background.rs) with
`cargo run -p ag2 --example background`.

## Run and delegation events

Enable `.capability("research")` and subscribe to the `AgentRun` before starting. The stream delivers `Event::Observation` with `TaskStarted`, the conversation events and a terminal observation. Calls without `capability` or `with_task` retain the original stream. Rust publishes these observations to the event bus. Save them separately for durable auditing. They stay out of conversation history and model requests.

| AG2 events | Fields retained on import | Rust behavior |
| --- | --- | --- |
| `TaskStarted`, `TaskProgress` | `task_id`, `agent_name`, `objective`, `spec`, `path`, expiry and progress data | Explicit tasks use their title for the objective. Implicit capability tasks use the agent name. User input stays in the conversation |
| `TaskCompleted` | `result`, `usage`, stream UUID and extensions | Opaque conversation IDs get a session UUID. New Rust events report per-run usage |
| `TaskFailed`, `TaskCancelled`, `TaskExpired` | Exception data or cancellation reason when supplied | A local provider failure goes to the caller. Observers receive a generic error. A full queue cannot hold up cancellation |
| Observers, compaction, aggregation and `EventLogFailed` | Names, strategy, counts, checkpoints, error details and extra fields | Records are available for auditing. Reading one never starts another operation |
| `ChildEvent`, `DownEvent`, their transient variants and `DeliveryFailed` | Original inner event, path, direction, origin or failure reason | `Delegation::source_event` decodes the inner record without executing it |
| `ToolErrorEvent`, `ToolNotFoundEvent` | Parent call, exception and original tool result | `tool_failure()` distinguishes errors. Model and UI see a generic message or an explicitly rendered `ToolErrors::Public` message |

Observations preserve `created_at`, extension fields and the distinction between missing, null and empty values. Plain `TextDelta` timestamps are regenerated. Extended `TextChunk` records retain the original object. Python normalizes the exception class to `Exception` during decoding. Python archives may contain tracebacks with secrets. Keep raw JSON private.

## Verification

[GitHub Actions](../../.github/workflows/ci.yml) checks changes on `master` and pull requests. The base suite uses local HTTP listeners and requires no model credentials. The [feature check](../../ci/check-features.sh) builds a minimal `ag2`, each provider separately and `full`. Run the following from the repository root to limit Cargo to one job and run tests serially.

```sh
export CARGO_BUILD_JOBS=1 RUST_TEST_THREADS=1
rustup toolchain install 1.89.0 --profile minimal
cargo fmt --all -- --check
bash ci/check-features.sh
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
cargo +1.89.0 check --locked --workspace --all-targets --all-features
```

On Linux, you can also pin the process to one available logical CPU and lower its priority. This example uses CPU 0.

```sh
taskset -c 0 nice -n 19 ionice -c 3 env RUST_TEST_THREADS=1 TOKIO_WORKER_THREADS=1 cargo test -j 1 --workspace --all-features --locked
```

CI starts a disposable Redis 8 service for the integration tests. Point the following command at a dedicated test instance locally. It writes to database 15.

```sh
AG2_TEST_REDIS_URL=redis://127.0.0.1:6379/15 RUST_TEST_THREADS=1 cargo test -j 1 --locked -p ag2-redis --test redis -- --ignored
```

To compare with Python AG2 1.4.5, install the [pinned dependencies](../../tests/compatibility/requirements.txt) in a separate Python 3.13 environment. All scenarios run without external models.

```sh
python3.13 -m venv target/compat-env
target/compat-env/bin/python -m pip install -r tests/compatibility/requirements.txt
export CARGO_BUILD_JOBS=1
target/compat-env/bin/python tests/compatibility/run.py
```

The [runner](../../tests/compatibility/run.py) discovers `compare.py` and every `compare_*.py` in its directory. Each runs in a separate process. Use `--list` to see the scripts without running them. For a single check, run that script directly with Python.

The [baseline check](../../tests/compatibility/compare.py) covers events, tool calls and recovery from Python history. [Event checks](../../tests/compatibility/compare_events.py) cover cancellation, model failures, tool errors and delegation. [MCP](../../tests/compatibility/compare_mcp.py) exercises stdio in both directions. [AG-UI](../../tests/compatibility/compare_ag_ui.py) checks capabilities and event ordering with and without streaming. See [port status](status.md) for coverage limits.
