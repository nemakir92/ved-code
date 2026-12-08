"""Vector Code Agent SDK for Python.

Drives the `vector` binary in headless stream-json mode, so every security control (permission
engine, sandbox, hooks, redaction) applies exactly as in the CLI. Standard library only.

    import asyncio
    from vector_sdk import query, VectorOptions

    async def main():
        opts = VectorOptions(model="anthropic/claude-sonnet-5-5", permission_mode="accept-edits",
                             allowed_tools=["Bash(cargo test:*)"])
        async for event in query("Fix the failing test", opts):
            if event["type"] == "assistant_text":
                print(event["text"])
            elif event["type"] == "result":
                print("done:", event["result"])

    asyncio.run(main())
"""
from __future__ import annotations

import asyncio
import json
import os
import shutil
from dataclasses import dataclass, field
from typing import Any, AsyncIterator, Dict, List, Optional

__all__ = ["VectorOptions", "VectorError", "Result", "query", "run", "run_sync"]
__version__ = "0.1.0"


class VectorError(RuntimeError):
    pass


@dataclass
class VectorOptions:
    model: Optional[str] = None                 # "provider/model"
    permission_mode: Optional[str] = None       # default | accept-edits | plan | bypass
    allowed_tools: List[str] = field(default_factory=list)
    disallowed_tools: List[str] = field(default_factory=list)
    add_dirs: List[str] = field(default_factory=list)
    cwd: Optional[str] = None
    max_turns: Optional[int] = None
    resume: Optional[str] = None
    continue_session: bool = False
    worktree: Optional[str] = None
    images: List[str] = field(default_factory=list)
    trust_project: bool = False
    binary: Optional[str] = None                # path to `vector`; defaults to $VECTOR_BIN or PATH
    env: Dict[str, str] = field(default_factory=dict)

    def argv(self, prompt: str) -> List[str]:
        b = self.binary or os.environ.get("VECTOR_BIN") or shutil.which("vector")
        if not b:
            raise VectorError("`vector` binary not found (set VectorOptions.binary or VECTOR_BIN)")
        a = [b, "-p", prompt, "--output-format", "stream-json"]
        if self.model:
            a += ["--model", self.model]
        if self.permission_mode:
            a += ["--permission-mode", self.permission_mode]
        if self.allowed_tools:
            a += ["--allowed-tools", *self.allowed_tools]
        if self.disallowed_tools:
            a += ["--disallowed-tools", *self.disallowed_tools]
        if self.add_dirs:
            a += ["--add-dir", *self.add_dirs]
        if self.max_turns:
            a += ["--max-turns", str(self.max_turns)]
        if self.resume:
            a += ["--resume", self.resume]
        if self.continue_session:
            a += ["--continue"]
        if self.worktree:
            a += ["--worktree", self.worktree]
        if self.images:
            a += ["--image", *self.images]
        if self.trust_project:
            a += ["--trust-project"]
        return a


@dataclass
class Result:
    result: str
    is_error: bool
    session_id: str
    usage: Dict[str, Any]
    events: List[Dict[str, Any]]


async def query(prompt: str, options: Optional[VectorOptions] = None) -> AsyncIterator[Dict[str, Any]]:
    """Run one task and yield events as they happen. The last event has type == "result"."""
    opts = options or VectorOptions()
    proc = await asyncio.create_subprocess_exec(
        *opts.argv(prompt),
        cwd=opts.cwd,
        env={**os.environ, **opts.env},
        stdin=asyncio.subprocess.DEVNULL,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        limit=64 * 1024 * 1024,
    )
    assert proc.stdout is not None and proc.stderr is not None
    saw_result = False
    try:
        async for raw in proc.stdout:
            line = raw.decode("utf-8", "replace").strip()
            if not line:
                continue
            try:
                ev = json.loads(line)
            except json.JSONDecodeError:
                continue
            saw_result = saw_result or ev.get("type") == "result"
            yield ev
    finally:
        if proc.returncode is None:
            try:
                proc.terminate()
            except ProcessLookupError:
                pass
        err = (await proc.stderr.read()).decode("utf-8", "replace")
        await proc.wait()
    if not saw_result:
        raise VectorError(f"vector exited with code {proc.returncode}: {err.strip()}")


async def run(prompt: str, options: Optional[VectorOptions] = None) -> Result:
    """Run one task to completion and return the final result plus all events."""
    events: List[Dict[str, Any]] = []
    async for ev in query(prompt, options):
        events.append(ev)
    final = events[-1]
    return Result(final.get("result", ""), bool(final.get("is_error")), final.get("session_id", ""), final.get("usage") or {}, events)


def run_sync(prompt: str, options: Optional[VectorOptions] = None) -> Result:
    return asyncio.run(run(prompt, options))
