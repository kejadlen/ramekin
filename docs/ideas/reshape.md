# Reshaping ramekin

Status: proposed (2026-11). Nothing is implemented. This doc ties together
[`nix-redesign.md`](nix-redesign.md) and [`broker.md`](broker.md), which
were designed separately, and changes how Rex fits. The Rex details come
from Rex's public docs and haven't been tested against a running Rex.

## Summary

Ramekin becomes **a sandbox plus a channel**. Nix supplies everything
inside the sandbox. Agents plug in as adapters. A Rex server runs *inside*
the sandbox, so agents get Rex's full power without reaching the host, and
your Mac's Rex app connects to it as a remote. That waits on Rex adding
per-host Remote Control permissions. Until then, Rex goes through the
broker, which is the one path to the host, carrying the outbox, Rex, and
later plans and host services.

## Where ramekin is today

It does four jobs:

1. **Provisioning.** `assets/Dockerfile` resolves latest releases with curl
   and jq, hardcodes aarch64, builds git from source, and npm-installs both
   agents. A repo can add `.ramekin/Dockerfile` on top.
2. **Sandboxing.** KDL layers, profiles, mounts and masks, persistence
   policies, caches, and the Docker/Apple runtime seam.
3. **Agent adapters, hardcoded.** The `Agent` enum in `src/config.rs` holds
   each agent's config allowlist and container paths, `AgentState` in
   `src/main.rs` holds its persistence policy, `agent_command` holds its
   prompt flag, and the image bakes in Claude's bypass-mode managed
   settings.
4. **Talking back to you.** The outbox is a directory. The broker is
   designed but not built.

The nix redesign takes over job 1. This doc is about 3 and 4, and about
where Rex sits.

## Shape

```
host (Mac)                                   container
----------                                   ---------
Rex.app ──http 127.0.0.1:<port>──────────>  rex server (main process)
                                               ├─ pane: agent (pi | claude | …)
                                               ├─ panes the agent opens
                                               └─ rex CLI, REX_SERVER set
ramekin run (supervisor)
  ├─ broker <──/run/ramekin/broker.sock──── ramekin mcp | ramekin call
  │    ├─ outbox
  │    └─ plans (later), host services (later)
  └─ teardown when the container exits
nix store volume ──read-only /nix─────────>  harness devShell over project devShell
```

## Agents as adapters

Pi and Claude stay the defaults, but adding another agent to experiment
with should be a config change, not a code change. With nix supplying the
binaries, what ramekin knows about an agent reduces to five things:

| Piece | pi | claude |
|---|---|---|
| Command | `pi` | `claude` |
| Prompt | `--append-system-prompt <text>` | `--append-system-prompt-file <path>` |
| Host config allowlist | `~/.pi/agent/{AGENTS.md,settings.json,…}` | `~/.claude/{CLAUDE.md,settings.json,…}` |
| State policy | ephemeral, keep `auth.json`, `models-store.json`, per-repo `sessions/` | persistent, discard `statsig/`, `todos/`, … |
| Unattended mode | none needed | managed settings file + `IS_SANDBOX=1` |

These become an `agent` definition. The two built-in ones are compiled in,
and the user layer can add more:

```kdl
// ~/.config/ramekin/agents.kdl. Illustrative: the flags and paths
// are placeholders, not any real agent's.
agent "newagent" {
    command "newagent"
    prompt file="--system-prompt-file"      // or string="--flag"
    config "~/.newagent" {
        "AGENTS.md"
        "config.toml"
    }
    state "persist" {
        discard "log"
    }
    args { "--no-confirm" }                 // its unattended mode
}
```

- `state "ephemeral" { keep … }` and `state "persist" { discard … }` are
  the two existing policies, now data instead of code. The teardown
  logging of discarded writes works the same for any agent.
- Unattended mode is `env`, `args`, and `file` entries the session mounts.
  Claude's managed settings move out of the image into a session-mounted
  `/etc/claude-code/managed-settings.json`, so the image stops knowing
  about any particular agent.
- **`agent` is a user-layer-only node.** An adapter names host paths to
  mount, so a repo defining one would be R1 (a repo granting itself host
  access) again. A repo can still *select* a profile whose agent the user
  defined.
- Profiles keep picking the agent, as they do now.

The binary for a new agent comes from the harness flake, like pi's and
Claude's.

## Environment

The nix redesign stands as written: a bootstrap image, a harness flake on
the host, the repo's own flake for its toolchain, two-phase sessions with
a read-only `/nix`. Ramekin's own repo still ships almost nothing
nix-wise. Two things that could have pushed it to grow don't need to:

- **The in-container `ramekin`.** The broker needs a Linux `ramekin` in the
  container. The release workflow already builds Linux binaries and a
  DotSlash file, so the harness flake pulls the matching release (a
  `fetchurl` or that DotSlash file). A dev build can be mounted over it.
- **Agent integrations.** These are embedded in the CLI and mounted per
  session, the same way the prompt is. See [Integrations](#integrations).

The bootstrap image stays a short Dockerfile (static nix, certs, env), so
there's nothing for nix to build there either.

Reasons to grow ramekin's flake later, none of which apply yet: a second
person wants a ready-made harness (`lib.mkHarness`), the harness flake in
dotfiles gets repetitive, or the image needs pinning tighter than a
Dockerfile gives.

## Rex inside the container

### Why

The merged broker design exists because Rex's socket is full control of
the host account and has no scoped access. A Rex server inside the
container doesn't have that problem: full control of it is control of the
sandbox, which the agent already has. So the agent can use the real `rex`
CLI (`split`, `run`, `capture`, `wait`, `events`, `do`) with no broker, no
pane-ownership rules, and no `docker exec` panes. The Rex service in
`broker.md` is dropped once this lands. Until then it's the interim path
(see [the client edge](#the-client-edge)).

It also makes Rex where sessions live. Each session is a remote host in
your Rex app, with its own tabs, status, and history.

### The process

The container's main process is the Rex server, started by ramekin:

```sh
rex server run \
  --listen unix:///run/rex/server.sock \
  --extra-listen http://0.0.0.0:7297 --allow-anonymous \
  --no-fs \
  --restore=false \
  --exit-empty \
  --state-dir /root/.ramekin/rex \
  --config /root/.ramekin/rex/init.lua \
  --max-sessions 8 --max-windows 16 --max-panes 32
```

Then it opens the first session running the agent's command, via
`rex new ramekin -- <agent command>` once the socket is up.

- `--exit-empty` ends the server when the last session closes, which
  stops the container and triggers teardown. The agent exiting no longer
  ends the session by itself if the agent left other panes open. That's
  deliberate.
- `--no-fs` turns off `rex cp`'s file block. See [the client
  edge](#the-client-edge).
- `--restore=false` because the container is fresh each session and
  saved commands can hold secrets. Restoring across sessions is an open
  question.
- `init.lua` is generated by ramekin into the session dir and mounted
  read-only. It can bring in your Rex config (`~/.config/rex`, read-only)
  for keybindings and look. `rex config reload` is refused over remote
  connections, but it works from inside the container, which is fine
  because the file is read-only.

The Linux `rex` binary comes from the harness flake. Rex ships a Nix flake,
but the Linux server is still tester-only and fetching it needs
`REX_PACKAGE_TOKEN`. The token belongs to the *build* phase only, as a
build-container secret, never in the agent container.

### Connecting from the Mac

Rex has no auth of its own. It trusts whoever can reach a listener. So the
listener is plain HTTP with `--allow-anonymous`, and reach is controlled
by the network:

- The port is published to the host's `127.0.0.1` on a random port, never
  to `0.0.0.0`.
- **Each session gets its own network**, so one session's container can't
  reach another's Rex server. Compose already makes a network per project
  under Docker. Apple's runtime needs checking.
- Any process on your Mac can reach localhost. That only reaches the
  sandbox, so it's accepted.

ramekin registers the session with `rex hosts add ramekin-<slug>
http://127.0.0.1:<port>` and opens it in the app. SSH and the Tailscale
options don't fit. SSH needs sshd in every container, and built-in
Tailscale needs an auth key next to the agent. Tailscale is the natural
fit for remote sessions later (checking in from the iOS app), with the key
in the build phase or a sidecar.

### Session lifecycle

Today `ramekin run` attaches your terminal, and teardown runs when the
agent exits. With Rex, the session's UI is in the Rex app, and Rex sessions
outlive their client. So:

- `ramekin run` becomes a **foreground supervisor** in the terminal where
  you ran it. It starts the container and the broker, opens the session in
  Rex, logs broker calls and status, and runs teardown (outbox, discarded
  writes) when the container exits. Ctrl-C stops the session.
- `ramekin ls`, `ramekin attach <slug>` (reopen in Rex), and
  `ramekin stop <slug>` manage running sessions.
- Without Rex, or with `frontend "terminal"` in KDL, ramekin keeps today's
  behavior: no Rex server, terminal attached to the agent. That's also the
  fallback if [the client edge](#the-client-edge) can't be made safe.

### The client edge

This is the new risk. Your Mac's Rex app is now a client of a server the
agent controls. From Rex's docs, a server or a program in one of its panes
can ask the client to:

- **Open URLs and files on the Mac** (`rex open`, `client.url.open`). A
  file is downloaded through the terminal and opened in its default app.
  That's a path from the agent to running something on the Mac (a
  `.command` file opens Terminal and runs it).
- **Forward ports** (`rex forward`, `client.host.forward_port`). Depending
  on direction, this could expose the Mac's localhost services to the
  container.
- **Run client actions** via `client.perform`, which the client "may
  decline". The client can also receive keybindings and actions from the
  server's config, which you then trigger by pressing a key.
- **Notify** via OSC 9/777, gated by the "Terminal notifications" setting.
- **Launch apps through links**, gated by "Links that open apps"
  (ask/always/never).

The Mac app's **Remote Control** setting ("Let Rex and other clients
perform actions in this app") is documented as gating client actions from
the CLI, scripts, and agents, such as `rex do pane.split` (customize/actions,
automate/shell-scripting, automate/agent-skill). It is one global switch in
Client Info, not per host. The docs don't say whether it also covers
`rex open`, `rex forward`, or `client.perform` in general, and no prompt or
allow list is documented for `rex open`. OSC 52 isn't mentioned. The only
clipboard hook is a `terminal.clipboard_written` Lua event, with no word on
gating. There's also no documented URL scheme or action arguments for
opening a given host in the app from outside.

Requirements before this ships, verified against a real Rex:

1. Opening files, opening URLs, forwarding ports, and `client.perform`
   from a ramekin host are refused, either per host or because Remote
   Control is off. If that can only be set globally, decide whether you
   can live with it off.
2. OSC 52 clipboard writes from a ramekin host are refused or prompt.
3. `--no-fs` actually blocks `rex cp` in both directions.
4. Server-pushed keybindings can't bind a key to a client action that
   step 1 would otherwise refuse.

Disabling Remote Control isn't acceptable, since you use it for your own
scripts and agents. And it's global, so leaving it on means any connected
server's CLI can drive the app. Remote Control is also part of the point: an agent that can split
panes, switch your Mac to its session, or focus a tab is the utility.
**Decision (2026-11-28): ask superlogical for per-host control over which
client actions a host may perform.** A ramekin host would be allowed
layout and navigation (`pane.split`, `client.tab.goto`, session switching)
and refused the actions that reach the Mac beyond Rex (`client.url.open`,
opening files, `client.host.forward_port`, `pane.insert_file`, settings
and install actions, OSC 52 writes).
The Rex frontend waits on that. **Until then, Rex goes through the
broker** (decided 2026-11-28): the Mac app never connects to a ramekin
container, and the broker's Rex service from `broker.md` drives your host
Rex, with the useful Remote Control actions (switching your Mac to the
session's panes, focusing a tab) added as allowlisted tools. If per-host
permissions never come, that stays the design. The other fallback is a filtering proxy in
ramekin that passes the allowed client actions and drops the rest
(fragile, since Rex's protocol is undocumented).

Agent status (OSC 7501) keeps working with no special support, because the
agent's pane is a Rex pane now.

## The channel

The broker stays as designed, MCP over a session socket with the
in-container `ramekin mcp` and `ramekin call`. Its Rex service is the
interim way to reach Rex, and is dropped once the Rex frontend lands. It
becomes the **only** path from agent to host:

- **Outbox → broker tool.** `outbox_report { name, markdown }` replaces
  writing files into `/root/.ramekin/outbox`. Reports land in the same
  host dir and `ramekin outbox` is unchanged. The broker can cap size and
  count, and log each report. During migration, both work.
- **Plans** are as written in `broker.md`, later or never.
- **Later host services** would be things only the host can do and that
  the in-container Rex can't, like notifying your phone or opening a URL
  after you approve it. Each needs its own threat-model entry.

### The ramekin server

Some broker requests need you in the loop: plans, calls a service answers
with `NeedsApproval`, and outbox reports to read. With one broker per
`ramekin run`, those would be scattered across terminals. A single
long-running host process, `ramekin server`, collects them:

- **One queue for every session.** Each session's broker hands anything
  that needs you to the server over a host-only socket
  (`$XDG_RUNTIME_DIR/ramekin/server.sock`, or the macOS equivalent). The
  server holds them as pending items, each tagged with repo, session, and
  agent.
- **One place to review.** `ramekin inbox` lists pending items across
  sessions. `ramekin inbox show|approve|reject <id>` acts on one. `show`
  prints exactly what will run, as `broker.md` requires for plans.
  `ramekin plans` and `ramekin outbox` become views over the same queue.
- **Getting your attention.** The server notifies you when something
  arrives: a macOS notification, an OSC 7501 `blocked` status on the
  session's pane, and later a Rex float or your phone.
- **The agent waits or polls.** A call that needs approval returns a
  pending handle right away, so the agent isn't stuck on a long blocking
  call. It checks back with `request_status`, or the broker pushes the
  result as an MCP notification.
- **Fails closed.** If the server isn't running, anything that needs
  approval is refused with a message saying so. Calls the policy allows
  outright still work without it.
- **Decisions run on the host side.** Approval runs the call from the
  server, never from the agent, and only the exact call that was hashed
  when it was submitted.

The per-session broker keeps its socket and policy checks, so the server
adds no new path into the container. The server starts as a launchd agent
or on demand from `ramekin run`. It's also where session tracking
(`ramekin ls`) and, later, the Rex frontend's lifecycle would naturally
live.

## Integrations

Each agent's ramekin-specific setup is embedded in the `ramekin` binary,
like `ramekin-prompt.md`, and mounted read-only into each session at the
place the agent loads it from. That keeps it in step with the CLI without
packaging anything:

- **A Claude plugin.** The `ramekin mcp` server entry, an OSC 7501 status
  hook, and the ramekin skill. Today `skills/ramekin/SKILL.md` still
  documents `outbox diff` and `apply`, which were removed. Versioning the
  skill with the CLI fixes that kind of drift.
- **A pi extension.** The same broker tools as pi tools (wrapping the
  broker socket, replacing `ramekin call` instructions in the prompt),
  plus status.
- **Other agents** get `ramekin call` and the prompt, and an integration
  if they turn out to be worth one.

`ramekin-prompt.md` shrinks to what's true for every agent: the workspace,
the read-only store, the flake for missing tools, and the broker.

## Threat model delta

Against `../threat-model.md` plus the deltas in the other two idea docs:

- **New: the client edge (X1).** A hijacked agent drives the Mac's Rex app
  through its server: opening files and URLs, forwarding ports, client
  actions, misleading panes. **Open** until the four requirements above
  are verified. The terminal frontend avoids it.
- **New: cross-session Rex access (X2).** Another session's container
  reaches this session's anonymous Rex server. **Mitigated** by one network
  per session and publishing only to host localhost. Needs checking under
  Apple.
- **New: the Rex package token (X3).** `REX_PACKAGE_TOKEN` leaking from the
  build phase. **Mitigated** by keeping it out of the agent container.
  Same shape as R11, which the nix redesign removes.
- **Removed later: the broker's Rex service,** once the frontend lands. Its entries (pane clutter, panes
  that look like yours) move into X1, as panes in a separate host window
  labeled with the session.
- **Narrowed: R1.** `agent` adapters are user-layer-only, so a repo can't
  define one that mounts host paths.
- **Narrowed: R6.** Outbox reports go through a capped broker tool instead
  of free-form files.

## Sequencing

Each step is useful on its own:

1. **Agent adapters.** Move the `Agent` enum, the state policies, and the
   prompt flag into data, and the Claude managed settings out of the image
   into a session mount. No behavior change for pi and Claude.
2. **Nix environment.** As in `nix-redesign.md`.
3. **Rex verification.** Per-host trust from superlogical, then the
   client-edge requirements and the Apple networking tested against a
   real Rex before building anything on them.
4. **Broker core with the outbox and the Rex service on it.** The interim
   Rex path, with allowlisted Remote Control actions.
5. **Rex frontend,** once Rex has per-host permissions. The server as the
   main process, the supervisor, `ls`/`attach`/`stop`, and the `frontend`
   KDL node. The broker's Rex service is removed.
6. **The Claude plugin and pi extension.**
7. **The ramekin server and plans.** The server and `ramekin inbox`
   first, with outbox reports as the first queue items, then
   approval-needed calls and plans.
8. **Host services,** if wanted.

Steps 1, 2, and 4 don't depend on the Rex answers.

## Alternatives considered

- **Pi's loop on the host, tools in the container.** Pi extensions can
  reroute the built-in tools through custom `operations` (pi's `ssh.ts`
  and Gondolin examples). Pi would run on the host, and every tool call
  would `docker exec` into the container. The gain is small: provider
  credentials stay off the container, and pi's config loads natively.
  The cost is that the pi process, its extensions, and anything it loads
  from the repo join the host's trust boundary, so any tool left unrouted
  runs on the Mac. It only works for pi, too. Not worth it over keeping
  everything in the container. If credential exposure becomes the worry,
  a host-side credential proxy that injects provider keys into outbound
  requests (the pattern Docker Sandboxes uses for pi) is a cheaper fix
  that works for every agent.
- **Codemode-style MCP in a constrained runtime.** It narrows some risks
  but still leaks through whatever the tools reach, and the container
  already constrains execution. Not pursued.

## Open questions

1. **Remote Control's scope.** Does it gate `client.perform`, `rex open`,
   and port forwards, and can it be set per host? Everything in the client
   edge depends on this.
2. **Attaching from the CLI.** Is there a way for ramekin to open a remote
   host's session in the Mac app (a URL scheme, `rex do -C`, or the
   `hosts add` side effect)? The docs don't say.
3. **Apple networking.** Can Apple containers get a network each, and can a
   port be published to host localhost only?
4. **Restoring across sessions.** Rex can restore Claude and pi with the
   Program Resume Protocol. Is resuming yesterday's session in a fresh
   container worth persisting the Rex state dir per repo, given saved
   commands are plain text?
5. **Adapter edges.** Agents that need a writable config dir, or that read
   config from the workspace in odd places. Find out when adding the
   third agent.
6. **How much moves into the server.** It starts as the approval queue.
   Should it also own session lifecycle (`ls`, `stop`, teardown) and the
   brokers themselves, so `ramekin run` becomes a thin client?
