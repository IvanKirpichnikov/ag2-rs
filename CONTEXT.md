# AG2 agent execution

An agent works through conversations, model calls and tools. These terms distinguish what the application asks for, which actions have already happened and which costs belong to the same run.

## Language

### Conversations

**Conversation (диалог)**
A sequence of turns with a stable identity and a shared history.

**Turn (ход)**
One user request and the exchanges leading to its final answer. A turn may span several runs when approval or a client result is required.

**Run (запуск)**
One attempt to start or continue a turn, with its own cancellation and limits. A run can involve several model calls and delegated agents.

**Task (задача)**
Work tracked for an owner, with progress and one terminal outcome. A background task can outlive the parent run.

### Tools and recovery

**Provider action (действие провайдера)**
A tool call handled by the model service. Its observations can carry sources and artifacts. They create no pending local work.

**Tool batch (пакет вызовов)**
The ordered tool calls requested in one model response. Call identifiers are unique within the batch and may recur in a later batch.

**Recorded action (зафиксированное действие)**
A call paired with its saved outcome, including a failure. Recording a result establishes that the action has already been handled.

**Replay (воспроизведение)**
A validated view of a conversation and the next possible action. Inspection alone has no external effects.

**Recovery (восстановление)**
Continuation from the last verified state in the original conversation.

### Accounting

**Token reservation (резерв токенов)**
The part of a strict run budget set aside for an admitted model call until the actual spend is known.

**Usage record (запись расхода)**
One model charge with its own identity. A charge seen by a child and its ancestors still represents a single call.

**Context estimate (оценка контекста)**
An approximation of the space occupied by messages, calls and media when preparing a request.
