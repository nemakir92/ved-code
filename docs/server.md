# Ved Server

Ved Server runs Ved for a whole team on one machine of yours. People sign in from a browser and
work with Ved as they would in VS Code: chat, approve edits, pick models and reasoning effort,
resume conversations. Admins manage accounts, API keys, budgets and rules from an admin page, and
see usage in [Ved Ops](ops.md).

It is one command, `ved server`, in the same `ved` binary.

## How it works

| Part | What it does |
|---|---|
| Web app (`/app`) | The chat view from the VS Code extension, plus conversations, project folders and settings |
| Accounts | Usernames and passwords (Argon2id). Admins invite people with one-time links; there is no open sign-up |
| Sandbox per person | Each signed-in person gets their own `ved serve` inside bubblewrap. It sees only their own `work` and `home` folders and a read-only system, never the server's data, other people's files or any API key |
| Model gateway | Sandboxes reach models only through the server. It checks a per-sandbox token, adds the real key (the organisation's or the person's own), enforces budgets and the model allowlist, and records spend |
| Admin page (`/admin`) | People, invites, roles, keys, budgets, permission modes, allowed models, the policy for every session, spend, running sessions, an activity log, and Ved Ops |

```
browser ──HTTPS──► reverse proxy ──► ved server ──► sandbox (person A: ved serve)
                                       │  ▲            sandbox (person B: ved serve)
                                       │  └── gateway ◄── model calls with a sandbox token
                                       └── adds the key ──► Anthropic / OpenAI / OpenRouter / local models
```

Everything is stored in one data folder (default `/var/lib/ved-server`, mode 0700):

| Path | Contents |
|---|---|
| `server.json` | Deployment settings (below) |
| `ved.db` | SQLite: accounts, sign-ins, invites, encrypted keys, the spend ledger, conversation titles, runtime settings, the admin log |
| `master.key` | 32-byte key that encrypts API keys at rest (AES-256-GCM). Or set `VED_SERVER_MASTER_KEY` (base64) and keep it out of the folder |
| `users/<id>/work` | The person's projects (`/work` in their sandbox) |
| `users/<id>/home` | Their Ved home (`/home/ved`): sessions, settings, usage log |
| `policy.json` | The organisation policy, given read-only to every sandbox |

## Install (Ubuntu or Debian)

About 100 people working at once fits on one machine. As a starting point: 16 vCPU, 32–64 GB RAM
and fast disk, more if people run large builds or test suites. Each person's sandbox is limited to
`memory_mb` (default 4 GB) and `max_processes`.

```bash
# 1. Ved and bubblewrap, system-wide
sudo apt install -y bubblewrap git ripgrep
curl -fsSL https://raw.githubusercontent.com/nemakir92/ved-code/main/install.sh | sudo VED_INSTALL_DIR=/usr/local/bin sh

# 2. A system user that owns the data
sudo useradd --system --create-home --home-dir /var/lib/ved-server --shell /usr/sbin/nologin ved
sudo chmod 700 /var/lib/ved-server

# 3. Configuration and the first admin's sign-up link
sudo -u ved ved server init --data /var/lib/ved-server --public-url https://ved.example.com
#   → prints a link like https://ved.example.com/invite/…  (valid 24 hours)

# 4. The service
sudo cp packaging/server/ved-server.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now ved-server
journalctl -u ved-server -f
```

Then put HTTPS in front. With [Caddy](https://caddyserver.com) (automatic certificates), use
`packaging/server/Caddyfile`; for nginx, `packaging/server/nginx.conf`. Keep Ved Server listening
on `127.0.0.1` and leave `trust_proxy: true` (set by `init` for https addresses) so sign-in limits
see real client addresses.

Open the link from step 3, choose the admin password, and add an organisation key under
**Admin → API keys** (or `sudo -u ved ved server set-key anthropic --data /var/lib/ved-server`, which
reads the key from stdin). Invite people from **Admin → People**.

**Ubuntu 24.04 and later** restrict unprivileged user namespaces with AppArmor. The `bubblewrap`
package ships a profile that allows it, so `ved server start` normally passes its check. If it
reports that bubblewrap doesn't work, see `sysctl kernel.apparmor_restrict_unprivileged_userns`
and your distribution's notes for bubblewrap. Ved's own inner shell sandbox may then be reported as
unavailable inside a person's session; the per-person sandbox is still the boundary.

## `server.json`

```json
{
  "listen": "127.0.0.1:8080",
  "public_url": "https://ved.example.com",
  "trust_proxy": true,
  "max_runners": 150,
  "session_hours": 12,
  "sandbox": {
    "driver": "bwrap",
    "memory_mb": 4096,
    "max_processes": 1024,
    "idle_minutes": 30,
    "extra_ro_binds": ["/opt/toolchains"],
    "pass_env": ["HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "VED_CA_BUNDLE", "SSL_CERT_FILE"]
  },
  "providers": { "anthropic": {"kind": "anthropic", "base_url": "https://api.anthropic.com", "api_key_env": "ANTHROPIC_API_KEY"}, "…": {} },
  "ved_binary": null
}
```

| Key | Meaning |
|---|---|
| `listen` | Address and port. Keep it on 127.0.0.1 behind a reverse proxy |
| `public_url` | The address people use. Links are built from it, browser requests must come from it, and with `https` cookies are marked Secure and HSTS is sent |
| `trust_proxy` | Read the client address from `X-Forwarded-For` (only behind your own proxy) |
| `max_runners` | Most people with a running sandbox at once |
| `session_hours` | How long a sign-in lasts |
| `sandbox.memory_mb`, `max_processes` | Per-person limits. They need a delegated cgroup: run under systemd with `Delegate=yes` (the unit file does). The admin page shows whether limits are on |
| `sandbox.idle_minutes` | A sandbox with no open tab and no activity is stopped after this long; conversations can be resumed later |
| `sandbox.extra_ro_binds` | Extra host folders shown read-only inside sandboxes (toolchains, caches) |
| `sandbox.pass_env` | Server environment variables copied into sandboxes, for proxies and certificates. Never list secrets: the agent can read everything in its sandbox |
| `providers` | Model providers the gateway can reach. Add a local server (Ollama, vLLM) here to offer it to everyone. `api_key_env` names a server environment variable that can hold the organisation key (e.g. in `/etc/ved-server.env`) |
| `ved_binary` | The `ved` binary run inside sandboxes (default: the running one) |
| `sso` | Single sign-on (below) |
| `git_hosts` | Git hosts people can connect: `[{"host": "github.com", "kind": "github"}, {"host": "gitlab.com", "kind": "gitlab"}]` by default; add your own GitLab (`"url"` when it isn't `https://<host>`) |
| `egress_port` | Port on 127.0.0.1 of the internet-allowlist proxy for sandboxes (default 3128; 0 turns it off) |
| `idle_stop` | `{"after_minutes": 30, "min_uptime_minutes": 15, "command": ["systemctl", "poweroff"]}`: power the machine off when nobody has used Ved for a while; also enables the admin page's **Stop server** button |
| `origin_secret` | `{"header": "X-Origin-Verify", "value_env": "VED_ORIGIN_SECRET"}`: requests not from this machine must carry this header (set by your CDN or proxy) |
| `quota_command`, `disk_gb` | Run `<command> <user id> <work> <home> <GB>` when a sandbox starts, to set a disk limit (the AWS setup uses XFS project quotas instead) |

Restart the service after changing it. Changes made in the admin page apply without a restart.

## Single sign-on

```json
"sso": {
  "issuer": "https://cognito-idp.ap-south-1.amazonaws.com/ap-south-1_AbCdEf",
  "client_id": "…",
  "client_secret_env": "VED_SSO_CLIENT_SECRET",
  "allowed_domains": ["yourcompany.com"],
  "admins": ["you@yourcompany.com"],
  "identity_provider": "Google",
  "password_login": "admins"
}
```

Any OpenID Connect provider works: Amazon Cognito (with Google Workspace behind it, as the
[AWS setup](aws.md) does), Google directly (`"issuer": "https://accounts.google.com"`), Microsoft
Entra, Okta, Keycloak. The browser is sent to the provider with PKCE, a state bound to the browser
and a nonce; the ID token's signature, issuer, audience, expiry and nonce are checked. Only
verified emails in `allowed_domains` get in (with `require_hd`, Google's hosted-domain claim must
match too). Accounts are created on first sign-in (`auto_create`) and bound to the provider's
subject, so a reassigned address can't take over an old account. `admins` become admins.
`password_login` decides who may still use a password: `admins` (a break-glass account), `all` or
`none`. The provider's redirect URI is `<public_url>/auth/sso/callback`.

## Terminals: `ved login --server`

People can use Ved in a terminal on their own computer with the company's models:

```bash
ved login --server https://ved.example.com    # opens a page to approve this terminal
ved -p "summarise the open TODOs"              # model calls go through the server
ved logout --server                            # revokes the token, restores own settings
```

The terminal shows a code; the person approves it in a browser where they are signed in (the
page shows the same code). The token lasts 90 days, works only for the gateway (within the
person's budget and the model allowlist), is listed in Settings with a Revoke button, and stops
working when the account is disabled. The person's own stored keys are untouched.

## Git

Under **Settings → Git**, each person adds a token for GitHub and/or GitLab (or your own GitLab):
a fine-grained GitHub token with *Contents: read and write*, or a GitLab token with
`read_repository` and `write_repository`. It is checked with the host, stored encrypted, and
never enters the sandbox: Git in the sandbox sends `https://github.com/…` (and `git@github.com:…`)
to the server's Git proxy, which adds the token. Commits carry the person's name and email, and
every push is in the admin activity log.

## Internet access from sessions

Sessions reach the internet through an allowlist proxy on the server (`HTTPS_PROXY` is set in
every sandbox). By default only Git hosts and package registries (npm, PyPI, crates.io, Go,
Maven, RubyGems, NuGet, Packagist, Ubuntu) are allowed; admins edit the list, or open it to any
public website, under **Admin → Settings**. Internal addresses (private networks, the cloud
metadata service) are refused even for allowed names, and blocked attempts are logged. On a
server with the firewall from the AWS setup (`deploy/aws/files/ved-firewall`, nftables matching
the sandboxes' cgroup), programs in sandboxes can't go around the proxy; the admin page shows
whether this is enforced.

## What admins control

**People.** Invite (one-time sign-up link, 3 days), change role (member or admin), disable (signs
them out and stops their sandbox at once), make a password link (24 hours; signs out every
browser), stop a running session. The last active admin can't be demoted or disabled.

**Who pays for model calls.** Per person: *Organisation* (the organisation's key, within a monthly
budget) or *Their own* (the person adds their own key in Settings; no budget). The default for new
accounts is in Settings. Switch anyone at any time; it applies to their next model call.

**Budgets.** A monthly limit in USD on organisation keys, per person or the default for everyone
(empty = no limit). When it is used up, the gateway refuses further calls with a clear message
until the next calendar month (UTC) or until you raise it. Spend is counted by the gateway from
each provider's answer, using Ved's price list, so it can't be changed from inside a sandbox.

**Permission modes.** Which of *Ask before edits*, *Edit automatically*, *Plan* and *Bypass* people
may use. Bypass is off by default and also needs the policy to allow it.

**Allowed models.** Prefixes of `provider/model`, one per line (`anthropic/claude-sonnet`,
`openai/`). Empty means any model the providers offer.

**Policy for every session.** [Managed settings](admin.md) written read-only into every sandbox:
deny rules, disabled features, audit. The default turns off bypass, `ved cloud`, `ved daemon` and
`ved ops` inside sessions. Changes apply to sessions that start afterwards.

**Spend, Ved Ops and Activity.** Spend per day and per person from the gateway's ledger; the Ved
Ops dashboard built from everyone's usage logs (sessions, model speed and failures, tool errors,
safety decisions); and a log of every admin action and sign-up.

The same tasks from a shell (as the `ved` user):

```bash
ved server status          --data /var/lib/ved-server
ved server add-user dev.kumar [--admin]
ved server reset-password dev.kumar
ved server set-key openai  < key.txt
```

## Security

| Concern | How Ved Server handles it |
|---|---|
| One person reading another's files | Each sandbox has its own mount, PID, IPC and UTS namespaces and sees only that person's `work` and `home`. The data folder, other people's folders and the host's home folders are not mounted |
| The agent reading API keys | Keys are encrypted in `ved.db` (or in the server's environment) and never enter a sandbox. Inside, providers point at the gateway with a token that only works on this server, for that person, within their budget and the model allowlist, and dies with the sandbox. The token is passed in the environment, not on a command line |
| Changing the rules from inside | The policy file is read-only in the sandbox; the relay refuses methods and modes the server doesn't allow (`auth/login`, `shutdown`, bypass unless enabled) and pins every working folder inside `/work`; spend is counted outside the sandbox |
| Stolen sessions and cross-site attacks | Random session cookies stored only as hashes, HttpOnly + SameSite=Strict (+ Secure on https); state-changing calls need an `X-Ved` header and a same-site Origin; the WebSocket checks Origin; strict CSP with no inline script; no framing by other sites |
| Password guessing | Argon2id hashes; 5 failed tries per username (and 25 per address) lock sign-in with growing delays; unknown usernames take as long as wrong passwords |
| Runaway use | Per-person memory and process limits (cgroups), idle sandboxes stopped, a cap on running sandboxes, monthly budgets |
| Lost links | Sign-up and password links are single use, expire, and are stored only as hashes |

Things to know:

* **Network.** Sandboxes share the server's network so they can reach the gateway, `git` remotes
  and package registries. They can also reach other services the server can reach. Put the
  server in a network segment that only allows what people need, or use a proxy (`pass_env`).
* **Same OS user, never root.** All sandboxes run as the `ved` user; the separation comes from the
  namespaces. Don't run other services as `ved`. `ved server start` refuses to run as root, since
  every sandbox would then be root too.
* **The environment file.** Keep `/etc/ved-server.env` owned by root with mode 600: systemd reads it
  before switching to `ved`, and sandboxes (which see `/etc` read-only) can't.
* **Backups.** Back up the data folder. Keep a copy of `master.key` separately: without it,
  stored API keys can't be decrypted (re-enter them), while everything else still works.
* **Upgrades.** Replace the binary (`ved update`, or the installer) and restart the service.
  Running sandboxes stop; people reload the page and resume their conversations.

## For developers

`ved server start --allow-no-sandbox` with `"sandbox": {"driver": "none"}` runs sessions without
isolation, for trying the server on a laptop. Never use it on a shared machine.

The browser speaks the [`ved serve` protocol](PROTOCOL.md) over `/ws` (cookie-authenticated), with a
few differences listed there under "Through Ved Server".
