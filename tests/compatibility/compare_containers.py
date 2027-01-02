"""Check hosted container calls and shell outcomes without running a command."""
import asyncio
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

import httpx2
from ag2.config.openai import ContainerManager, ExpiresAfter
from ag2.config.openai.events import OpenAIServerToolCallEvent, OpenAIServerToolResultEvent
from ag2.config.openai.mappers import tool_to_responses_api
from ag2.tools.builtin.shell import ContainerReferenceEnvironment, ShellToolSchema
from openai.types.responses import ResponseFunctionShellToolCall, ResponseFunctionShellToolCallOutput

ROOT = Path(__file__).resolve().parents[2]


async def main():
    assert version("ag2") == "1.4.5"
    requests = []

    def respond(request):
        requests.append(request)
        if request.method == "POST":
            return httpx2.Response(200, json={
                "name": "workspace", "id": "cntr_1", "status": "active",
                "created_at": 1800000000, "object": "container",
            })
        return httpx2.Response(204)

    async with httpx2.AsyncClient(transport=httpx2.MockTransport(respond)) as http:
        manager = ContainerManager(api_key="local", http_client=http)
        container = await manager.create(
            name="workspace", memory_limit="4g", expires_after=ExpiresAfter(minutes=20)
        )
        tool = ShellToolSchema(environment=ContainerReferenceEnvironment(container.id))
        await manager.delete(container.id)
    create, delete = requests
    assert (create.method, create.url.path) == ("POST", "/v1/containers")
    assert (delete.method, delete.url.path) == ("DELETE", "/v1/containers/cntr_1")

    rust = json.loads(subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--features", "openai",
         "--example", "managed_code"], cwd=ROOT, text=True,
    ))
    assert rust["create"] == json.loads(create.content)
    assert rust["tools"] == [tool_to_responses_api(tool)]
    shell, result = rust["items"]
    item = ResponseFunctionShellToolCall.model_validate(shell)
    output = ResponseFunctionShellToolCallOutput.model_validate(result)
    call = OpenAIServerToolCallEvent.from_item(item)
    outcome = OpenAIServerToolResultEvent.from_shell_output(output, call=item, parent_id=call.id)
    answer = rust["answer"]
    assert answer["body"] == "hi"
    assert answer["name"] == call.name
    assert answer["arguments"] == json.loads(call.arguments)
    assert answer["parts"] == [part.content for part in outcome.result.parts]
    for key, value in outcome.result.metadata.items():
        assert answer["metadata"][key] == value, key
    print("Hosted container create, reuse, release and paired shell output match AG2")


if __name__ == "__main__":
    asyncio.run(main())
