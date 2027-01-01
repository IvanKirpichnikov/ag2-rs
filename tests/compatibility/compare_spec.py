"""Build the same executable agent from Python AgentSpec in both languages."""

import asyncio
import json
import subprocess
import warnings
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent, AgentSpec
from ag2.events import ToolCallEvent, ToolResultEvent, ToolResultsEvent
from ag2.testing import TestConfig, TrackingConfig
from pydantic import BaseModel

ROOT = Path(__file__).resolve().parents[2]


class Answer(BaseModel):
    """The product."""

    total: int


def multiply(a: int, b: int) -> str:
    """Multiply two integers."""
    return str(a * b)


async def main():
    assert version("ag2") == "1.4.5"
    source = Agent("desk", prompt=["Use multiplication.", "Keep it short."],
                   tools=[multiply], response_schema=Answer, dependencies={"api_key": "private-key"})
    raw = AgentSpec.from_agent(source).model_dump_json()
    assert "private-key" not in raw
    spec = AgentSpec.model_validate_json(raw)
    assert set(spec.model_dump()) == {"name", "prompt", "tool_names", "response_schema"}
    assert spec.response_schema.name == "Answer"
    manifest = {"model": {"provider": "testing", "name": "scripted"}, "agent": json.loads(raw)}
    call = ToolCallEvent(name="multiply", arguments='{"a":6,"b":7}')
    model = TrackingConfig(TestConfig(call, '{"total":42}'))
    agent = spec.to_agent(config=model, available_tools=[multiply])
    with warnings.catch_warnings():
        warnings.filterwarnings("ignore", message="RawSchema can't validate", category=RuntimeWarning)
        reply = await agent.ask("6 * 7")
        content = await reply.content()
    assert content == '{"total":42}'
    assert model.calls[1].messages[-1] == ToolResultsEvent([ToolResultEvent.from_call(call, "42")])
    rust = json.loads(subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "spec"],
        cwd=ROOT, input=json.dumps(manifest), text=True,
    ))
    assert AgentSpec.model_validate(rust["manifest"]["agent"]) == spec
    assert rust == {
        "manifest": manifest,
        "prompts": ["\n".join(c.prompt) for c in model.calls],
        "tools": [[tool.function.name for tool in c.tools] for c in model.calls],
        "schema": spec.response_schema.json_schema,
        "result": "42",
        "content": content,
    }
    print("AG2 1.4.5 ↔ Rust: AgentSpec, public model ID, tool round and raw response schema")


if __name__ == "__main__":
    asyncio.run(main())
