# Reasoning and thinking

Reasoning models can think before they answer. Venus gives you one set of controls for every
provider, shows the model's reasoning while it works, and (for Claude) sends that reasoning back
with later requests so the model keeps its train of thought across tool calls.

## Effort

Effort sets how much the model thinks. Choose it per session or for all sessions:

| Where | How |
|---|---|
| One run | `venus --effort high` (also with `-p`) |
| During a session | `/effort high`, `/effort default` to go back to the model's own default |
| VS Code | the `✻` pill next to the model, or **Venus: Set Reasoning Effort** |
| All sessions | `"reasoning": {"effort": "high"}` in `~/.venus/settings.json` |
| One request | write **ultrathink** anywhere in the prompt for maximum effort on that request |

Levels: `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. When nothing is set, the
model uses its own default. Higher effort usually gives better results on hard problems and
costs more tokens; low effort is faster for routine work.

## Thinking on, off and hidden

* `/think off` (or `--thinking off`) skips the reasoning step; `/think on` or `/think auto`
  turns it back on. Setting an effort also turns thinking back on.
* `/think hide` stops showing the reasoning. The model still thinks, but for Claude the
  reply starts sooner because the summary isn't sent. `/think show` shows it again.

In the terminal, thinking appears as `✻ Thinking…` with its latest lines while it streams, then
collapses to `✻ Thought for 5s`; **ctrl+o** expands it (and tool output). In VS Code, click a
thought to open it.

## How each provider is asked

| Provider | What Venus sends |
|---|---|
| Claude 4.6 and later (Opus, Sonnet, Haiku 5.x, Fable, Mythos) | adaptive thinking (`thinking.type: "adaptive"`) with `output_config.effort`; `display: "summarized"` to show thinking, `"omitted"` when hidden |
| Older Claude (3.x, 4, 4.1, 4.5) | manual thinking with `budget_tokens` (low 2k, medium 8k, high 16k, xhigh 32k, max about 56k, raising `max_tokens` when needed), only when you set an effort or `/think on` |
| OpenAI and OpenAI-compatible servers | `reasoning_effort` |
| OpenRouter | `reasoning.effort` (and `reasoning.exclude` when thinking is hidden) |

With no effort set, Venus sends no thinking parameters to non-Claude models served through an
Anthropic-compatible gateway, because such models may reject them.

Claude only accepts `low`, `medium`, `high`, `xhigh` and `max`, so `minimal` is sent as `low`.
OpenAI models each support their own subset of levels, and some reject `none`. If a model
rejects a level, choose another or use `/effort default`.

Reasoning text that compatible servers return as `reasoning_content` (DeepSeek, vLLM,
LM Studio) or `reasoning` (OpenRouter, Ollama, Groq) is shown too. Some of these models need
their reasoning sent back with their tool calls. Turn that on for the provider with
`"send_reasoning": true`; it is off by default because strict servers reject the extra field.

## Settings

```json
{
  "reasoning": {
    "effort": "high",
    "thinking": "auto",
    "show": true,
    "budget_tokens": null,
    "claude_style": null,
    "keywords": true
  }
}
```

| Key | Meaning |
|---|---|
| `effort` | default effort (unset: the model's default) |
| `thinking` | `auto` (the model decides), `on` or `off` |
| `show` | show the model's reasoning |
| `budget_tokens` | exact budget for older Claude models (overrides the effort mapping) |
| `claude_style` | `adaptive` or `budget`, if Venus picks the wrong request style for a Claude model or gateway alias |
| `keywords` | whether "ultrathink" in a prompt raises that request to `max` |

`/cost` shows how many output tokens went to reasoning. Thinking tokens are billed as output
tokens and are already included in the cost shown.
