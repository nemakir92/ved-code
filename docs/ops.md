# V-max Ops

`vmax ops` opens a web page that shows what V-max has been doing: spend, sessions, model
speed and failures, tool calls and their errors, what the safety layers stopped, and how long
approvals waited. It reads local files, needs no server or account, and changes nothing.

```bash
vmax ops            # opens http://127.0.0.1:8787/#token=… in your browser
vmax ops --summary  # the same numbers as JSON, for scripts (add --days 30)
```

## What the page shows

| Section | What it answers |
|---|---|
| Spend, sessions, model calls, tool calls, stopped, cache hits | The headline numbers for the chosen range, with model speed (median and 95th percentile), tool error rate and approval wait |
| Spend per day / hour | Where the money went over time (hourly for the last 24 hours) |
| Tool calls per day / hour | Activity, with the calls that returned errors on top |
| Models | Calls, speed, tokens, spend and failed calls per model |
| Tools | Calls, error rate, how often each was stopped, and speed per tool |
| Safety decisions | How tool calls were decided: allowed by your rules, approved by you, denied by you, blocked by rules or guards; the tools stopped most often |
| Errors | Failed model calls by cause (rate limits, overload, time-outs, sign-in) and the latest failures |
| People | Per-person totals (shown when the logs cover more than one person) |
| Sessions | Every session: running, ended, failed or stopped, with length, project, where it ran, model, spend and errors |
| Projects | Per-project totals |

Filters at the top (time range, person, project, where V-max ran, model) apply to the whole
page. It refreshes every 15 seconds while the tab is visible. Every chart has a table view.
Spend uses the prices in your settings. Calls to models without a price (such as local
models) are counted but shown as "no price", and the page says when spend is a lower bound.

## The usage log

The page reads the **usage log**, which V-max writes by default to `~/.vmax/usage/`
(`usage-YYYY-MM.jsonl`, readable only by you). It records numbers and names only:

- for each model call: the model, tokens, cost, how long it took, or why it failed;
- for each tool call: the tool name, the permission decision, how long an approval waited,
  how long the tool ran and whether it returned an error;
- for each session: when it started and ended, the project folder's name, and where V-max ran
  (terminal, headless, VS Code, background job, evaluation).

It never records prompts, replies, commands, file paths, URLs, tool input or tool output.
Monthly files older than six months are deleted.

```json
{ "usage_log": { "enabled": true, "dir": null, "retention_months": 6 } }
```

Only your own `~/.vmax/settings.json` can change this (project settings cannot). Set
`"enabled": false` to stop recording; `retention_months: 0` keeps everything.

## For a team

Point the page at a folder that holds several people's logs. Subfolders are searched (up to
three levels), so a layout such as `/var/log/vmax/<user>/` works as is:

```bash
vmax ops --dir /var/log/vmax --title "Platform team"
```

The folder can hold usage logs or the [audit log](admin.md#audit-log) (the page reads the
same records from either; where a folder has both, it reads the usage log so nothing is
counted twice). A managed policy that sets `audit.dir` to a shared location, for example
`/var/log/vmax/{user}`, gives one folder per person.

To share the page with others, run it on a machine that can read the folder:

```bash
VMAX_OPS_TOKEN=$(openssl rand -hex 24) vmax ops --host 0.0.0.0 --port 8787 --no-open --dir /var/log/vmax
```

Give people the printed link. For anything beyond a trusted network, put it behind your
usual HTTPS reverse proxy or VPN: the page itself speaks plain HTTP.

For a monitoring stack you already run (Grafana, Datadog, Honeycomb and others), use
[OpenTelemetry export](admin.md#opentelemetry) instead: the same events arrive as OTLP
logs and metrics.

## Security

- The page listens on `127.0.0.1` unless you pass `--host`.
- Every data request needs the token from the printed link. The token travels in the link's
  `#` part (which browsers never send to servers) and then in a request header; the page
  removes it from the address bar. `VMAX_OPS_TOKEN` sets a fixed token (16 characters or
  more); otherwise a new random one is made each time.
- On `127.0.0.1` the server only answers requests addressed to `127.0.0.1` or `localhost`,
  so other websites cannot reach it through DNS tricks.
- The page loads nothing from the internet, runs under a strict Content-Security-Policy,
  cannot be framed, and inserts every value as text.
- It is read-only: only `GET` requests are answered, and nothing on disk is changed.
- An organisation policy can turn the command off with `"disable": ["ops"]` (the older name `"monitor"` also works).
