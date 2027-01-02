# AG2 для Rust

[English](README.md) · [Руководство](docs/ru/guide.md) · [Статус переноса](docs/ru/status.md) · [План и задачи](docs/ru/roadmap.md)

Создавайте агентов с типизированными ответами, подключайте функции Rust как инструменты и делегируйте задачи другим агентам. Проект переносит возможности [AG2 1.4.5](https://github.com/ag2ai/ag2/tree/v1.4.5). Для работы библиотеки Python не нужен. API и форматы хранения ещё развиваются.

## Локальный запуск

Из корня репозитория запустите агента с заранее заданными ответами модели. Примеры работают без ключей и загрузки моделей.

```sh
cargo run -p ag2 --example agent
cargo run -p ag2 --features network --example team
cargo run -j 1 -p ag2 --features mcp --example mcp
```

Пока пакеты не опубликованы, в стороннем проекте используйте зависимость из Git.

```toml
[dependencies]
ag2 = { git = "https://github.com/IvanKirpichnikov/ag2-rs", features = ["openai"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Для следующего примера задайте переменные окружения `OPENAI_API_KEY` и `OPENAI_MODEL`. Провайдер может взимать плату за запросы.

```rust
use ag2::{Agent, config::OpenAIResponsesConfig, tool};

#[tool]
/// Умножить два целых числа.
fn multiply(left: i64, right: i64) -> i64 {
    left * right
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = OpenAIResponsesConfig::new(std::env::var("OPENAI_MODEL")?);
    let agent = Agent::new("calculator", model).tool(multiply);
    let reply = agent.ask("Вычисли 23 на 47 инструментом multiply.").await?;
    println!("{}", reply.body);
    let next = reply.ask("Чему равнялся первый множитель?").await?;
    println!("{}", next.body);
    next.conversation.close().await;
    Ok(())
}
```

## Возможности

По умолчанию доступны ядро, Froodi, Tower и макрос для инструментов. Подключайте интеграции по отдельности или укажите `full`.

| Флаг Cargo | Назначение |
| --- | --- |
| `openai`, `anthropic`, `gemini`, `ollama`, `mistral`, `xai`, `zai`, `dashscope`, `vertexai`, `bedrock`, `typesafe` | HTTP-клиенты, включая OpenAI Responses и Chat Completions |
| `testing` | Сценарии ответов модели и запись запросов |
| `ag-ui` | [Подключение веб-клиента по AG-UI и SSE](docs/ru/guide.md#ag-ui) |
| `mcp` | [Клиент и сервер MCP по stdio и Streamable HTTP](docs/ru/guide.md#mcp) |
| `network` | Типизированные каналы, маршруты, локальный узел и воспроизведение событий |
| `fs`, `redis` | Хранение истории и знаний, рассылка событий через Redis Pub/Sub |
| `sqlite` | [Хранилище знаний SQLite](docs/ru/guide.md#хранилище-знаний-sqlite) |
| `knowledge`, `tools` | [Память между диалогами](docs/ru/guide.md#память-между-диалогами), журналы событий JSONL, наборы инструментов и доступ к хранилищу знаний |
| `duckduckgo`, `tavily`, `perplexity` | [Поисковые инструменты](docs/ru/guide.md#поисковые-инструменты) для ссылок, отрывков и ответов с цитатами |
| `skills` | [Локальные навыки](docs/ru/guide.md#локальные-навыки), инструкции и ресурсы по запросу |
| `middleware` | Готовые слои Tower |

[Руководство по тестированию](docs/ru/guide.md#проверка) описывает сравнение с Python, проверки Redis и сборку с ограничением нагрузки.

## Лицензия

[Apache-2.0](LICENSE). Сведения об AG2 и Microsoft AutoGen приведены в [NOTICE](NOTICE).
