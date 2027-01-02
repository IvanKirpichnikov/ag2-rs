# Руководство по AG2 для Rust

[Начало](../../README.ru.md) · [Статус переноса](status.md) · [План и задачи](roadmap.md) · [English](../en/guide.md)

## Диалоги и типы

Для сборки нужен Rust 1.89 или новее. Используйте `Agent::new` один раз и клонируйте агент между обработчиками. Вызов `agent.ask` создаёт новый диалог. Для продолжения вызовите `reply.ask` или передайте стабильный идентификатор в `agent.conversation_with_id`. Выбирайте идентификаторы с учётом пользователя и проекта. В пределах одного агента запросы к одному живому диалогу выполняются последовательно.

По умолчанию `reply.content` имеет тип `String`. Задайте `.response_schema::<Answer>()` для агента или вызовите `reply.ask_as::<Answer>(...)` для одной реплики. Для структуры ответа выведите `serde::Deserialize` и `schemars::JsonSchema`. Исходный текст остаётся в `reply.body`. У разных моделей есть ограничения на схемы, поэтому для внешних API удобнее начать со структуры с обязательными полями.

В [примере с умножением](../../crates/ag2/examples/agent.rs) модель запрашивает инструмент, получает число и отвечает. Следующая реплика возвращает `u32`. Для собственного сценария включите `testing` и используйте `ag2::testing::{Step, TestConfig}`. Каждый диалог читает сценарий с начала. Вызов `.persistent()` создаёт общий курсор. Метод `.requests()` возвращает запросы, которые получила модель.

## Отбор истории

Перед каждым обращением к модели `Assembler` применяет политики слева направо к копии событий и инструкций. Новая итерация после вызова инструментов снова начинается с полной истории. В журнал не попадают ни сокращения, ни пояснения `transparent`.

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

- `ConversationPolicy` оставляет реплики и события инструментов. В запущенном агенте служебные события уже отфильтрованы. При просмотре архива можно явно добавить этот шаг.
- `SlidingWindowPolicy` считает события, включая отдельные вызовы и результаты. Если граница отрезала вызов, его результат тоже исключается. Если модели нечего отправить, окно расширяется до последней реплики или связанного пакета. Части активного пакета локальных и клиентских результатов остаются вместе.
- `TokenBudgetPolicy` идёт с конца. По умолчанию каждые четыре символа одной текстовой части дают один токен, остаток отбрасывается. Оценку можно настроить через `chars_per_token`. Изображение и аудио стоят 1000, видео и документ 2000, файл ответа 1000. Отдельные уведомления инструментов оцениваются по компактному представлению, которое может отличаться для бинарных данных и ошибок. Системные инструкции и схемы не входят в оценку. Последний пакет может превысить ориентир. Для ограничений на расход используйте `Limits`.

`Agent::policy`, `RunOptions::policy` и `PluginSession::policy` добавляют шаги в этом порядке. Собственная реализация `AssemblyPolicy` может читать зависимости Froodi через `AssemblyContext::get` во время запуска. У автономного предпросмотра нет области запроса. Для проверки реального вызова вместе со схемами и настройками откройте `TestConfig::requests()`. [Пример](../../crates/ag2/examples/assembly.rs) печатает запрос после двух вызовов инструментов.

## Память между диалогами

Включите `knowledge`. Для каждого пользователя создавайте один `KnowledgeConfig` с `Arc<dyn KnowledgeStore>` и идентификатором из аутентифицированного приложения. Данные хранятся под `/users/<id>`. Назначайте отдельные ID диалогов и отдельно проверяйте права на их историю. Клоны настройки сериализуют обновления рабочей памяти в одном процессе. Если у одного пользователя несколько независимых писателей, согласуйте их в приложении.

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

- При первом обращении плагин создаёт недостающие `SKILL.md` и файлы из `seed`. Метод `bootstrap(false)` отключает стандартные файлы. Существующее содержимое сохраняется.
- Перед запросом к модели `WorkingMemoryPolicy` читает `/memory/working.md`, а `EpisodicMemoryPolicy` добавляет последние пять сводок из `/memory/conversations/` в порядке имён. Метод `episodes(n, transparent)` задаёт число и видимость пояснения. Отключайте части через `working_memory(false)` и `episodes(0, false)`. Содержимое входит в системные инструкции. Записывайте туда только доверенные данные.
- По умолчанию агрегация выключена. Добавьте `AggregateStrategy::conversation_summary(model)` для записи эпизодов. На каждую сработавшую стратегию приходится один запрос без инструментов из общего бюджета. `on_end` срабатывает после успешного хода. `every_n_turns` считает начатые ходы, `every_n_events` проверяет пересечение порога рабочих событий. Приостановленный ход дожидается результата. Ошибка вызывает `AggregationFailed`, а ответ остаётся доступен. Для собственного хранилища реализуйте атомарный `put`. Каждая стратегия обновляет свой файл независимо.
- В Rust журнал и инструмент отключены по умолчанию. `write_event_log(true)` включает запись JSONL после хода. `expose_tool(true)` даёт модели чтение всех файлов пользователя, включая журналы. `writable_under("/artifacts")?` разрешает запись и удаление внутри каталога. Корень, `/log` и `/memory` защищены от записи через этот инструмент.
- `subscribe` запоминает снимок одного пути или дерева. `poll` возвращает изменившиеся пути с момента предыдущего снимка. `changed().await` ждёт изменений с интервалом `poll_interval` (500 мс по умолчанию). Промежуточные записи могут объединяться. Завершите подписку через `close()` или освободите её.

[Локальный пример](../../crates/ag2/examples/memory.rs) и [сравнение с Python](../../tests/compatibility/compare_memory.py) используют три расписания обновлений и проверяют инструкции нового диалога.

## Сжатие диалога

Метод `Agent::compact` проверяет пороги после успешного хода. Достаточно превысить один из них. Ноль отключает соответствующий порог. Незавершённые вызовы, запросы подтверждения и ожидание результатов клиента оставляют историю без изменений.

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

`CompactStrategy::tail_window(24)` оставляет последние 24 события диалога и при необходимости сдвигает границу за весь пакет инструментов. Если после сдвига контекст пуст, остаётся прежняя история. `summarize` дополнительно вызывает указанную модель без инструментов и добавляет `CompactionSummary` перед оставшимися репликами. Сводка видна как пользовательское сообщение. Модель получает текст, аргументы вызовов и публичные результаты, вместо вложений идут обозначения типов. Выбирайте модель с подходящими условиями обработки данных. Расход учитывается в общих лимитах и в `UsageReport` с видом `compaction`.

Полный журнал остаётся в `History`. Сжатие сокращает контекст модели, место на диске по-прежнему занимает весь журнал. Под ключом с префиксом `ag2-rs.compaction.` хранится граница и сводка. При повторном открытии используйте тот же ID и хранилище, снова настройте `compact`. Перед применением границы сверяется контрольная сумма исходного префикса. При замене диалога старая сводка игнорируется.

Если запись не удалась, ответ остаётся доступен, `reply.compaction` содержит `Some(CompactionOutcome::Failed)`, а подписчики получают `CompactionFailed`. Реализации `History` должны атомарно заменять запись границы. `Replay::actions()` читает результаты в порядке вызовов. `resumable_cuts()` даёт позиции после полных пакетов в проверенной записи. Оба метода работают без исполнения инструментов.

[Пример сжатия](../../crates/ag2/examples/compact.rs) можно запустить командой `cargo run -p ag2 --example compact`.

## Контекст реплики

`RunOptions` задаёт значения для агента, конкретного дескриптора диалога или отдельного запуска. Каждый следующий уровень переопределяет только указанные поля. В примере первая реплика использует `ru` и лимит 128, вторая получает `it` и лимит 512. Новый диалог с этим агентом начнётся с `en`.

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

`dynamic_prompt` получает текущее событие `ctx.event`, уже собранные инструкции `ctx.instructions`, лимит вывода и только перечисленные переменные. Сервисы предоставляет `ctx.get::<Service>().await` из области Froodi Request. Фрагменты вычисляются по порядку один раз за запуск, в том числе при новом `reply.ask`. Между вызовами инструментов внутри запуска текст сохраняется. `RunOptions::prompt` заменяет статическую и динамическую части. Инструкция схемы ответа всегда добавляется последней.

В [примере делегирования](../../crates/ag2/examples/context.rs) инструмент меняет `ctx.variables`. У `VariableScope::Local` значение остаётся у родителя, `Copied` передаёт независимую копию по умолчанию, `Shared` позволяет дочерним агентам обновить общую переменную. Только корневой агент объявляет общие переменные. Составные изменения из параллельных инструментов требуют синхронизации, например через сервис Froodi. Настройки модели дочерний агент берёт у себя.

Каждый запуск создаёт независимый набор значений. Итог доступен через `reply.variables`. История не хранит переменные или инструкции. При восстановлении передавайте нужные настройки заново. Префиксы `ag:` и `a2a:` зарезервированы. Создавайте инструкции и настройки только из доверенных данных. Всё, что возвращает обработчик подсказки, увидит модель.

## Плагины

Установите плагин на агенте через `Agent::plugin` или передайте его одной реплике через `RunOptions::plugin`. Возврат `Ok(None)` пропускает запуск. В [примере](../../crates/ag2/examples/plugins.rs) `lookup` — функция с `#[tool]`.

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

- `PluginContext` даёт доверенному коду доступ к текущему событию, переменным и сервисам Froodi Request. Фабрика `dynamic_tools` вызывается перед каждым запросом к модели. Исполнение использует тот же набор, который видела модель. Изменения переменных внутри пакета влияют на следующий запрос.
- Локальные инструменты агента и зарегистрированные инструменты клиента имеют приоритет. Затем выбирается первый плагин с обычным инструментом, потом первый найденный каталог, включая MCP. Для удалённых инструментов укажите `.discovered()`. Метод `agent.tool_schemas()` возвращает статическую часть.
- Инициализаторы вызываются в порядке регистрации. При завершении, ошибке, отмене или паузе все обработчики `on_close` успешно открытых плагинов завершаются в обратном порядке после инструментов и до закрытия Request. Ресурсы, нужные до возврата из инициализатора, помещайте в Froodi или используйте тип с `Drop`.
- Выберите стабильное публичное имя плагина. История сохраняет имя, схему и признаки удалённого инструмента и подтверждения в `ag2_rs_plugins`. При восстановлении и подтверждении передайте разовый плагин снова. Несовпадение останавливает запуск до расходования подтверждения. Код обработчиков и переменные история не хранит.

## Перенос AgentSpec

Python AG2 1.4.5 экспортирует `AgentSpec.from_agent(agent).model_dump_json()`. В нём четыре поля — `name`, `prompt`, `tool_names` и `response_schema`. Модель подключает приложение. Чтобы сохранить также выбор модели, используйте `AgentManifest`. В нём есть `agent` с исходной спецификацией и `model` с публичными `provider` и `name`.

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

[Пример](../../crates/ag2/examples/spec.rs) и [сравнение с Python](../../tests/compatibility/compare_spec.py) используют тестовую модель. В приложении выбирайте модель по списку разрешённых идентификаторов. Настройки HTTP, ключи, Froodi, переменные и функции не сериализуются. Проверьте сами инструкции и JSON Schema перед публикацией. Литералы в этих полях сохраняются.

- `AgentSpec::from_agent` сохраняет порядок статических инструкций и имён зарегистрированных инструментов. Обработчики, клиентские и динамические инструменты, плагины и `PromptedSchema` подключайте заново.
- Как и Python `RawSchema`, загруженная схема передаётся модели. Ответ приходит строкой без проверки по этой схеме. Для локальной проверки укажите свой тип через `.response_schema::<Answer>()`.
- `serde_json::from_str` отклоняет неизвестные поля. `AgentSpec::load_json` пропускает их и возвращает список `warnings` с путями и возможными исправлениями. Поля внутри `json_schema` остаются без изменений.
- Предоставляйте только разрешённые для этого агента инструменты. `SpecError::MissingTools` перечисляет недостающие и доступные имена. Неизвестная модель и несовпадение идентификаторов дают отдельные ошибки.

## Схема и преобразование ответа

`response_schema::<T>()` передаёт схему в параметры запроса модели. Если модель принимает только инструкции, выберите `PromptedSchema::<T>::new()`. Схема добавится в системное сообщение, а поле `response_schema` в запросе останется пустым. Для своей формулировки используйте `.template("Верни JSON по схеме {schema}")`. В обоих случаях Rust проверяет ответ при десериализации.

```rust
use ag2::{Agent, PromptedSchema, ResponseSchema};

let agent = Agent::new("desk", model).response(PromptedSchema::<u32>::new());
let parse_count = ResponseSchema::<String>::new().map(|text| {
    text.trim().parse::<u32>()
});
let reply = agent.ask_with("Ответь числом", parse_count).await?;
let next = reply.ask("Ещё одно число").await?;
```

Метод `response` задаёт обработчик агента. Методы `ask_with` и `run_with` меняют его на один запуск. В примере первая реплика использует обычный текст, а следующая снова запрашивает JSON с полем `data`. В `reply.body` остаётся исходная строка, в `reply.content` находится результат преобразования.

- `ResponseSchema::<Wire>::new().map(...)` описывает модели тип `Wire`. Обработчик возвращает `Result<T, E>`. Прикладному типу `T` достаточно `Send + 'static`.
- Для асинхронного обработчика используйте `.then(|value, ctx| async move { ... })`. До закрытия области запроса доступны `ctx.get::<Service>().await` через Froodi, `ctx.body()`, `ctx.metadata` и `ctx.conversation_id`. Вызовите `.prompted()` после преобразования, чтобы передать схему `Wire` в инструкции.
- Если ход прервало подтверждение, запрос к клиенту или перезапуск, явно передайте ту же схему в `approve_with`, `client_results_with`, `recover_with` или `resume_with` у диалога. Код обработчика не хранится в истории.

Ошибка `Error::Response(e)` сообщает категорию и, если возможно, позицию в JSON. В `Display` и `Debug` нет текста модели и подробностей ошибки приложения. Метод `e.body()`, сама история и события модели содержат исходный ответ. Давайте доступ к ним только доверенным получателям. Ошибка проверки не повторяет запрос автоматически.

Запустите [пример из четырёх реплик](../../crates/ag2/examples/responses.rs) командой `cargo run -p ag2 --example responses`.

## Расход токенов

`reply.usage` содержит два счётчика для ограничений текущего запуска. Подробный отчёт `reply.usage_report` включает все вызовы моделей этого запуска, в том числе у дочерних агентов. Для нескольких ходов прочитайте отчёт из истории.

```rust
let reply = chat.ask("Подготовь сводку").await?;
let turn = &reply.usage_report;
let conversation = chat.usage_report().await?;
for (model, usage) in &conversation.by_model {
    println!("{model} {:?} {:?}", usage.prompt_tokens, usage.completion_tokens);
}
println!("{} calls", turn.records.len());
```

`UsageReport::from_events(&events)?` принимает в том числе записи из нескольких диалогов. В `records` у каждого расхода есть исходный `event_id`, этап и доступные сведения об исполнителе. Сводки `by_model`, `by_provider`, `by_kind`, `by_agent` и `by_conversation` используют только известные ключи. Идентификатор диалога в событии указывает на источник. Запись дочернего агента входит в общий итог родителя с тем же `event_id`.

Как в AG2, отчёт считает только `UsageEvent`. Дубликаты, фрагменты потока, копии в ответах и детали внутри старых сводок `subtask` не увеличивают итог. Старые истории с одними `ModelResponse` можно изучить по отдельности через `event.usage_details()?`. В них нет исходных идентификаторов расхода.

Счётчики `UsageDetails` необязательны. При сложении отсутствующее поле остаётся `None`, пока хотя бы один источник не передаст число. Явный ноль сохраняется даже в записи с одними нулями. Python пропускает такие записи. `total_tokens` складывается отдельно и может быть неполным. Чтение и запись кеша уже входят во входные токены, длительное хранение входит в запись кеша, а рассуждения входят в выходные токены. Для своего провайдера передайте целые значения через `ModelResponse::with_usage`.

[Пример делегирования](../../crates/ag2/examples/usage.rs) запускается без ключей командой `cargo run -p ag2 --example usage`. [Сравнение с Python](../../tests/compatibility/compare_usage.py) проверяет те же вызовы на AG2 1.4.5.

## Инструменты клиента

Добавьте схемы через `agent.client_tools([schema])?` и сохраните `agent.conversation()?`. При `Error::ClientToolsRequired(calls)` передайте запросы клиенту. Локальные инструменты к этому моменту уже выполнились. После ответа клиента вызовите `conversation.client_results([(call.id, ToolResult::new("ok"))]).await?`. Передайте все ожидаемые идентификаторы одним списком. При повторной отправке, пропущенном вызове или попытке заменить серверный ответ агент вернёт ошибку.

Для подписки до начала продолжения доступны `resume_run`, `approve_run` и `client_results_run`. В `reply.metadata` доступны метаданные последнего ответа модели или инструмента, завершившего диалог.

## Вложения и результаты инструментов

Методы `ask`, `ask_as` и `run` принимают строку, отдельный `Input` или массив частей в порядке чтения. Для нескольких файлов используйте `Vec<Input>`. Вот пример с байтами из доверенного источника.

```rust
use ag2::Input;

let bytes = tokio::fs::read("chart.png").await?;
let reply = agent.ask([
    Input::text("Что изменилось на графике?"),
    Input::image(bytes, "image/png"),
    Input::data(serde_json::json!({"units":"km"})),
]).await?;
```

`Input::url` передаёт ссылку провайдеру. Библиотека не загружает файл по URL. `Input::file_id` ссылается на ранее загруженный файл. Байты встроенных вложений входят в сохранённую историю и могут заметно увеличить её объём. Для нестандартного провайдера читайте `Message.parts`. При пустом списке используйте `Message.content`.

| Клиент | Примеры поддерживаемых вложений |
| --- | --- |
| OpenAI Responses и Chat | Изображения, WAV и MP3, документы и ссылки по ID. Responses также принимает URL документа |
| Anthropic | JPEG, PNG, GIF, WebP, PDF, текст UTF-8, URL изображений и документов, файлы по ID |
| Gemini | Встроенные байты, включая аудио и видео, URL и файлы по ID |
| Ollama | Байты изображений в запросе пользователя |

Возможности модели могут быть уже возможностей клиента. Адаптеры отклоняют неподдерживаемые типы до обращения к серверу. Для передачи вложения из инструмента верните `Input` или `ToolResult::new([Input::text("Карта"), Input::image(bytes, "image/png")])`. Чтобы закончить реплику без следующего запроса к модели, верните `ToolResult::finish("Готово")`. Результаты всех вызовов пакета сохраняются в истории.

Для чисел, списков и других ответов без объектной схемы агент запрашивает у модели объект `{"data": ...}` в формате AG2. В `reply.content` попадает само типизированное значение.

## Файлы провайдера

Метод `Provider::files()` возвращает `FilesApi` с адресом, учётными данными и тайм-аутом клиента. `capabilities()` показывает доступные операции. Передайте файл как `FileUpload::new("note.txt", bytes)` или прочитайте его целиком через `from_path`. Метод `media_type` задаёт MIME-тип вручную. По умолчанию клиент определяет его по имени.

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

В примере удаление запрашивается и при ошибке ответа модели. При отмене задачи или остановке процесса очистку должен завершить владелец файла. Сохраните ID и используйте `files.delete(id)`. Удалив файл, нельзя рассчитывать на воспроизведение диалога по той же ссылке.

| Клиент | Загрузка, список и удаление | Чтение и ввод модели |
| --- | --- | --- |
| [OpenAI](https://developers.openai.com/api/reference/resources/files/methods/create) Chat и Responses | Все три, стандартное назначение AG2 — `assistants` | `read` запрашивает метаданные и содержимое. Для PDF в Responses укажите `user_data` |
| [Anthropic](https://platform.claude.com/docs/en/build-with-claude/files) | Все три | Ввод по ID. Скачивание зависит от `downloadable` |
| [Gemini](https://ai.google.dev/api/files) | Все три, двухшаговая загрузка | Ввод по имени `files/…`. При `PROCESSING` обновите список позже. Скачивание с `downloadUri`. Для передачи байтов и ключа адрес должен иметь ту же схему, хост и порт |
| [Mistral](https://docs.mistral.ai/api/endpoint/files) | Все три, по умолчанию `ocr` | Чтение с метаданными, ввод по ID для `ocr` |
| [xAI](https://docs.grok.com/developers/files/managing-files) | Все три | Чтение с метаданными. Диалог с ID файла использует [Responses](https://docs.grok.com/developers/files) |
| [Z.ai](https://github.com/ag2ai/ag2/blob/v1.4.5/ag2/config/zai/files.py) | По умолчанию `batch`. Для `retrieval` укажите `knowledge_id`. Список объединяет доступные категории `batch`, `fine-tune` и `voice-clone-input` | Чтение файлов `batch`. Ввод по ID недоступен |
| Ollama, Vertex AI, Bedrock, DashScope, TypeSafe | Все операции `FilesApi` недоступны | Ошибка до обращения к сети |

`files.list().await?` обходит страницы. `remote.read(&files).await?` возвращает байты с именем и MIME-типом, если они известны. Для ссылки из `remote.input()?` клиент проверяет провайдера и известный срок действия при отправке. У вручную созданного `Input::file_id` таких сведений может не быть. Провайдер дополнительно проверяет права доступа, назначение и срок хранения. [Локальные HTTP-тесты](../../crates/ag2/tests/files.rs) обходятся без аккаунтов и расходов.

## Мультимодальный ответ

`reply.parts` содержит упорядоченные части последнего ответа. Каждая часть имеет тип `Input`. Текст в `reply.body` склеивается без разделителей. У ответа с одной картинкой он пуст. Для следующего хода можно передать весь список или выбрать отдельные части.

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

В потоке `AgentRun` читайте `Event::TextDelta` и `Event::PartDelta` через `event.output_parts()?`. В конце приходит `Event::ModelResponse` со всеми частями. Используйте его как итог и не добавляйте повторно к фрагментам. При прямом вызове провайдера `DeltaSink::parts_channel` принимает все части, а `DeltaSink::channel` оставляет текст.

| Клиент | Что проверяют локальные HTTP-тесты |
| --- | --- |
| Gemini и Vertex AI | Встроенные байты, MIME-тип, ссылки, подпись части и порядок в следующем запросе |
| OpenAI Responses и Chat | Итоговое изображение после превью, аудио из фрагментов и расшифровка в метаданных |
| Mistral | Ссылка на созданное изображение без скачивания. Выполненный сервером вызов не передаётся локальному инструменту |
| Anthropic и Bedrock | Границы текстовых блоков |

В Responses у OpenAI и xAI текст после превью ждёт готового изображения. Если один индекс получил разные типы, ID или несовместимые аргументы, клиент вернёт ошибку до вызова инструментов. Уже показанные фрагменты текста остаются у подписчика. Используйте итоговый ответ для принятия решений.

AG2 1.4.5 хранит текст в `MultipartModelMessage` и байты в `files`. Поле `message.metadata.ag2_rs_parts` сохраняет порядок частей и ссылки при обмене с Python. Если его нет, сначала идут тексты в исходном порядке, затем файлы. Подписанные URL могут истечь. Храните их так же бережно, как данные диалога. Повреждённые данные Base64, потерянный файл и оборванный поток приводят к ошибке. Проверки формата не проверяют содержимое медиафайла.

Запустите [пример](../../crates/ag2/examples/media.rs) командой `cargo run -p ag2 --example media`. Он проверяет один ответ в обычном и потоковом режимах, чтение истории и следующий ход без API-ключа.

## Локальные навыки

Флаг `skills` подключает чтение каталогов [Agent Skills](https://agentskills.io/specification). Приложение указывает доверенные папки с подкаталогами вида `report/SKILL.md`. В начале файла нужен YAML-заголовок между строками `---` с именем `name` и кратким `description`. После него идут инструкции в Markdown.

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

Для одного каталога используйте `SkillsToolkit::discover(path).await?`. Метод `search` ищет по имени и описанию без учёта регистра. `select` ограничивает и видимые имена, и доступ при вызове. Последний `LocalRuntime` перекрывает предыдущие. Внутри одного `LocalRuntime` основной путь имеет приоритет над `extra_path`. По умолчанию отсутствующий каталог даёт пустой список, повреждённые описания пропускаются, пропущенное имя берётся из названия папки. `.strict()` требует соответствия имени папке и останавливает загрузку при ошибке описания.

Вызов `.tools(skills)` даёт модели `list_skills`. Плагин помещает тот же каталог в системную инструкцию при запуске. Модель видит имена, описания и пути к `SKILL.md`. Если каталог пуст, плагин ничего не добавляет. `load_skill` читает инструкции, `read_skill_resource` доступен при наличии перечисленных ресурсов. При изменении заголовка повторите поиск. Содержимое инструкций и ресурсов считывается с диска при каждом вызове.

Используйте доверенные каталоги без секретов. Скрытые файлы, `scripts/`, символические ссылки и файлы с несколькими жёсткими ссылками на Unix не попадают в выдачу. Компоненты открываются [относительно родительской папки](https://docs.rs/cap-fs-ext/latest/cap_fs_ext/trait.DirExt.html). Заголовок ограничен 64 КиБ, тело инструкции 1 МиБ. В списке до 50 ресурсов глубиной до 32 папок. Чтение ограничено 100 000 символов. [Пример](../../crates/ag2/examples/skills.rs) и [сравнение с Python](../../tests/compatibility/compare_skills.py) используют временные папки.

## Поисковые инструменты

Включите флаг выбранного сервиса. Каждый пакет предоставляет обычный `Tool` с единственным аргументом `query`. Например, с флагом `tavily` приложение может предложить агенту поиск по новостям и задать предел в три ссылки.

```rust
use ag2::{Agent, Provider, tools::{TavilySearchTool, tavily::{TavilyOptions, Topic}}};

fn researcher<P: Provider>(model: P) -> Agent<String, P> {
    let news = TavilySearchTool::new()
        .options(TavilyOptions { topic: Some(Topic::News), ..Default::default() })
        .max_results(3);
    Agent::new("desk", model).tool(news)
}
```

| Флаг | Инструмент | Источник и результат |
| --- | --- | --- |
| `duckduckgo` | `DuckDuckSearchTool` | [HTML-версия DuckDuckGo](https://duckduckgo.com/duckduckgo-help-pages/features/non-javascript) без ключа. По умолчанию до пяти ссылок с заголовком и отрывком, [регион и безопасный поиск](https://duckduckgo.com/duckduckgo-help-pages/settings/params/) заданы как `us-en` и `Moderate`. Разметка сайта может меняться. При проверке доступа поиск останавливается. |
| `tavily` | `TavilySearchTool` | [Tavily Search](https://docs.tavily.com/documentation/api-reference/endpoint/search) использует `TAVILY_API_KEY`. Результат включает оценки, по запросу также текст страниц, ответ и адреса изображений. |
| `perplexity` | `PerplexitySearchToolkit` | `PERPLEXITY_API_KEY`. Метод `.search()` возвращает инструмент [ранжированного поиска](https://docs.perplexity.ai/api-reference/search-post), `.answer()` даёт ответ Sonar с цитатами и отдельными частями для изображений. Через `.tools(kit)` можно подключить оба. |

Укажите ключ через окружение или `.api_key(...)`. Выбирайте адрес и HTTP-клиент только из доверенной конфигурации. Переменные конкретного запуска доступны в `.options_with(|vars, options| ...)`. Для прямого запроса используйте `.run("rust").await`. В `SearchError::RateLimited` поле `retry_after` содержит число секунд, если сервис его передал. Автоматического повтора нет.

Как и [AG2 1.4.5](https://github.com/ag2ai/ag2/tree/v1.4.5/ag2/tools/search), Sonar отправляет синхронный запрос на `/chat/completions`. Perplexity [переводит такие запросы на Agent API](https://docs.perplexity.ai/docs/agent-api/migrate-from-sonar/overview). У Sonar `.max_results(...)` ограничивает только список найденных страниц в ответе, сохраняя нумерацию цитат. [Локальный пример](../../crates/ag2/examples/search.rs) и [сравнение с Python](../../tests/compatibility/compare_search.py) обходятся без внешних запросов.

## Встроенные инструменты провайдеров

Подключите нужные пакеты через флаги, например `openai`. Добавьте инструмент к конфигурации модели до создания агента или `DynProvider`. Объявления действуют при каждом вызове этой конфигурации, включая повторные раунды.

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

Матрица описывает возможности адаптеров по [AG2 1.4.5](https://github.com/ag2ai/ag2/tree/v1.4.5/ag2/tools/builtin). Доступность зависит и от версии модели, аккаунта и региона.

| API | `ag2::builtin` | Параметры и результат |
| --- | --- | --- |
| [OpenAI Responses](https://developers.openai.com/api/docs/guides/tools-web-search) | `WebSearchTool`, `FileSearchTool::OpenAI`, `ImageGenerationTool`, `McpServerTool`, `ToolSearchTool` | Разрешённые домены и URL. [Векторные хранилища](https://developers.openai.com/api/docs/guides/tools-file-search) возвращают текст и баллы при `include_results`. [Изображение](https://developers.openai.com/api/docs/guides/tools-image-generation) находится в `parts` того же ответа по индексу `output_part`. |
| [Anthropic Messages](https://platform.claude.com/docs/en/agents-and-tools/mcp-connector) | `WebSearchTool`, `WebFetchTool`, `McpServerTool`, `ToolSearchTool` | Лимит использований, списки доменов, ссылки, текст или PDF. `use_cache` с версии 20260309, `response_inclusion` с 20260318. Для MCP можно ограничить имена функций или заблокировать их. |
| [Gemini](https://ai.google.dev/gemini-api/docs/file-search) | `WebSearchTool`, `WebFetchTool`, `GoogleMapsTool`, `FileSearchTool::Gemini` | [URL Context](https://ai.google.dev/gemini-api/docs/url-context) без настроек, координаты и виджет карт. Поиск по `store_names` с фильтром и номерами страниц подключается отдельно от других встроенных инструментов. |
| [Vertex AI](https://cloud.google.com/vertex-ai/generative-ai/docs/grounding/grounding-with-google-maps) | `WebSearchTool`, `WebFetchTool`, `GoogleMapsTool` | Можно исключить домены из поиска. В результатах есть ссылки, названия и идентификаторы мест. |
| [xAI Responses](https://docs.grok.com/developers/tools/web-search) | `WebSearchTool`, `XSearchTool`, `McpServerTool` | До пяти доменов или до 20 [аккаунтов X](https://docs.grok.com/developers/tools/x-search) без @, даты, ссылки и цитаты. |
| [Z.ai](https://docs.z.ai/api-reference/llm/chat-completion) | `WebSearchTool`, `RetrievalTool` | Размер контекста и ссылки из `web_search`. Для базы `knowledge_id` сервис может вернуть только текст ответа. |
| [Mistral Chat](https://github.com/ag2ai/ag2/blob/v1.4.5/ag2/config/mistral/mistral_client.py) | `ImageGenerationTool` | Без параметров. Клиент возвращает URL изображения, загрузку контролирует приложение. |

Остальные конфигурации, в том числе OpenAI Chat Completions и Decisions, отклоняют `.builtin(...)`. До HTTP проверяются тип инструмента, сочетания параметров, конфликт с `extra_body` и ссылки на функции текущего раунда. Для [поиска инструментов](https://developers.openai.com/api/docs/guides/tools-tool-search) перечислите имена зарегистрированных функций в `ToolSearchTool.defer`. Поиск выполняет сервис, выбранная функция по-прежнему проходит локальные проверки и подтверждение.

Подключайте только доверенный HTTPS-сервер [удалённого MCP](https://developers.openai.com/api/docs/guides/tools-connectors-mcp). Провайдер получает учётные данные и может вызвать инструмент без локального подтверждения. Для OpenAI используется `require_approval: never`. Задайте непустой `allowed_tools`, если нужно ограничить доступ. По умолчанию разрешены все функции сервера. Локальный лимит вызовов инструментов на действия провайдера не распространяется.

Список `builtin_results` содержит наблюдаемые действия одного ответа в `ModelResponse` или всех раундов запуска в `AgentReply`. В истории это пары событий вызова и результата. При восстановлении они не запускают локальные функции. Содержимое ответов, аргументы и прочитанные документы могут быть конфиденциальными. [Проверки на локальном HTTP](../../crates/ag2/tests/builtin.rs) и [сравнение с Python](../../tests/compatibility/compare_builtins.py) не требуют платных ключей.

## Исполнение кода у провайдера

Подключите `ag2::builtin::CodeExecutionTool::Auto` через `.builtin(...)?`. Код исполняет сервис. Команды, stdout, stderr и файлы доступны через `builtin_results` в зависимости от API. Текст ответа ассистента остаётся в `body`.

| Провайдер | Инструмент | Результат |
| --- | --- | --- |
| [OpenAI Responses](https://developers.openai.com/api/docs/guides/tools-code-interpreter) | Интерпретатор с автоматическим или выбранным контейнером | Журнал, изображения, ID контейнера и ссылки на файлы из аннотаций |
| [OpenAI Responses, оболочка](https://developers.openai.com/api/docs/guides/tools-shell) | `ShellTool::default()`, `ShellTool::Auto { allowed_domains }` или `container.shell()?` | Результаты по `call_id`, код выхода или таймаут. `ShellCommandChunk` и `ShellOutputChunk` доступны подписчикам только во время выполнения |
| [Anthropic](https://platform.claude.com/docs/en/agents-and-tools/tool-use/code-execution-tool) | `Auto` или `CodeExecutionTool::Anthropic(version)` | Вывод, код завершения, ошибки, файлы и сведения о контейнере в `reply.metadata["container"]` |
| [Gemini](https://ai.google.dev/gemini-api/docs/code-execution) и Vertex AI | `Auto` | Код, язык, статус и вывод |
| [xAI Responses](https://docs.grok.com/developers/tools/code-execution) | `Auto` | Код и возвращённые сервисом результаты |

### Контейнеры OpenAI

`ag2-openai` предоставляет [управление контейнерами](https://developers.openai.com/api/reference/resources/containers/methods/create). В пакете `ag2` включите флаг `openai`. Работа с реальным контейнером и вызовы модели могут быть платными.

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

`create` возвращает владельца. Освободите ресурс через `release().await` и при ошибке повторите операцию с тем же объектом. Автоматического удаления при уничтожении объекта нет. Для временного доступа по существующему ID вызовите `manager.select(id).await?`. Полученный объект позволяет запускать код и читать файлы. Удалять контейнер с его помощью нельзя.

`info().expires_at()` оценивает срок по последней известной активности в секундах Unix. `refresh().await` обновляет статус и оценку, `files().await` читает все страницы. `download` проверяет принадлежность файла. Храните историю как закрытые данные, поскольку она включает исходный код, результаты и имена файлов.

[Пример с локальным сервером](../../crates/ag2/examples/managed_code.rs) выполняется командой `cargo run -p ag2 --features openai --example managed_code`. [Проверки](../../crates/ag2/tests/managed_code.rs) и [сравнение с AG2](../../tests/compatibility/compare_containers.py) работают без доступа к платным API.

## Провайдеры

Передайте имя модели в конструктор, например `OllamaConfig::new("my-model")`. Конфигурации доступны в `ag2::config`. Для собственного HTTP-сервера используйте `.base_url(...)`, для потока текста — `.streaming(true)`. Указывайте только доверенные адреса, поскольку клиент передаёт серверу ключ и сообщения диалога.

| Пакет | Конфигурация | Переменные окружения |
| --- | --- | --- |
| `ag2-openai` | `OpenAIResponsesConfig`, `OpenAICompletionsConfig`, [`OpenAIDecisionsConfig`](#openai-decisions) | `OPENAI_API_KEY` |
| `ag2-anthropic` | `AnthropicConfig` | `ANTHROPIC_API_KEY` |
| `ag2-gemini` | `GeminiConfig`, [`GeminiDecisionsConfig`](#gemini-decisions) | `GEMINI_API_KEY` или `GOOGLE_API_KEY` |
| `ag2-ollama` | `OllamaConfig` | Для локального сервера ключ необязателен. Можно задать `OLLAMA_API_KEY` |
| [`ag2-mistral`](https://docs.mistral.ai/api/endpoint/chat) | `MistralConfig` | `MISTRAL_API_KEY` |
| [`ag2-xai`](https://docs.grok.com/developers/rest-api-reference/inference/chat-completions) | `XAIConfig` | `XAI_API_KEY` |
| [`ag2-zai`](https://docs.z.ai/api-reference/llm/chat-completion) | `ZAIConfig` | `ZAI_API_KEY` |
| [`ag2-dashscope`](https://www.alibabacloud.com/help/en/model-studio/qwen-api-via-dashscope) | `DashScopeConfig` | `DASHSCOPE_API_KEY` |
| [`ag2-vertexai`](https://docs.cloud.google.com/vertex-ai/generative-ai/docs/reference/rest/v1/projects.locations.publishers.models/generateContent) | `VertexAIConfig` | `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION`, `GOOGLE_OAUTH_ACCESS_TOKEN` |
| [`ag2-bedrock`](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_Converse.html) | `BedrockConfig` | `AWS_REGION`, [`AWS_BEARER_TOKEN_BEDROCK`](https://docs.aws.amazon.com/bedrock/latest/userguide/api-keys-use.html) |
| [`ag2-typesafe`](https://github.com/typesafe-docs/typesafeai/blob/main/docs/09-api-reference.md) | `TypeSafeConfig` | `TYPESAFE_API_KEY` |

Для классификации передайте `TypeSafeConfig::default()`, добавьте `.prompt("Нужно ли срочно ответить?")` и `.response_schema::<bool>()`. Можно описать несколько вопросов полями структуры с комментариями `///`. Поддерживаются строки из перечисления, числа от 0 до 1 с ограничениями в схеме, оценки по описанным уровням и `BoundingBox` с изображением PNG или JPEG. Инструменты и потоковый режим для этого провайдера недоступны.

Для каждого провайдера есть отдельная фича. Например, `features = ["mistral"]` подключает `ag2-mistral`. Mistral принимает изображения, документы и ссылки на файлы по ID. xAI работает через HTTP Chat Completions с текстом и изображениями пользователя, а для файлов по ID использует Responses. Для Z.ai схема ответа передаётся в системном сообщении в режиме JSON. Этот адаптер принимает текст и данные JSON, поддерживает `.thinking(false)` и `.tool_stream(true)`. DashScope использует нативный мультимодальный API для текста и изображений. Укажите адрес своего региона и рабочей области до `/api/v1` включительно через `.base_url(...)`.

Vertex AI поддерживает `.project(...)`, `.location("global")` и `.access_token(...)`. При долгой работе задайте `.token_source(|| async { ... })` с результатом `Result<String, ag2::Error>`, чтобы обновлять токен через свой клиент авторизации. Передавайте адрес с версией API в `.base_url(...)`.

Bedrock требует регион через `.region(...)`, `AWS_REGION` или `AWS_DEFAULT_REGION`. Для [подписи SigV4](https://docs.rs/aws-sigv4/latest/aws_sigv4/http_request/) можно передать `.credentials_provider(...)` из AWS SDK. Без него клиент ищет ключ Bedrock, затем переменные `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` и необязательную `AWS_SESSION_TOKEN`. Используйте провайдер SDK, если нужны профили AWS или роли. При `.streaming(true)` клиент читает бинарный [ConverseStream](https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_ConverseStream.html). Поддерживаются изображения, документы и видео в виде байтов.

Для выбора провайдера во время выполнения используйте `DynProvider::new`. Свой клиент реализует `Provider` и отправляет фрагменты текста через `DeltaSink`.

## OpenAI Decisions

OpenAI Decisions, Gemini Decisions и TypeSafe различают скалярный ответ и именованную структуру с единственным полем `data`. У структуры имя вопроса остаётся `data`. У скаляра оно равно `answer`. При импорте скаляра из Python `AgentSpec` задайте вопрос в `response_schema.description`. Подсказка о JSON в описании поля `data` в запрос не попадает. Повторный экспорт сохраняет исходную спецификацию. Для новых скалярных обёрток Rust резервирует заголовок схемы `ag2::Embedded`.

С feature `openai` тип результата задаёт вопросы для `POST /v1/decisions`. Например, агент проверяет, просит ли клиент вернуть платёж.

```rust
use ag2::{Agent, config::OpenAIDecisionsConfig};

let model = OpenAIDecisionsConfig::default().boolean_threshold(0.7);
let desk = Agent::new("desk", model).prompt("Is this a refund request?");
let reply = desk.ask_as::<bool>("Please return my payment").await?;
let refund = reply.content;
let details = &reply.metadata["answers"];
```

Для `bool` ответ положительный, если вероятность не ниже порога (по умолчанию 0.5). Число с границами 0 и 1 возвращает саму вероятность. Строковый enum задаёт варианты ответа. Для шкалы опишите в JSON Schema последовательные целые значения от нуля и названия уровней в `oneOf` с `const` и `title`. Оценка округляется до ближайшего уровня, на середине выбирается чётный.

Для нескольких вопросов используйте плоскую структуру с обязательными полями (до 400). Комментарии `///` у полей задают вопросы, у вариантов enum — пояснения. В [примере](../../crates/providers/ag2-openai/examples/openai_decisions.rs) показаны все четыре формы. В `metadata["answers"]` сохраняются детали одного ответа или карта по именам полей. Статистика доступна в `usage_report.total`.

`question_instructions` дополняет общий промпт, а `question_parts` позволяет добавить к вопросу изображения по URL. В самом сообщении поддерживаются текст, JSON как текст и встроенные изображения. Инструменты и потоковый режим недоступны. Неподдерживаемая схема отклоняется до отправки, неизвестная метка и отказ модели возвращают ошибку. [Проверка с AG2](../../tests/compatibility/compare_openai_decisions.py) работает локально без ключа.

## Gemini Decisions

С feature `gemini` используйте `GeminiDecisionsConfig` для Gemini Developer API. По умолчанию модель `gemini-decision-1` получает один запрос `POST /v1beta/decisions`.

```rust
use ag2::{Agent, config::GeminiDecisionsConfig};

let model = GeminiDecisionsConfig::default()
    .boolean_threshold(0.75)
    .descriptions([("true", "The receipt is visible."), ("false", "No receipt.")]);
let desk = Agent::new("desk", model).prompt("Has the customer sent a receipt?");
let reply = desk.ask_as::<bool>("I lost my receipt").await?;
let probability = &reply.metadata["answers"]["noul"];
```

Подходят те же типы, что и для [OpenAI Decisions](#openai-decisions). Для оценок Gemini выбирается самый вероятный уровень шкалы. Если в ответе нет вероятностей допустимых уровней, используется ближайший к среднему баллу. В [примере](../../crates/providers/ag2-gemini/examples/gemini_decisions.rs) показаны четыре формы вопросов и смешанный ввод. Допускаются до 1000 полей с именами из 1–64 латинских букв, цифр, `_` или `-`. У категорий и шкал от 2 до 255 вариантов.

Текст сообщения, JSON, изображения, аудио, видео и PDF передаются последовательно. Для HTTPS-ссылок и загрузок Gemini Files нужно подходящее расширение файла. Загрузить файл можно через `GeminiConfig::files()`. Ответы сопоставляются по имени. Если поле пропущено, тип неверен или запрос заблокирован, возвращается ошибка. Стриминг и инструменты недоступны. [Сверка с AG2](../../tests/compatibility/compare_gemini_decisions.py) использует локальные ответы.

## Поток событий

Подпишитесь до запуска. Очередь `Wait` при заполнении приостанавливает отправителя. Читайте события параллельно с работой агента. Следующий код можно выполнить внутри асинхронной функции с результатом `Result<(), ag2::Error>`. Нужен флаг `testing`.

```rust
use ag2::{Agent, Event, OverflowPolicy, testing::{Step, TestConfig}};

let model = TestConfig::new([Step::Stream(vec!["Привет".into(), "!".into()])]);
let agent = Agent::new("demo", model);
let mut run = agent.run("Начнём")?;
let mut events = run.subscribe(8, OverflowPolicy::Wait).await?;
run.start();
while let Some(event) = events.recv().await {
    if let Event::TextDelta(text) = event {
        print!("{text}");
    }
}
let reply = run.result().await?;
assert_eq!(reply.body, "Привет!");
reply.conversation.close().await;
```

`run.subscribe` получает события одного запуска до закрытия очереди. `conversation.subscribe` остаётся активной между репликами. `DropNewest` считает пропуски в `missed()`, `Error` возвращает ошибку доставки. При уничтожении `AgentRun` запрашивается отмена. Метод `cancel().await` дожидается очистки, а `detach()` возвращает дескриптор фоновой задачи.

## AG-UI

Метод `ag2::ag_ui::AGUIStream::new(agent).router()` создаёт маршрут Axum. GET возвращает возможности агента, POST передаёт [события AG-UI](https://docs.ag-ui.com/concepts/events) по SSE. В примере работает тестовая модель. Запустите сервер и выполните запрос во втором терминале.

```bash
cargo run -p ag2 --features ag-ui --example ag_ui
```

```bash
curl -N http://127.0.0.1:8080/ -H 'Content-Type: application/json' \
  -d '{"threadId":"t","runId":"r","protocolVersion":"1.0","messages":[{"role":"user","id":"u","content":"Hi"}]}'
```

При каждом новом запросе передавайте переписку целиком. Каждому обычному запуску соответствует отдельная история. Чтобы продолжить после выполнения инструмента в браузере, добавьте в историю вызов ассистента и результат с тем же идентификатором. Сервер не исполняет заново вызовы из истории. При закрытии потока агент отменяет активный запрос. Адаптер возвращает снимок входного состояния и по умолчанию обрабатывает клиентский контекст и системные инструкции как пользовательские данные.

Перед публикацией добавьте аутентификацию. Разделяйте экземпляры адаптера между группами с разными правами. Включайте `.trusted_prompts(true)` только для доверенных авторов инструкций, а `.client_approvals(true)` только для клиентов, которым разрешено подтверждать серверные инструменты. Чтобы продолжить после запроса подтверждения, укажите тот же `threadId`, новый `runId`, `messages: []` и `"resume":[{"interruptId":"…","status":"resolved","payload":true}]`. Для отказа передайте `false`. Каждый идентификатор срабатывает один раз. По умолчанию в памяти остаётся до 256 запросов на 15 минут. Срок проверяется при обращении.

С установленным `ag2[ag-ui]==1.4.5` можно проверить формат событий через `python3 tests/compatibility/compare_ag_ui.py`.

## MCP

Флаг `mcp` подключает пакет `ag2-mcp` на базе [официального SDK](https://github.com/modelcontextprotocol/rust-sdk). [Пример](../../crates/ag2/examples/mcp.rs) запускает второго агента как дочерний процесс и вызывает его через stdio. Команда `cargo run -j 1 -p ag2 --features mcp --example mcp -- --serve` запускает только сервер. Оставьте stdout для сообщений протокола.

Подключите инструменты доверенного HTTP-сервера в асинхронном коде.

```rust
use ag2::mcp::McpToolkit;

let tools = McpToolkit::http("http://127.0.0.1:8000/mcp")
    .allowed_tools(["lookup", "search"])
    .prefix("docs_")
    .connect().await?;
let agent = agent.tools(tools.clone());
```

`connect` загружает весь каталог. Фильтры `allowed_tools` и `blocked_tools` применяются по исходному имени. Модель видит `docs_lookup`, сервер получает `lookup`. Локальное определение приоритетнее удалённого. При конфликте между серверами выигрывает первый. Метод `approval_required()` до `connect` включает подтверждение для всех инструментов этого каталога. Завершив работу, вызовите `tools.close().await` для отключения всех копий.

Клиент создаёт отдельную сессию для каждого вызова. Для stdio передайте в `McpToolkit::stdio` фабрику `tokio::process::Command` с фиксированными аргументами и ограниченным окружением. По умолчанию клиент отправляет `initialize`, метод `auto_discover()` сначала пробует `server/discover`. Стандартные ограничения составляют 30 секунд на операцию, 1 МиБ на сообщение и 1000 страниц каталога.

Сервер `McpServer::new(agent)` публикует инструмент `ask` с обязательным `message` и необязательным `context`. В режиме с рукопожатием реплики одной сессии разделяют историю. В новом режиме для продолжения передайте `conversation` из поля `_meta["ai.ag2/conversation"]` предыдущего ответа. Сервер хранит до 1024 диалогов в памяти. Настройте `conversations` для ограничения числа и времени жизни диалогов или `stateless()` для независимых запросов без идентификаторов.

`http_service` возвращает сервис Tower для маршрута `/mcp`. Размещайте его за проверкой пользователя. Создавайте отдельный сервер для каждого доверенного контекста доступа. Идентификатор диалога сам по себе даёт доступ к его истории. Запросы с заголовком `Origin` требуют явного разрешения источника. SDK доступен через `ag2::mcp::rmcp`.

## Инструменты и Froodi

`#[tool]` строит схему из именованных параметров функции и описание из документации. Для ручной реализации используйте `Tool` с типами `Input`, `Output` и `Error`. Синхронные функции выполняются на потоке Tokio. Блокирующее чтение и тяжёлые вычисления выносите в `spawn_blocking`.

Параметры `Inject<T>`, `InjectTransient<T>` и `Context` скрыты от модели. Зависимости регистрируются в Froodi. Передайте копию контейнера через `.typed_container(app.clone())` или `.container(app.clone())` и закройте внешний контейнер после диалогов. Froodi проверяет типизированный граф регистраций. Поиск конкретной зависимости инструмента выполняется при вызове. [Тесты жизненного цикла](../../crates/ag2/tests/lifecycle.rs) показывают обе формы.

Диалогу соответствует `Session`, реплике — `Request`, вызову инструмента — `Action`. Для вложенной операции используйте `context.step(|step| async move { ... })`. Явный вызов `conversation.close().await` дожидается завершения работы с ресурсами сессии.

Параллельное исполнение инструментов включено по умолчанию. `Concurrency::Limited` ограничивает число одновременных вызовов, `Sequential` выполняет их по одному. Модель получает результаты в порядке исходных вызовов. По умолчанию детали ошибок остаются в `reply.tool_errors`. Обработчик `ToolErrors::Public` отвечает за очистку текста, передаваемого модели. Для промежуточной обработки применяйте Tower через `Agent::model_layer` и `RegisteredTool::layer`.

## Ввод от человека

Подключите асинхронный обработчик `HumanInputHandler::new` или создайте очередь `let (handler, mut inbox) = HumanInputHandler::channel(8)?;`. Передайте обработчик агенту через `.human_input(handler)` или одной реплике через `RunOptions`. В [примере для терминала](../../crates/ag2/examples/human.rs) клиент отвечает через stdin.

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

- Для формы используйте `HumanQuestion::<Address>::new("Address?").validate(|a| a.valid())`. Типу нужны `Deserialize` и `JsonSchema`. Добавьте `#[serde(deny_unknown_fields)]`, если лишние поля запрещены. Схема описывает данные, а проверку выполняют десериализатор и правила приложения.
- `inbox.recv().await` возвращает `PendingInput`. Отправьте клиенту `pending.request()` с текстом, схемой, идентификаторами и тайм-аутом в секундах. Сопоставьте аутентифицированного клиента с диалогом. Передайте идентификатор диалога, возвращённый ID вопроса и JSON в `pending.answer(chat.id(), &id, value)`. Метод `pending.decline(chat.id(), &id)` завершает ожидание отказом.
- Неверную форму можно исправить до истечения срока. Отмена запуска, закрытие диалога при прямом запросе и успешный ответ делают повторный ответ недействительным. Время ожидания включает отправку в очередь или работу обработчика.
- `chat.human().input(...)` запрашивает текст напрямую, а `ctx.human.ask(...)` доступен в динамических инструкциях и плагинах. Вопросы активны только в текущем процессе. История не записывает их автоматически. Результат инструмента виден модели и попадает в историю, поэтому возвращайте только нужные данные.
- При отсутствии обработчика, отказе и истечении времени возвращается `HumanInputError`. Если инструмент передаёт ошибку выше, запуск останавливается без подстановки ответа. Для прерванного инструмента действуют обычные правила восстановления. Подтверждение действия остаётся отдельной операцией.

## Хранилище знаний SQLite

Включите флаг `sqlite` у `ag2` или подключите пакет `ag2-sqlite`. Он собирает SQLite вместе с библиотекой. После перезапуска откройте тот же файл.

```rust
use ag2::{KnowledgeStore, storage::SqliteKnowledgeStore};

let db = SqliteKnowledgeStore::open("data/agent.db").await?;
let offset = db.append("/notes/log", "ёж\n".as_bytes()).await?;
let notes = db.read_range("/notes/log", offset, None).await?;
let versions = db.list_versions_under("/notes").await?;
```

Клоны используют одно подключение. Запись берёт блокировку SQLite через `BEGIN IMMEDIATE` до чтения длины и версии. Даже у отдельных подключений `append` возвращает смещение своего фрагмента в байтах. Блокирующие операции выполняются в пуле Tokio. Отмена ожидания после запуска операции не гарантирует отмену самой записи.

[Проверка с AG2 1.4.5](../../tests/compatibility/compare_sqlite.py) изменяет копию закрытой базы и сверяет таблицу `entries(path TEXT PRIMARY KEY, content BLOB NOT NULL, version INTEGER NOT NULL DEFAULT 0)` с новым файлом. Для обмена записывайте UTF-8 и выбирайте диапазоны по границам символов. Rust допускает любые байты, сворачивает `.`, отклоняет `..`, обратную косую черту и NUL. Корень всегда существует и служит каталогом. Python может вернуть `False` для пустого корня.

`list_versions_under` возвращает снимок без обратных вызовов Python `on_change`. При записи Rust учитывает максимум в таблице и на текущем подключении. Python использует локальный счётчик, поэтому после открытия номера могут отличаться. После удаления ключей и повторного открытия значения могут использоваться снова.

## Подтверждение и восстановление

Зарегистрируйте `RegisteredTool::new(tool).approval_required()`. Сервис Tower в `.approval_handler(...)` может вернуть решение во время запроса. Без обработчика агент сохраняет пакет и возвращает `Error::ApprovalRequired(pending)`. Проверьте права пользователя и все аргументы. Для продолжения вызовите `agent.approve(*pending, allow).await`. Решение относится ко всем защищённым вызовам пакета. Встроенные хранилища атомарно снимают ожидающее подтверждение. Это защищает от двойного подтверждения, но внешний побочный эффект всё равно требует собственной идемпотентности.

Сохраняйте историю в `Arc::new(ag2::storage::FsHistory::new(path))` через `.history(...)` или используйте `RedisHistory::connect(url).await?`. При перезапуске откройте тот же диалог и вызовите `recover()`. Автоматический повтор разрешён по умолчанию только для инструментов, отмеченных `.idempotent()`. При `Error::Unresolved` сначала проверьте состояние внешней операции. Для переноса сохраните копию исходной истории и используйте новый диалог.

`KnowledgeStore` хранит байты отдельно от `History`, а `EventBus` доставляет события в реальном времени. Используйте разные закрытые каталоги для `FsHistory` и `FsKnowledgeStore`. Логи `knowledge::EventLogWriter` содержат сообщения и аргументы инструментов. Ограничивайте доступ к ним.

## Перенос прерванного диалога

Передайте `Replay::inspect` копию доверенных событий. Проверка не вызывает модель и инструменты и не меняет хранилище. Для JSONL используйте `knowledge::decode_checked` или `EventLogWriter::load_checked` с флагом `knowledge`. Они останавливаются на повреждённой строке. Обычный `decode` пропускает такие строки и подходит для просмотра.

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

| Результат проверки | Следующий шаг |
| --- | --- |
| `Model` или `FinalTool` | Передайте `replay.into_events()` в `agent.resume(...)`. Если инструмент уже завершил ход, модель не вызывается |
| `Tools` | Проверьте незавершённые вызовы. Rust пропускает записанные результаты и по умолчанию повторяет только идемпотентные операции. Клиентские инструменты требуют ответа клиента |
| `PendingApproval` | Вернитесь к исходному диалогу, вызовите `recover()` и проверьте полномочия перед решением. Перенос ожидающего подтверждения запрещён |
| `Finished` | Ответ уже записан. Для новой реплики продолжайте исходный диалог или добавьте в копию новый `Event::request` |

Если внешний сервис успел выполнить операцию до сбоя, получите её результат по идентификатору и вызовите `replay.resolve([(id, result)])?`, где `result` имеет тип `ToolResult`. Сохранённые ответы заменить нельзя. Без достоверного результата не повторяйте необратимое действие. При следующем сбое продолжайте через `conversation.recover()` на стороне получателя. Повторный импорт старой копии в новый диалог не знает о позднейших операциях.

[Пример Rust](../../crates/ag2/examples/replay.rs) и [сравнение с Python](../../tests/compatibility/compare_replay.py) показывают четыре границы прерывания пакета. Для Python приложение явно декодирует доверенные типы и соединяет имеющиеся и проверенные результаты в порядке вызовов перед `Agent.resume`.

## Несколько агентов

Вызов `parent.tool(child.as_tool("Проверить расчёт"))` добавляет инструмент `task_<имя>` с полями `objective` и необязательным `context`. По умолчанию дочерний агент разделяет `App` и создаёт собственную сессию. Настройте `Inheritance`, если нужна общая сессия или независимый контейнер.

`Limits` задаёт глубину, число обращений к моделям и инструментам, время и токены на запуск с учётом дочерних агентов. Локальные ограничения дочернего агента можно изолировать или передать родителю через `ChildFailure`. Общий лимит останавливает запуск. Мягкий режим учитывает фактический расход и допускает превышение в последнем запросе. Строгий требует гарантированную верхнюю границу `Provider::token_bound` до отправки запроса.

Для следующего вызова учитывается большее из двух значений — `total_tokens` и сумма известных счётчиков входа и выхода. Если общий расход неизвестен и один из счётчиков отсутствует, строгий режим удерживает весь резерв этого вызова. В отчёте остаются только фактически сообщённые данные. Это же правило действует при создании сводок и обновлении памяти.

Для общения равноправных агентов включите `network`. [Пример команды](../../crates/ag2/examples/team.rs) регистрирует агентов в `Hub`, открывает `Discussion` и выполняет три хода. Также доступны `Consulting`, `ConversationProtocol`, `Workflow` и собственные реализации `ChannelProtocol`. Журнал `FileWal` позволяет восстановить состояние канала. Код обработчиков нужно зарегистрировать заново.

## Задачи и контрольные точки

`Task` работает без Hub. Владелец задаёт публичное описание работы и получает через `subscribe()` начало, изменения прогресса и ровно одно конечное событие. Поля прогресса объединяются по ключу. Контрольная точка записывается отдельно, и её содержимое выбирает приложение.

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

- `MemoryKnowledgeStore` в [примере](../../crates/ag2/examples/tasks.rs) хранит данные в процессе. Для перезапуска передайте выделенный `FsKnowledgeStore` или `RedisKnowledgeStore` в `KnowledgeCheckpoints` либо реализуйте `CheckpointStore`. Не открывайте этот каталог инструментам модели. Берите ID владельца из аутентифицированного приложения. При возобновлении создаётся новый ID, а до начала работы проверяются исходный ID и владелец.
- Присоедините задачу к агенту через `agent.run("go")?.with_task(task.clone())?`. В `#[tool]` объявите параметр `task: ag2::Task` или используйте `ctx.task` типа `Option<Task>`. В схеме аргументов модели этот параметр отсутствует. При делегировании у дочерней задачи свои ID и прогресс, а в метаданных доступны путь, ID родителя и вызова инструмента.
- Срок `Task` и `Limits.timeout` включает ожидание своей очереди в диалоге. Отменённый в очереди запуск пропускает модель и инструменты. Если срок истёк во время доставки уже готового результата, владелец сохраняет итог в `terminal()`. Завершение ресурсов Froodi дожидается очистки.
- `task.cancel()` запрашивает отмену, `task.expire()` завершает срок досрочно. Для автоматического истечения укажите `.ttl(duration)` в конструкторе. Состояние доступно через `metadata()`, результат завершения через `terminal()`. Локальный канал хранит последние 64 события. Медленный подписчик может получить `Lagged`, итог остаётся доступен владельцу.
- Описание задачи, прогресс и возвращённый результат видны наблюдателям. Не возвращайте секретные данные из `run`. Возобновление передаёт сохранённое состояние новой операции. Приложение определяет, с какого шага продолжить.

## Фоновые агенты

Зарегистрируйте `worker.as_background_tool("Поиск по каталогу")`. Вызов
`background_task_worker` принимает `objective` и необязательный `context`.
Родитель сразу получает строку `Background task started: <id>`. Готовые
результаты попадают в следующий запрос модели. Между репликами они ждут
следующего `ask` и идут перед новым вводом. Без запроса модель не запускается.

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

- `chat.background(id)` читает состояние и прогресс, `chat.background_events(id)`
  возвращает события только этой задачи. Подписывайтесь на `chat.subscribe` до
  запуска. В `Observation::Child` есть ID, путь и `source_event()`. Потоковые
  фрагменты приходят как `TransientChild` только вживую.
- История родителя хранит журнал дочерних задач под отдельным ключом с
  зарезервированным префиксом `ag2-rs.background.`. Защищайте его так же, как
  основной диалог. При открытии сохранённого диалога `Running` с `live == false`
  означает, что этот процесс не управляет исполнителем. Чтение журнала
  не запускает действия повторно. Для серверного приложения проверяйте права
  пользователя на ID диалога до его открытия.
- При смене хранилища через `.history(...)` агент получает отдельные сессии
  и собственную шину событий. Явно переданная `.event_bus(...)` остаётся
  общей. Разделяйте ID диалогов на ней между пользователями.
- Если хранилище не подтвердило запись итога, вызовите `wait_background` ещё
  раз на той же сессии. При чтении агент проверяет ID события и при необходимости
  повторяет запись. Сама задача выполняется один раз. До подтверждения сохраните
  хотя бы один экземпляр диалога. При потере процесса несохранённый итог пропадёт.
- Действуют общие лимиты, срок задачи родителя и режим `Inheritance`.
  `chat.usage_report()` учитывает и вложенные вызовы после повторного открытия
  диалога. Метод `chat.close()`
  отменяет активные задачи и дожидается очистки ресурсов Froodi.

[Пример с двумя поисками](../../crates/ag2/examples/background.rs) запускается
командой `cargo run -p ag2 --example background`.

## События запуска и делегирования

Включите `.capability("research")` и подпишитесь на `AgentRun` перед запуском. Получатель увидит `Event::Observation` с `TaskStarted`, затем события диалога и итог. Для вызовов без `capability` и `with_task` состав потока прежний. Rust публикует эти наблюдения в шине. Для долговременного аудита сохраните их отдельно. История диалога и запрос к модели их не включают.

| События AG2 | Что сохраняется при чтении | Поведение в Rust |
| --- | --- | --- |
| `TaskStarted`, `TaskProgress` | `task_id`, `agent_name`, `objective`, `spec`, `path`, срок действия и содержимое прогресса | В `objective` попадает заголовок задачи, для `capability` используется имя агента. Текст запроса остаётся в диалоге |
| `TaskCompleted` | `result`, `usage`, UUID потока и расширения | Для произвольного строкового идентификатора диалога создаётся UUID сессии. В собственных событиях Rust использует счётчики запуска |
| `TaskFailed`, `TaskCancelled`, `TaskExpired` | Данные исключения или причина отмены, если они присутствуют | Собственная ошибка провайдера остаётся у вызывающего кода. Наблюдатели видят общее сообщение. При отмене заполненная очередь не задерживает освобождение ресурсов |
| Наблюдатели, сжатие, агрегация и `EventLogFailed` | Имя, стратегия, счётчики, контрольные точки, сведения об ошибках и дополнительные поля | Наблюдения доступны для аудита. Чтение записи не запускает повторную обработку |
| `ChildEvent`, `DownEvent`, их временные варианты, `DeliveryFailed` | Исходное вложенное событие, маршрут, направление, сведения об источнике или причина сбоя | `Delegation::source_event` даёт доступ к содержимому. Вложенное действие не исполняется |
| `ToolErrorEvent`, `ToolNotFoundEvent` | Связь с вызовом, данные исключения и исходного результата | `tool_failure()` различает виды ошибок. В модель и интерфейс попадает только общее сообщение или текст, явно разрешённый через `ToolErrors::Public` |

При повторной записи наблюдений сохраняются `created_at`, дополнительные поля и различие между отсутствующим значением, `null` и пустой строкой. Для обычного `TextDelta` время создаётся заново. Расширенные фрагменты `TextChunk` хранят исходный объект. В Python класс исключения при декодировании нормализуется в `Exception`. Архивы Python могут содержать трассировку с секретами. Не публикуйте исходный JSON.

## Проверка

[GitHub Actions](../../.github/workflows/ci.yml) проверяет изменения в `master` и запросах на слияние. Базовые тесты используют локальные HTTP-серверы и обходятся без ключей моделей. [Проверка флагов](../../ci/check-features.sh) собирает минимальный `ag2`, каждый пакет провайдера отдельно и `full`. Запускайте команды из корня репозитория. Эти настройки оставляют Cargo одно задание и выполняют тесты последовательно.

```sh
export CARGO_BUILD_JOBS=1 RUST_TEST_THREADS=1
rustup toolchain install 1.89.0 --profile minimal
cargo fmt --all -- --check
bash ci/check-features.sh
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
cargo +1.89.0 check --locked --workspace --all-targets --all-features
```

В Linux можно выбрать одно доступное логическое ядро и понизить приоритет. Здесь выбран CPU 0.

```sh
taskset -c 0 nice -n 19 ionice -c 3 env RUST_TEST_THREADS=1 TOKIO_WORKER_THREADS=1 cargo test -j 1 --workspace --all-features --locked
```

Для интеграционных тестов в CI поднимается отдельный Redis 8. Локально укажите адрес одноразового тестового экземпляра. Следующая команда пишет данные в базу 15.

```sh
AG2_TEST_REDIS_URL=redis://127.0.0.1:6379/15 RUST_TEST_THREADS=1 cargo test -j 1 --locked -p ag2-redis --test redis -- --ignored
```

Для сравнения с Python AG2 1.4.5 установите [зафиксированные зависимости](../../tests/compatibility/requirements.txt) в отдельное окружение Python 3.13. Все сценарии работают без внешних моделей.

```sh
python3.13 -m venv target/compat-env
target/compat-env/bin/python -m pip install -r tests/compatibility/requirements.txt
export CARGO_BUILD_JOBS=1
target/compat-env/bin/python tests/compatibility/run.py
```

[Общий запуск](../../tests/compatibility/run.py) находит `compare.py` и все `compare_*.py` в этом каталоге. Каждый сценарий выполняется в отдельном процессе. Добавьте `--list`, чтобы посмотреть список без запуска. Для одной проверки передайте Python путь к файлу сценария.

[Основная проверка](../../tests/compatibility/compare.py) сопоставляет события, вызовы инструментов и продолжение из истории Python. [Проверка событий](../../tests/compatibility/compare_events.py) охватывает отмену, сбой модели, ошибки инструментов и делегирование. [MCP](../../tests/compatibility/compare_mcp.py) проверяет обмен по stdio в обоих направлениях. [AG-UI](../../tests/compatibility/compare_ag_ui.py) сравнивает возможности и порядок событий с потоковой выдачей и без неё. Границы проверки указаны в [статусе переноса](status.md).
