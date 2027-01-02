# AG2 for Rust

[Русский](README.ru.md) · [Guide](docs/en/guide.md) · [Port status](docs/en/status.md) · [Roadmap and issues](docs/en/roadmap.md)

Build a typed conversational agent, give it Rust functions as tools, and delegate work to other agents. This is a work in progress targeting [AG2 1.4.5](https://github.com/ag2ai/ag2/tree/v1.4.5). The library runs without Python. Its API and persistence contracts are still evolving.

## Run locally

From the repository root, run an agent with a deterministic model. No credentials or model downloads are required.

```sh
cargo run -p ag2 --example agent
cargo run -p ag2 --features network --example team
cargo run -j 1 -p ag2 --features mcp --example mcp
```

For an application in another repository, use the Git dependency until the crates are published.

```toml
[dependencies]
ag2 = { git = "https://github.com/IvanKirpichnikov/ag2-rs", features = ["openai"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Set `OPENAI_API_KEY` and `OPENAI_MODEL` in your environment to run this example. Requests to model providers may incur charges.

```rust
use ag2::{Agent, config::OpenAIResponsesConfig, tool};

#[tool]
/// Multiply two integers.
fn multiply(left: i64, right: i64) -> i64 {
    left * right
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = OpenAIResponsesConfig::new(std::env::var("OPENAI_MODEL")?);
    let agent = Agent::new("calculator", model).tool(multiply);
    let reply = agent.ask("Use multiply to compute 23 times 47.").await?;
    println!("{}", reply.body);
    let next = reply.ask("What was the first factor?").await?;
    println!("{}", next.body);
    next.conversation.close().await;
    Ok(())
}
```

## Features

The default package exposes the core, Froodi, Tower and the tool macro. Enable integrations individually or use `full`.

| Feature | Purpose |
| --- | --- |
| `openai`, `anthropic`, `gemini`, `ollama`, `mistral`, `xai`, `zai`, `dashscope`, `vertexai`, `bedrock`, `typesafe` | HTTP clients, including both OpenAI Responses and Chat Completions |
| `testing` | Scripted models and recorded requests |
| `ag-ui` | [AG-UI web client integration over SSE](docs/en/guide.md#ag-ui) |
| `mcp` | [MCP client and server over stdio and Streamable HTTP](docs/en/guide.md#mcp) |
| `network` | Typed channels, workflows, a local hub and replay |
| `fs`, `redis` | Persistent history and knowledge storage, Redis Pub/Sub |
| `sqlite` | [SQLite knowledge storage](docs/en/guide.md#sqlite-knowledge-storage) |
| `knowledge`, `tools` | [Cross-conversation memory](docs/en/guide.md#memory-across-conversations), segmented JSONL event logs, tool sets and scoped knowledge access |
| `duckduckgo`, `tavily`, `perplexity` | [Search tools](docs/en/guide.md#search-tools) for links, snippets and cited answers |
| `skills` | [Local skills](docs/en/guide.md#local-skills) with on-demand instructions and resources |
| `middleware` | Ready-made Tower layers |

See [the test guide](docs/en/guide.md#verification) for Python compatibility checks, Redis tests and low-resource builds.

## License

[Apache-2.0](LICENSE). See [NOTICE](NOTICE) for AG2 and Microsoft AutoGen attribution.
