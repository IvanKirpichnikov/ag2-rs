"""Compare live policy composition and previews against Python AG2."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent, ImageInput, TextInput, tool
from ag2.events import (
    ModelMessage, ModelRequest, ModelResponse, ToolCallEvent, ToolResultEvent,
    ToolResultsEvent, estimated_tokens,
)
from ag2.events._serialization import serialize_value
from ag2.events.types import MultipartModelMessage
from ag2.policies import ConversationPolicy, SlidingWindowPolicy, TokenBudgetPolicy
from ag2.testing import TestConfig, TrackingConfig

ROOT = Path(__file__).resolve().parents[2]


@tool
async def add(a: int) -> int:
    return a + 1


def chain(window, tokens, reverse):
    reducers = [SlidingWindowPolicy(window, transparent=True),
                TokenBudgetPolicy(tokens, transparent=True)]
    return [ConversationPolicy(), *(reducers[::-1] if reverse else reducers)]


async def main():
    assert version("ag2") == "1.4.5"
    calls = [ToolCallEvent("add", arguments='{"a":1}', id="a"),
             ToolCallEvent("add", arguments='{"a":2}', id="b")]
    config = TrackingConfig(TestConfig(calls, "done"))
    agent = Agent("math", prompt="Count", config=config, tools=[add])
    for policy in chain(1, 1, False):
        agent.add_policy(policy)
    reply = await agent.ask("increment both")
    history = await reply.context.stream.history.get_events()
    assert len(history) == 9
    active = history[:-1]
    total = sum(map(estimated_tokens, active))
    long = []
    for i in range(32):
        long += [ModelRequest([TextInput(f"question {i}")]), ModelResponse(ModelMessage(f"ответ {i}"))]
    media = [ModelRequest([ImageInput(data=b"abc", media_type="image/png"), TextInput("scan")])]
    # Sizing applies to the combined text, so both fragments together cost one.
    multipart = ModelResponse(MultipartModelMessage(["abc", "de"]))
    assert estimated_tokens(multipart) == 1
    cases = [
        (long + [multipart], 4, 1),
        ([], 1, 1), (long, 12, 8), (long, 64, sum(map(estimated_tokens, long))),
        (active, 1, 1), (active, 8, total), (active, 8, total - 1),
        (history + [ModelRequest([TextInput("next")])], 6, 10),
        (long + media, 2, 999),
    ]
    inputs, expected = [], []
    for events, window, tokens in cases:
        for reverse in [False, True]:
            initial = [serialize_value(event) for event in events]
            prompts, view = ["Count"], events.copy()
            for policy in chain(window, tokens, reverse):
                prompts, view = await policy.apply(prompts, view, reply.context)
            assert initial == [serialize_value(event) for event in events]
            inputs.append(dict(history=initial, window=window, tokens=tokens, reverse=reverse))
            expected.append(dict(prompts=prompts, events=[serialize_value(e) for e in view],
                                 costs=list(map(estimated_tokens, events))))
    rust = json.loads(subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "assembly", "--", "--compare"],
        input=json.dumps(inputs), cwd=ROOT, text=True,
    ))
    for i, (actual, wanted) in enumerate(zip(rust["cases"], expected, strict=True)):
        for field in wanted:
            assert actual[field] == wanted[field], (i, field, actual[field], wanted[field])
    for req, call in zip(rust["requests"], config.calls, strict=True):
        assert req["messages"][0]["content"] == "\n".join(call.prompt)
    req = rust["requests"][-1]["messages"]
    assert [c["id"] for c in req[1]["tool_calls"]] == ["a", "b"]
    [batch] = [e for e in config.calls[-1].messages if isinstance(e, ToolResultsEvent)]
    assert [(m["tool_call_id"], m["content"]) for m in req[2:]] == [
        (result.parent_id, str(result.result.parts[0].data))
        for result in batch.results if isinstance(result, ToolResultEvent)
    ]
    print(f"AG2 1.4.5 ↔ Rust: {len(expected)} assembly cases and a live two-tool round")


if __name__ == "__main__":
    asyncio.run(main())
