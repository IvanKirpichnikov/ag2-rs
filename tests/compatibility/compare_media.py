"""Preserve Python multipart messages, binary files and Rust's ordered layout."""

import json
import subprocess
from importlib.metadata import version
from pathlib import Path

from ag2.events import BinaryResult, ModelResponse, MultipartModelMessage
from ag2.events._serialization import serialize_value

ROOT = Path(__file__).resolve().parents[2]


def example(*args, payload=None):
    raw = subprocess.check_output(
        ["cargo", "run", "--quiet", "--locked", "-p", "ag2", "--example", "media", "--", *args],
        cwd=ROOT, text=True, input=json.dumps(payload),
    )
    return json.loads(raw)


def main():
    assert version("ag2") == "1.4.5"
    ordinary, streaming = [ModelResponse.from_dict(v) for v in example()]
    for response in (ordinary, streaming):
        assert isinstance(response.message, MultipartModelMessage)
        assert response.message.parts == ["Figure", " 1"]
        assert response.content == "Figure 1"
        assert len(response.files) == 1
        assert response.files[0].name == "plot.png"
        assert response.files[0].metadata["media_type"] == "image/png"
        assert response.files[0].data == b"img"

    native = ModelResponse(
        MultipartModelMessage(["a", "b"], metadata={"source": "AG2"}),
        files=[BinaryResult(b"clip", metadata={"media_type": "audio/wav", "filename": "hello.wav"})],
    )
    parts, repeated, legacy = example(
        "--read", payload=[serialize_value(v) for v in (ordinary, streaming, native)]
    )
    assert parts == repeated
    assert [p["type"] for p in parts] == ["text", "binary", "text", "url"]
    assert parts[1]["data"] == "aW1n"
    assert parts[-1]["url"] == "https://images.invalid/other"
    assert [p["type"] for p in legacy] == ["text", "text", "binary"]
    assert legacy[0]["metadata"] == {"source": "AG2"}
    assert legacy[-1]["kind"] == "audio" and legacy[-1]["data"] == "Y2xpcA=="
    assert legacy[-1]["metadata"]["filename"] == "hello.wav"
    print("AG2 1.4.5 ↔ Rust: buffered, streamed and archived model parts preserved")


if __name__ == "__main__":
    main()
