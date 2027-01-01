"""Compare live standalone task metadata, progress, events and resumption."""

import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2.events import TaskCompleted, TaskProgress, TaskStarted
from ag2.task import Task, TaskMetadata, TaskSpec

ROOT = Path(__file__).resolve().parents[2]


class Checkpoints:
    def __init__(self):
        self.items = {}

    async def write(self, task_id, state):
        self.items[task_id] = state

    async def read(self, task_id):
        return self.items.get(task_id)


async def main():
    assert version("ag2") == "1.4.5"
    store = Checkpoints()
    async with Task(owner_id="owner", spec=TaskSpec("index", capability="search"),
                    checkpoint_store=store) as task:
        await task.progress({"files": 2, "step": "start"})
        await task.checkpoint({"offset": 2})
        await task.progress({"step": "end"})
        await task.complete({"indexed": 2})
    async with Task(owner_id="owner", spec=TaskSpec("continue"),
                    checkpoint_store=store, resume_from=task.task_id) as next_task:
        assert next_task.resumed_state == {"offset": 2}

    rust = json.loads(subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "tasks"],
        cwd=ROOT, text=True,
    ))
    recovered = TaskMetadata.from_dict(rust["task"])
    assert recovered.spec == task.metadata.spec
    assert recovered.progress == task.metadata.progress == {"files": 2, "step": "end"}
    assert recovered.state == task.state and recovered.owner_id == task.metadata.owner_id
    assert recovered.result == task.metadata.result
    assert rust["resumed"] == next_task.resumed_state
    assert "offset" not in json.dumps(rust["events"])
    messages = []
    for cls, event in zip((TaskStarted, TaskProgress, TaskProgress, TaskCompleted),
                          rust["events"], strict=True):
        assert event.pop("__event__") == f"{cls.__module__}.{cls.__qualname__}"
        obj = cls.from_dict(event)
        assert obj.task_id == recovered.task_id
        messages.append(obj)
    assert messages[0].spec == recovered.spec
    assert messages[1].payload == {"files": 2, "step": "start"}
    assert messages[2].payload == {"step": "end"}
    assert messages[3].result == recovered.result
    print("AG2 1.4.5 ↔ Rust: independent Task, two updates, one result and a private checkpoint")


if __name__ == "__main__":
    asyncio.run(main())
