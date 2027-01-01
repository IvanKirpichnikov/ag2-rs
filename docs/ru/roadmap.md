# План переноса AG2 1.4.5 на Rust

[Начало](../../README.ru.md) · [Руководство](guide.md) · [Статус переноса](status.md) · [English](../en/roadmap.md)

**81 задача** · [Выполнено 31](https://github.com/IvanKirpichnikov/ag2-rs/issues?q=is%3Aissue+label%3Aport-1.4.5+is%3Aclosed) · [Открыто 50](https://github.com/IvanKirpichnikov/ag2-rs/issues?q=is%3Aissue+label%3Aport-1.4.5+is%3Aopen) · [Можно начинать 27](https://github.com/IvanKirpichnikov/ag2-rs/issues?q=is%3Aissue+label%3Aport-1.4.5+is%3Aopen+label%3Aready-for-agent)

Цель — перенести публичные сценарии [пакета `ag2` версии 1.4.5](https://github.com/ag2ai/ag2/tree/v1.4.5/ag2) и форматы сохранённых данных. Библиотека работает на Rust без Python. Эталонная реализация на Python нужна для сравнительных проверок. Совместимость с более ранним API `autogen` отдельно не оценивалась.

Отметки отражают состояние [реализации `941d1ef`](https://github.com/IvanKirpichnikov/ag2-rs/tree/941d1ef) при составлении плана. Каждый пункт ведёт в отдельную задачу GitHub. В закрытых задачах есть ссылки на код и проверки, в открытых — критерии приёмки и зависимости. Объём задач разный, поэтому их количество не показывает процент совместимости.

## С чего начать

Сначала стоит настроить проверки в CI (#32) и сверить форматы событий с Python (#33). После #33 можно заняться восстановлением прерванных диалогов (#34). Параллельно можно разрабатывать сервер и клиент A2A (#59, #60).

Этапы группируют задачи по области работы. Очерёдность определяют открытые зависимости. При завершении задачи обновляйте обе версии списка и метку `ready-for-agent` у разблокированных задач. Актуальные статусы доступны [в GitHub](https://github.com/IvanKirpichnikov/ag2-rs/issues?q=is%3Aissue+label%3Aport-1.4.5).

| Этап | Выполнено | Открыто | Можно начинать |
| --- | ---: | ---: | ---: |
| [1. Ядро, инструменты и проверки без ключей](#1-ядро-инструменты-и-проверки-без-ключей) | 12 | 0 | 0 |
| [2. Базовые клиенты моделей](#2-базовые-клиенты-моделей) | 11 | 0 | 0 |
| [3. Хранение, совместная работа и первые интеграции](#3-хранение-совместная-работа-и-первые-интеграции) | 8 | 0 | 0 |
| [4. Совместимость и воспроизводимые проверки](#4-совместимость-и-воспроизводимые-проверки) | 0 | 6 | 5 |
| [5. Сборка агентов, память и фоновые задачи](#5-сборка-агентов-память-и-фоновые-задачи) | 0 | 10 | 6 |
| [6. Возможности моделей и готовые инструменты](#6-возможности-моделей-и-готовые-инструменты) | 0 | 9 | 6 |
| [7. Удалённые агенты и интерфейсы клиентов](#7-удалённые-агенты-и-интерфейсы-клиентов) | 0 | 13 | 5 |
| [8. Наблюдаемость, оценка и голос](#8-наблюдаемость-оценка-и-голос) | 0 | 9 | 4 |
| [9. Проверка переноса и подготовка поставки](#9-проверка-переноса-и-подготовка-поставки) | 0 | 3 | 1 |

## 1. Ядро, инструменты и проверки без ключей

Агент работает на Tokio без Python. `Agent` можно использовать повторно, историю хранит диалог, зависимости предоставляет Froodi. Базовый сценарий сверяет с Python 15 событий.

- [x] [#1 Собрать Rust workspace с выборочными интеграциями](https://github.com/IvanKirpichnikov/ag2-rs/issues/1)
- [x] [#2 Реализовать диалог с типизированным ответом](https://github.com/IvanKirpichnikov/ag2-rs/issues/2)
- [x] [#3 Управлять потоком событий и отменой AgentRun](https://github.com/IvanKirpichnikov/ag2-rs/issues/3)
- [x] [#4 Встроить Froodi в жизненный цикл агента](https://github.com/IvanKirpichnikov/ag2-rs/issues/4)
- [x] [#5 Подключать функции Rust через Tool и `#[tool]`](https://github.com/IvanKirpichnikov/ag2-rs/issues/5)
- [x] [#6 Настроить параллелизм инструментов, ошибки и слои Tower](https://github.com/IvanKirpichnikov/ag2-rs/issues/6)
- [x] [#7 Разделить историю, знания и доставку событий в памяти](https://github.com/IvanKirpichnikov/ag2-rs/issues/7)
- [x] [#8 Подтверждать вызовы и восстанавливать прерванные операции](https://github.com/IvanKirpichnikov/ag2-rs/issues/8)
- [x] [#9 Передавать вложения и завершать диалог из инструмента](https://github.com/IvanKirpichnikov/ag2-rs/issues/9)
- [x] [#10 Продолжать смешанные вызовы с результатами клиента](https://github.com/IvanKirpichnikov/ag2-rs/issues/10)
- [x] [#11 Делегировать задачи агентам с общими лимитами](https://github.com/IvanKirpichnikov/ag2-rs/issues/11)
- [x] [#12 Проверить диалог без ключей и сравнить 15 событий с Python](https://github.com/IvanKirpichnikov/ag2-rs/issues/12)

## 2. Базовые клиенты моделей

Каждый провайдер подключается отдельным пакетом и флагом Cargo. Здесь отмечены клиенты с локальными HTTP-тестами. У разных моделей различаются форматы медиа, поддержка инструментов и потоковой передачи.

- [x] [#13 Подключить OpenAI Responses и Chat Completions через ag2-openai](https://github.com/IvanKirpichnikov/ag2-rs/issues/13)
- [x] [#14 Подключить Anthropic Messages через ag2-anthropic](https://github.com/IvanKirpichnikov/ag2-rs/issues/14)
- [x] [#15 Подключить Gemini через ag2-gemini](https://github.com/IvanKirpichnikov/ag2-rs/issues/15)
- [x] [#16 Подключить Ollama через ag2-ollama](https://github.com/IvanKirpichnikov/ag2-rs/issues/16)
- [x] [#17 Подключить Mistral через ag2-mistral](https://github.com/IvanKirpichnikov/ag2-rs/issues/17)
- [x] [#18 Подключить xAI через ag2-xai](https://github.com/IvanKirpichnikov/ag2-rs/issues/18)
- [x] [#19 Подключить Z.ai через ag2-zai](https://github.com/IvanKirpichnikov/ag2-rs/issues/19)
- [x] [#20 Подключить DashScope через ag2-dashscope](https://github.com/IvanKirpichnikov/ag2-rs/issues/20)
- [x] [#21 Подключить Vertex AI через ag2-vertexai](https://github.com/IvanKirpichnikov/ag2-rs/issues/21)
- [x] [#22 Подключить Amazon Bedrock Converse через ag2-bedrock](https://github.com/IvanKirpichnikov/ag2-rs/issues/22)
- [x] [#23 Подключить TypeSafe Jev через ag2-typesafe](https://github.com/IvanKirpichnikov/ag2-rs/issues/23)

## 3. Хранение, совместная работа и первые интеграции

Состояние можно хранить между запусками. `Hub` пока работает внутри процесса. Проверки с Python охватывают MCP по stdio в обоих направлениях, а также возможности и текстовые ответы AG-UI.

- [x] [#24 Хранить историю и знания в файлах на Unix](https://github.com/IvanKirpichnikov/ag2-rs/issues/24)
- [x] [#25 Перенести историю, знания и Pub/Sub на Redis](https://github.com/IvanKirpichnikov/ag2-rs/issues/25)
- [x] [#26 Читать журналы JSONL и давать инструменту доступ к знаниям](https://github.com/IvanKirpichnikov/ag2-rs/issues/26)
- [x] [#27 Связать агентов в локальном Hub по четырём протоколам](https://github.com/IvanKirpichnikov/ag2-rs/issues/27)
- [x] [#28 Воспроизводить состояние каналов из журнала Hub](https://github.com/IvanKirpichnikov/ag2-rs/issues/28)
- [x] [#29 Подключить инструменты и сервер ask по MCP](https://github.com/IvanKirpichnikov/ag2-rs/issues/29)
- [x] [#30 Отдавать события AG-UI 1.0 через Axum и SSE](https://github.com/IvanKirpichnikov/ag2-rs/issues/30)
- [x] [#31 Описать локальный старт и границы переноса на русском и английском](https://github.com/IvanKirpichnikov/ag2-rs/issues/31)

## 4. Совместимость и воспроизводимые проверки

Вначале стоит настроить проверки на чистой машине и зафиксировать формат событий. Затем можно проверять продолжение диалога на границах вызовов инструментов без повторения уже выполненных действий.

- [ ] [#32 Проверять сборку, тесты и Rust 1.89 в CI](https://github.com/IvanKirpichnikov/ag2-rs/issues/32)
- [ ] [#33 Сопоставить типизированные события жизненного цикла и ошибок с Python](https://github.com/IvanKirpichnikov/ag2-rs/issues/33)
- [ ] [#34 Продолжать прерванные диалоги между Python и Rust](https://github.com/IvanKirpichnikov/ag2-rs/issues/34) · после #33
- [ ] [#35 Получать мультимодальный ответ модели целиком и по частям](https://github.com/IvanKirpichnikov/ag2-rs/issues/35)
- [ ] [#36 Собирать UsageReport по модели, диалогу и дочерним агентам](https://github.com/IvanKirpichnikov/ag2-rs/issues/36)
- [ ] [#37 Поддержать PromptedSchema и пользовательское преобразование ответа](https://github.com/IvanKirpichnikov/ag2-rs/issues/37)

## 5. Сборка агентов, память и фоновые задачи

Приложение настраивает агента, изолирует диалоги, контролирует объём истории и продолжает работу с сохранённой точки.

- [ ] [#38 Вычислять подсказки и переменные в контексте реплики](https://github.com/IvanKirpichnikov/ag2-rs/issues/38)
- [ ] [#39 Подключать плагины и динамические наборы инструментов](https://github.com/IvanKirpichnikov/ag2-rs/issues/39) · после #38
- [ ] [#40 Собирать агента из переносимого AgentSpec](https://github.com/IvanKirpichnikov/ag2-rs/issues/40)
- [ ] [#41 Запрашивать текст и структурированный ввод у человека](https://github.com/IvanKirpichnikov/ag2-rs/issues/41)
- [ ] [#42 Вести Task с прогрессом, отменой и контрольными точками](https://github.com/IvanKirpichnikov/ag2-rs/issues/42)
- [ ] [#43 Запускать дочерних агентов в фоне и получать их результат](https://github.com/IvanKirpichnikov/ag2-rs/issues/43) · после #42
- [ ] [#44 Формировать контекст по политикам истории и токенов](https://github.com/IvanKirpichnikov/ag2-rs/issues/44)
- [ ] [#45 Сжимать историю с возможностью безопасного продолжения](https://github.com/IvanKirpichnikov/ag2-rs/issues/45) · после #34, #44
- [ ] [#46 Добавить SQLite как хранилище знаний](https://github.com/IvanKirpichnikov/ag2-rs/issues/46)
- [ ] [#47 Обновлять рабочую и эпизодическую память между диалогами](https://github.com/IvanKirpichnikov/ag2-rs/issues/47) · после #39, #44

## 6. Возможности моделей и готовые инструменты

Расширения остаются опциональными. Каждый пакет описывает поддерживаемые операции и проверяет ограничения на локальных примерах. Приложение явно выбирает, какие инструменты получают доступ к внешним ресурсам.

- [ ] [#48 Управлять файлами провайдера через FilesAPI](https://github.com/IvanKirpichnikov/ag2-rs/issues/48)
- [ ] [#49 Подключить Decisions в пакете OpenAI](https://github.com/IvanKirpichnikov/ag2-rs/issues/49)
- [ ] [#50 Подключить Decisions в пакете Gemini](https://github.com/IvanKirpichnikov/ag2-rs/issues/50)
- [ ] [#51 Подключить встроенные инструменты поиска и генерации у моделей](https://github.com/IvanKirpichnikov/ag2-rs/issues/51)
- [ ] [#52 Управлять исполнением кода и контейнерами на стороне провайдера](https://github.com/IvanKirpichnikov/ag2-rs/issues/52) · после #48
- [ ] [#53 Добавить поисковые инструменты DuckDuckGo, Tavily и Perplexity](https://github.com/IvanKirpichnikov/ag2-rs/issues/53)
- [ ] [#54 Находить и подключать навыки из каталога](https://github.com/IvanKirpichnikov/ag2-rs/issues/54) · после #39
- [ ] [#55 Ограничить доступ локальных инструментов к файлам и процессам](https://github.com/IvanKirpichnikov/ag2-rs/issues/55)
- [ ] [#56 Подключать изолированные среды выполнения через отдельные адаптеры](https://github.com/IvanKirpichnikov/ag2-rs/issues/56) · после #55

## 7. Удалённые агенты и интерфейсы клиентов

Клиент и сервер каждого протокола можно проверять независимо с соответствующей стороной Python AG2. Для двусторонних вызовов важны адресация диалога, права участника и отмена.

- [ ] [#57 Подключать удалённых участников к Hub по WebSocket](https://github.com/IvanKirpichnikov/ag2-rs/issues/57)
- [ ] [#58 Передавать задачи, контрольные точки и роли через Hub](https://github.com/IvanKirpichnikov/ag2-rs/issues/58) · после #42, #57
- [ ] [#59 Опубликовать Rust-агента как сервер A2A 1.0](https://github.com/IvanKirpichnikov/ag2-rs/issues/59)
- [ ] [#60 Вызывать удалённого агента по A2A 1.0 из Rust](https://github.com/IvanKirpichnikov/ag2-rs/issues/60)
- [ ] [#61 Добавить gRPC и уведомления о задачах A2A](https://github.com/IvanKirpichnikov/ag2-rs/issues/61) · после #59, #60
- [ ] [#62 Подключить Rust-агента к редактору через ACP по stdio](https://github.com/IvanKirpichnikov/ag2-rs/issues/62) · после #41
- [ ] [#63 Вызывать локальных и удалённых ACP-агентов из Rust](https://github.com/IvanKirpichnikov/ag2-rs/issues/63) · после #41
- [ ] [#64 Открыть доступ к ресурсам, шаблонам и подсказкам MCP](https://github.com/IvanKirpichnikov/ag2-rs/issues/64)
- [ ] [#65 Поддержать запросы ввода и семплирование у клиента MCP](https://github.com/IvanKirpichnikov/ag2-rs/issues/65) · после #41
- [ ] [#66 Передавать интерактивные ресурсы и действия MCP Apps](https://github.com/IvanKirpichnikov/ag2-rs/issues/66) · после #64
- [ ] [#67 Передавать задачи и запросы ввода через AG-UI](https://github.com/IvanKirpichnikov/ag2-rs/issues/67) · после #41, #42
- [ ] [#68 Создавать интерфейс A2UI и обрабатывать действия клиента](https://github.com/IvanKirpichnikov/ag2-rs/issues/68) · после #59
- [ ] [#69 Обмениваться сообщениями с агентами NLIP](https://github.com/IvanKirpichnikov/ag2-rs/issues/69)

## 8. Наблюдаемость, оценка и голос

Сохранённые события и тестовые данные позволяют воспроизводить сбои, сравнивать варианты агентов и проверять голосовые сценарии без внешних API.

- [ ] [#70 Реагировать на события, повторяющиеся вызовы и расход токенов](https://github.com/IvanKirpichnikov/ag2-rs/issues/70) · после #36
- [ ] [#71 Управлять повторными запросами к модели и остановкой через Tower](https://github.com/IvanKirpichnikov/ag2-rs/issues/71)
- [ ] [#72 Экспортировать логи, метрики и трассы OpenTelemetry](https://github.com/IvanKirpichnikov/ag2-rs/issues/72) · после #36
- [ ] [#73 Подключить политики допуска инструментов и ответов TealTiger](https://github.com/IvanKirpichnikov/ag2-rs/issues/73)
- [ ] [#74 Запускать наборы оценок и сравнивать результаты агентов](https://github.com/IvanKirpichnikov/ag2-rs/issues/74) · после #36
- [ ] [#75 Проводить парную оценку и находить ошибочный шаг по трассе](https://github.com/IvanKirpichnikov/ag2-rs/issues/75) · после #72, #74
- [ ] [#76 Собрать голосовой диалог из распознавания, агента и синтеза](https://github.com/IvanKirpichnikov/ag2-rs/issues/76)
- [ ] [#77 Вести двусторонние аудиосессии LiveAgent](https://github.com/IvanKirpichnikov/ag2-rs/issues/77)
- [ ] [#78 Вести интерактивный диалог в терминале](https://github.com/IvanKirpichnikov/ag2-rs/issues/78) · после #41

## 9. Проверка переноса и подготовка поставки

Перед выпуском нужна проверка установки в отдельном приложении и переноса на копии истории. Для реальных моделей результаты фиксируются отдельно по провайдерам. Публикация пакетов в crates.io требует отдельного решения.

- [ ] [#79 Проверять провайдеров на реальных моделях по явному запросу](https://github.com/IvanKirpichnikov/ag2-rs/issues/79)
- [ ] [#80 Проверить перенос приложения и истории по руководству Python → Rust](https://github.com/IvanKirpichnikov/ag2-rs/issues/80) · после #34, #40
- [ ] [#81 Проверить установку пакетов и подготовить отчёт о совместимости](https://github.com/IvanKirpichnikov/ag2-rs/issues/81) · после #32, #80
