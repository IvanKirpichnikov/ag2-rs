"""Check provider-only declarations and the two directions of AG2 event exchange."""
import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2.config.openai.events import OpenAIServerToolCallEvent, OpenAIServerToolResultEvent
from ag2.config.openai.mappers import responses_api_includes, tool_to_responses_api
from ag2.events import BuiltinToolCallEvent, BuiltinToolResultEvent, ToolResult, UrlInput
from ag2.events._serialization import serialize_value
from ag2.tools.builtin.file_search import FileSearchToolSchema
from ag2.tools.builtin.image_generation import ImageGenerationToolSchema
from ag2.tools.builtin.mcp_server import MCPServerToolSchema
from ag2.tools.builtin.web_search import WebSearchToolSchema
from openai.types.responses import ResponseFunctionWebSearch

ROOT = Path(__file__).resolve().parents[2]


def result(record):
    data = record["data"]
    return ToolResult(
        parts=[UrlInput.from_dict(p) for p in data["parts"]],
        final=data["final"],
        metadata=data["metadata"],
    )


def main():
    assert version("ag2") == "1.4.5"
    tools = [
        WebSearchToolSchema(allowed_domains=["docs.rs"], search_context_size="low"),
        FileSearchToolSchema(vector_store_ids=["vs_docs"], max_num_results=2, include_results=True),
        ImageGenerationToolSchema(quality="high"),
        MCPServerToolSchema(server_label="docs", server_url="https://mcp.example.org", allowed_tools=["lookup"]),
    ]
    item = ResponseFunctionWebSearch.model_validate({
        "type": "web_search_call", "id": "w", "status": "completed",
        "action": {"type": "search", "queries": ["rust"], "sources": [{"type": "url", "url": "https://docs.rs"}]},
    })
    call = OpenAIServerToolCallEvent.from_item(item)
    outcome = OpenAIServerToolResultEvent.from_item(item, parent_id=call.id)
    archive = [serialize_value(event) for event in (call, outcome)]
    response = {"status": "completed", "output": [
        item.model_dump(mode="json"),
        {"type": "message", "content": [{"type": "output_text", "text": "found"}]},
    ]}
    rust = json.loads(subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2-openai", "--example", "openai_builtins"],
        cwd=ROOT, text=True, input=json.dumps({"events": archive, "response": response}),
    ))
    assert rust["tools"] == [tool_to_responses_api(t) for t in tools], rust["tools"]
    assert rust["include"] == responses_api_includes(tools)
    assert rust["archive"] == archive
    before, after = rust["events"]
    recovered = BuiltinToolCallEvent.from_dict(before)
    assert (recovered.name, recovered.id) == (call.name, call.id)
    assert json.loads(recovered.arguments) == json.loads(call.arguments)
    actual = BuiltinToolResultEvent.from_dict(after, field_decoders={"result": result})
    assert actual.parent_id == recovered.id
    assert actual.result.metadata == outcome.result.metadata
    assert [p.url for p in actual.result.parts] == [p.url for p in outcome.result.parts]
    print("4 Responses declarations, server action, source and bidirectional AG2 archive OK")


if __name__ == "__main__":
    main()
