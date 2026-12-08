"""Run Venus Code on Terminal-Bench 2.0 (and other Harbor datasets).

Harbor builds a container per task, installs the agent, runs it on the task's instruction and
grades the result with the task's own tests. This adapter installs `venus` in the container and
runs it headless.

    uv tool install harbor
    harbor run -d terminal-bench@2.0 \\
        --agent-import-path venus_sdk.harbor_agent:VenusAgent \\
        -m anthropic/claude-sonnet-5-5 \\
        --ae ANTHROPIC_API_KEY=$ANTHROPIC_API_KEY \\
        -n 4

Notes
* The task container is the isolation boundary, so venus runs in bypass mode without its own
  sandbox there (most task images have no bubblewrap). Never use these flags on your own machine.
* Harbor's model names are `provider/model`, the same format venus uses.
* Harbor's agent API is still evolving. This adapter targets `harbor.agents.installed.base`
  (BaseInstalledAgent with install() and run()); if your Harbor version differs, adjust the
  two methods below. Validate the setup first with `harbor run -d terminal-bench@2.0 -a oracle`.
"""

from __future__ import annotations

import os
import shlex

from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template  # type: ignore
from harbor.environments.base import BaseEnvironment  # type: ignore
from harbor.models.agent.context import AgentContext  # type: ignore

REPO = os.environ.get("VENUS_REPO", "nemakir92/venus-code")
VERSION = os.environ.get("VENUS_VERSION", "latest")

INSTALL = f"""
set -e
if ! command -v curl >/dev/null 2>&1; then
  (apt-get update -qq && apt-get install -y -qq curl ca-certificates) >/dev/null 2>&1 \\
    || (apk add --no-cache curl ca-certificates) >/dev/null 2>&1 || true
fi
curl -fsSL https://raw.githubusercontent.com/{REPO}/main/install.sh \\
  | VENUS_VERSION={VERSION} VENUS_REPO={REPO} sh -s -- --dir /usr/local/bin
venus --version
"""


class VenusAgent(BaseInstalledAgent):
    @staticmethod
    def name() -> str:
        return "venus-code"

    async def install(self, environment: BaseEnvironment) -> None:
        await self.exec_as_root(environment, command=INSTALL)

    @with_prompt_template
    async def run(self, instruction: str, environment: BaseEnvironment, context: AgentContext) -> None:
        model = getattr(self, "model_name", None)
        cmd = [
            "venus", "-p", instruction,
            "--output-format", "json",
            "--permission-mode", "bypass",
            "--dangerously-skip-sandbox",
            "--no-session-persistence",
            "--max-turns", os.environ.get("VENUS_MAX_TURNS", "150"),
        ]
        if model:
            cmd += ["-m", model]
        result = await self.exec_as_agent(
            environment,
            command="VENUS_NO_UPDATE_CHECK=1 VENUS_NO_KEYCHAIN=1 " + " ".join(shlex.quote(c) for c in cmd),
        )
        # Report tokens and cost when the result line is available.
        try:
            import json

            out = getattr(result, "stdout", "") or ""
            line = [l for l in out.splitlines() if l.startswith("{")][-1]
            r = json.loads(line)
            usage = r.get("usage", {})
            context.n_input_tokens = usage.get("input_tokens")
            context.n_output_tokens = usage.get("output_tokens")
            if r.get("total_cost_usd") is not None:
                context.cost_usd = r["total_cost_usd"]
        except Exception:
            pass
