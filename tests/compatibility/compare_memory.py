"""Check aggregation cadence and prompt injection across new conversations."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2 import Agent
from ag2.aggregate import AggregateTrigger, ConversationSummaryAggregate, WorkingMemoryAggregate
from ag2.knowledge import WORKING_MEMORY_PATH, KnowledgePlugin, MemoryKnowledgeStore
from ag2.policies import EpisodicMemoryPolicy, WorkingMemoryPolicy
from ag2.testing import TestConfig, TrackingConfig

ROOT = Path(__file__).resolve().parents[2]


async def scenario(turns, events):
    store = MemoryKnowledgeStore()

    def plugin(**kwargs):
        return KnowledgePlugin(store, expose_tool=False, write_event_log=False, **kwargs)

    merge = TrackingConfig(TestConfig("Prefers tea"))
    config = plugin(
        aggregate=WorkingMemoryAggregate(merge),
        aggregate_trigger=AggregateTrigger(every_n_turns=turns, every_n_events=events),
    )
    chat = Agent("desk", config=TestConfig("OK", "OK", "OK", "OK"), plugins=[config])
    counts = []
    for message in ["tea", "milk", "sugar", "thanks"]:
        chat = await chat.ask(message)
        counts.append(len(merge.calls))

    summary = plugin(
        aggregate=ConversationSummaryAggregate(TestConfig("Tea ordered")),
        aggregate_trigger=AggregateTrigger(on_end=True),
    )
    await Agent("desk", config=TestConfig("Done"), plugins=[summary]).ask("Order it")
    model = TrackingConfig(TestConfig("Tea"))
    reader = Agent("desk", prompt="Desk", config=model, plugins=[plugin()])
    reader.add_policy(WorkingMemoryPolicy())
    reader.add_policy(EpisodicMemoryPolicy())
    await reader.ask("What do I like?")
    return dict(counts=counts, working=await store.read(WORKING_MEMORY_PATH),
                prompt="\n".join(model.calls[0].prompt))


async def main():
    assert version("ag2") == "1.4.5"
    expected = [await scenario(t, e) for t, e in [(2, 0), (0, 3), (2, 3)]]
    result = json.loads(subprocess.check_output([
        "cargo", "run", "--quiet", "--locked", "-p", "ag2", "--features",
        "knowledge", "--example", "memory",
    ], cwd=ROOT))
    assert result == expected, (result, expected)
    print("AG2 1.4.5 ↔ Rust: 3 trigger schedules, working memory and episodes OK")


if __name__ == "__main__":
    asyncio.run(main())
