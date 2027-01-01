"""Send an explicit test-client answer through a tool on both runtimes."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent, Context
from ag2.events import HumanInputRequest, ToolCallEvent, ToolResultEvent, ToolResultsEvent
from ag2.testing import TestConfig, TrackingConfig

ROOT = Path(__file__).resolve().parents[2]


async def ask_human(ctx: Context) -> str:
    """Get the destination."""
    return await ctx.input("Destination?", timeout=60)


async def main():
    assert version("ag2") == "1.4.5"
    answer = "Казань"
    questions = []

    async def client(event: HumanInputRequest) -> str:
        questions.append(event)
        return answer

    call = ToolCallEvent(name="ask_human", arguments="{}")
    model = TrackingConfig(TestConfig(call, "done"))
    agent = Agent("desk", config=model, tools=[ask_human], hitl_hook=client)
    reply = await agent.ask("plan")
    [question] = questions
    assert model.calls[1].messages[-1] == ToolResultsEvent([ToolResultEvent.from_call(call, answer)])
    rust = json.loads(subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "human"],
        cwd=ROOT, input=answer + "\n", text=True,
    ))
    assert rust == {
        "question": question.content, "timeout": question.timeout, "type": "string",
        "tool_result": answer, "reply": reply.body,
    }
    print("AG2 1.4.5 ↔ Rust: human question, timeout, correlated text and tool result")


if __name__ == "__main__":
    asyncio.run(main())
