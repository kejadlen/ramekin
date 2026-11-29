# Ramekin

Containerized harness for running coding agents: the [pi coding agent](https://github.com/badlogic/pi-mono) or [Claude Code](https://github.com/anthropics/claude-code).

## Quick start

```sh
ramekin                # run the default profile (pi) against the current directory
ramekin -p claude      # run Claude Code instead
ramekin /some/path     # mount a specific workspace
ramekin run --rebuild  # force a full image rebuild
ramekin -- --model X   # forward extra args to the agent
```

Ramekin builds the agent's tools from nix flakes (or a container image, with `toolchain "dockerfile"`), starts a container with Docker (or [Apple containers](#runtime)), and attaches your terminal. Auth tokens and session history persist across runs.

## How it works

A Rust CLI drives the container runtime. On each run it:

1. Resolves the active profile (which picks the agent) and merges config layers
2. Builds the base image (`ramekin-agent`, carrying both agents), and a project-specific layer if one exists
3. Renders the system prompt and creates fresh agent dirs (plus, under Docker, a compose config), all in a session-scoped cache directory
4. Starts the agent container with the workspace mounted at `/workspace/<slug>` (where `<slug>` is `<dirname>-<hash>`, so cwd-keyed agent state never collides across repos)
5. Attaches interactively, then tears down on exit — logging any state the agent wrote to its session-scoped dirs before discarding it, and keeping any config problem reports the agent left in its outbox

Concurrent sessions don't interfere: everything a run touches is either read-only config, session-scoped plumbing under a random session id, or agent state the agent itself manages concurrently.

### Subcommands

`run` (default) starts a containerized agent session. Pass `--rebuild` to ignore Docker layer cache and pull fresh base images, `-p <profile>` to pick a profile for this run.

`config` prints the active profile, runtime, resolved paths, volume mounts, and Dockerfile status without starting (or mutating) anything — useful for debugging mount issues.

`outbox` reviews config problems reported by agents — see [Outbox](#outbox).

`completions <shell>` generates shell completions for bash, zsh, fish, elvish, or powershell. Pipe the output to a file sourced by your shell:

```sh
ramekin completions zsh > ~/.zfunc/_ramekin
ramekin completions bash > ~/.local/share/bash-completion/completions/ramekin
```

### Profiles

A profile is a named bundle of agent + provider plumbing: which agent to run, env vars (with host passthrough for credentials), and extra mounts. The binary ships two trivial profiles — `pi` and `claude`, bare agents with no provider plumbing — so ramekin runs with zero config. Everything richer is defined in KDL:

```kdl
// e.g. ~/.config/ramekin/profiles.kdl — symlinked from dotfiles, shared
profile "claude-bedrock" {
    agent "claude"
    env {
        CLAUDE_CODE_USE_BEDROCK "1"
        AWS_PROFILE              // bare = pass the host's value through
    }
    mounts { "~/.aws" }
}

profile "pi-glm" {
    agent "pi"
    env {
        ANTHROPIC_BASE_URL "https://open.bigmodel.cn/api/anthropic"
        ZHIPU_API_KEY
    }
}
```

A bare `profile "name"` node (no block) *selects* a profile. Selection precedence, lowest to highest: binary default (`pi`) → user KDL (the per-machine default) → project KDL → `-p` on the command line. Profile selection subsumes agent selection; there is no separate `--agent`. Model choice within a provider stays out of profiles — that's per-run agent args after `--`.

Profiles merge by name across layers and the last writer takes the whole definition. Fine-grained tweaks (one env var) go through the ordinary layered `env`, which overlays the active profile's env per variable.

Provider credentials never appear in config: passthrough env forwards host values at run time, mounts carry their own files, and OAuth lives in the container's persistent agent state.

### Runtime

Ramekin runs sessions under Docker by default. To use Apple's [`container`](https://github.com/apple/container) CLI instead, set the runtime in any config layer; the highest layer that names one wins:

```kdl
// ~/.config/ramekin/config.kdl
runtime "apple"
```

The Apple runtime needs its system services running (`container system start`). Each session is a single foreground `container run`, with no compose. Mounts, env, masks, and custom Dockerfiles behave the same under both runtimes. Under Apple, a host path containing a colon can't be mounted, and ramekin reports an error instead of starting.

### Toolchain

The session's tools come from nix flakes by default. That needs a harness flake at `~/.config/ramekin/flake.nix`; start from [`nix/harness/flake.nix`](nix/harness/flake.nix), which builds one shell per agent over the repo's own `devShells.default`. Each launch then runs in two phases against a shared `ramekin-nix` store volume:

1. **Build.** A short-lived container with the store writable and the workspace and harness read-only (no agent, no env, no agent state) builds the harness shell named after the session's agent (or `default`) into a per-repo profile. A repo with a `flake.nix` is swapped in for the harness's empty placeholder.
2. **Run.** The agent's container mounts the store read-only and runs the agent inside that profile.

The build phase is skipped when nothing it reads has changed: the harness dir, the repo's tracked `*.nix` files and `flake.lock`, and the agent. `ramekin config` says whether the next launch rebuilds, and `ramekin run --rebuild` forces it. `ramekin gc` frees space in the store volume, keeping each repo's current profile; it refuses while any session has the volume mounted.

Under the Apple runtime each container is its own VM, and the store volume is a disk image each one mounts, so only one may write it at a time. Sessions share an up-to-date store read-only, but a launch that needs a rebuild, and `ramekin gc`, refuse while another session has the store, and no session starts while a build or gc is running. Build and gc containers run with 4 GiB of VM memory; the machine default (as low as 1 GiB) is too small for nix builds, where patchelf rewriting a large binary in place can be OOM-killed.

Under nix, `.ramekin/Dockerfile` is ignored (with a warning), and the agent can't install tools itself: missing project tools go in the repo's `flake.nix`, picked up on the next launch. See [docs/ideas/nix-redesign.md](docs/ideas/nix-redesign.md) for the design.

`toolchain "dockerfile"` takes the tools from the base image's Dockerfile instead, plus a repo's `.ramekin/Dockerfile`. It layers like `runtime`, so set it in `~/.config/ramekin/config.kdl` for every repo, or in a repo's `.ramekin/config.kdl` for one that isn't on nix yet:

```kdl
// .ramekin/config.kdl
toolchain "dockerfile"
```

### Agent config

Agent config comes from the host's own dirs — the agents are also used locally, so their config already exists where they look for it. The config-shaped entries mount read-only at their normal paths inside the container:

- pi: `~/.pi/agent/` — `AGENTS.md`, `settings.json`, `models.json`, `keybindings.json`, `extensions/`, `skills/`, `git/` (the clones of the git packages named in `settings.json`, so the container runs whatever the host pi has installed)
- claude: `~/.claude/` — `CLAUDE.md`, `settings.json`, `skills/`, `agents/`, `commands/`, `hooks/`

Ramekin keeps no parallel copy — edit the host files (or the dotfiles they symlink to) and the next session sees the changes. The rest of each host dir is runtime state (credentials, transcripts) and never enters the container. Project-level agent config (`.claude/`, `CLAUDE.md`, `AGENTS.md` in the repo) rides the workspace mount; the agents layer it themselves.

Config is immutable from inside the container by design: in-container edits fail loudly, and the [outbox](#outbox) is where the agent reports problems with it.

### Persistence

Both agents follow the same policy: ephemeral by default, allowlist what persists. Each session gets a fresh, empty writable config dir (`/root/.pi/agent` or `/root/.claude`), discarded on teardown, with the persistent pieces bound on top. Global pieces live under `$XDG_DATA_HOME/ramekin/agents/<agent>/`, per-repo pieces under `$XDG_DATA_HOME/ramekin/repos/<slug>/`, so the containerized agent keeps its own credentials, separate from the host's.

| | pi | claude |
|---|---|---|
| Global | `auth.json`, `models-store.json` (the model catalog cache) | `.credentials.json`, `history.jsonl`, `plugins/` |
| Per repo | `sessions/` | `projects/` (transcripts), and `~/.claude.json` (identity, onboarding, and user-scope MCP servers, at `repos/<slug>/claude.json`) |

A new repo's `~/.claude.json` starts as a copy of `agents/claude.json` if one exists, so identity and onboarding carry over from before it went per repo.

On teardown, ramekin logs anything else the agent wrote to its config dir before discarding it, so a path that deserves persistence gets noticed rather than silently vanishing. Known caches and scratch (Claude's `statsig/`, `todos/`, `shell-snapshots/`, `debug/`) are discarded without being logged.

### Custom agents

The user layer can define more agents, or redefine `pi` or `claude` by name, and a profile runs one with `agent "<name>"`:

```kdl
// ~/.config/ramekin/agents.kdl
agent "newagent" {
    command "newagent"                     // defaults to the agent's name
    prompt-flag "--system-prompt-file"     // takes the rendered ramekin prompt's path
    config "~/.newagent" target="/root/.newagent" {   // target defaults to the host dir
        "AGENTS.md"                        // the read-only config allowlist
        "config.toml"
    }
    state {                                // see Persistence
        global "auth.json"
        per-repo "sessions/" "/root/.newagent.json"
        junk "cache/"
    }
}

profile "new" {
    agent "newagent"
}
```

Only the user layer can define an agent: an agent mounts host paths and decides what persists outside the workspace, so a cloned repo's `.ramekin/config.kdl` can't. The agent's binary has to exist in the image; until the nix environment lands, install it from a project `.ramekin/Dockerfile`. `ramekin config` lists the known agents and where each came from.

### Volume mounts

Mount configuration merges across layers, lowest to highest precedence:

1. **Binary** — compiled-in staples (`~/.config/git`, `~/.config/jj`, read-only, skipped when missing) and the agent-config mounts described above
2. **Profile** — the active profile's `mounts`
3. **User** — every `*.kdl` in `$XDG_CONFIG_HOME/ramekin/`, merged as one layer (defining the same key twice within the layer is an error; per-file symlinking into dotfiles is a dotfiles decision)
4. **Project** — `<workspace>/.ramekin/config.kdl`, committed

Additional host paths can be mounted into the container via the KDL layers. Directories, files, and devices (such as `/dev/null`) all work. A configured mount whose source doesn't exist on the host is an error, not a silent skip — a mount that quietly failed to bind looks like a bug in the container. Create the path, or hide the target with a `/dev/null` mount if it isn't wanted. Only the mount that survives merging is checked, so a higher layer's override or mask also covers a lower layer's missing source.

```kdl
mounts {
    // Ranger database, writable
    "~/.local/share/ranger" writable=#true
    // Extra data at an explicit container path
    "~/datasets" target="/root/datasets"
}
```

A `mounts` block holds one child node per mount, mirroring `env`. The node name is the host source path (`~` expands to the home directory, and a relative path resolves against the workspace), with optional properties:

| Property | Description |
|---|---|
| `target` | Container path; `~` expands to the container home, a relative path resolves against the workspace mount, and omitting it derives the target from the source |
| `writable` | `#true` allows writes (read-only by default) |

When two layers define a mount with the same container target, the higher layer wins wholesale. A `/dev/null` source follows that same rule and binds nothing readable, which hides whatever the target would otherwise hold — a mount from a lower layer, a file the image ships, or a file in your own workspace. The path still exists in the container; only its contents are gone. Hiding a directory binds a session-scoped empty directory instead, so listing the path succeeds and comes back empty:

```kdl
mounts {
    // Hide an agent-config entry this machine doesn't want
    "/dev/null" target="/root/.pi/agent/skills"
    // Hide the repo's .envrc from the agent
    "/dev/null" target=".envrc"
    // Same spelling for a directory; the agent sees it empty
    "/dev/null" target="secrets"
}
```

Precedence runs the other way too, so a project can mount back a path the user layer hides:

```kdl
// <workspace>/.ramekin/config.kdl — this repo's .envrc is fine to read
mounts {
    ".envrc"
}
```

Session mounts (the workspace, agent state, the rendered prompt, the outbox) are forced and cannot be overridden from config.

### Caches

A `cache` is a writable directory ramekin creates per repo and keeps across sessions. Build tools are the reason it exists: without one, every session pays a cold build, and pointing the tool at the workspace instead means the container and the host fight over one build directory.

```kdl
cache {
    // Cargo's build directory, shadowing the host's target/ inside the
    // workspace, so plain `cargo build` finds it
    target
    // uv's cache, at an explicit container path
    uv "~/.cache/uv"
}
```

Each child node names a directory under `$XDG_DATA_HOME/ramekin/repos/<slug>/caches/`; its argument is the container path, resolved like a mount target (`~` is the container home, a relative path resolves against the workspace mount). Omit the argument and the name serves as the path — a bare `target` is the whole declaration for a build directory the tool already looks for in the workspace. Caches merge by name across layers, so a higher layer can retarget one, and two names claiming the same container path is an error.

Unlike `mounts`, the host side isn't configurable and the directory is created when missing instead of erroring — a cache that silently failed to mount would look like nothing but slow builds. Caches are per repo because build directories can't be shared: tools take an exclusive lock on them for the duration of a build, and a toolchain change invalidates their contents wholesale. Download caches have the opposite shape — keyed by name and version, safe to share — so those belong in `mounts`:

```kdl
mounts {
    "~/.cache/ramekin-rust/registry" target="/root/.cargo/registry" writable=#true
}
```

### Environment variables

`env` has exactly one syntax: a block with one child node per variable. The single argument is the value; omit it to pass the host's value through at run time (the value never lands in config or the generated compose file). `env` merges per variable across layers, overlaying the active profile's env.

```kdl
env {
    RUST_BACKTRACE "1"
    GITHUB_TOKEN            // forwarded from the host environment
}
```

### Outbox

Shared config is read-only in the container, so the outbox is how an agent reports problems with it. Each session mounts a fresh, empty dir at `/root/.ramekin/outbox` (host: `$XDG_DATA_HOME/ramekin/repos/<slug>/outbox/<session-id>/`), and the system prompt tells the agent to write a Markdown file there describing each config problem it hits, rather than a fix. Empty outboxes vanish at teardown; anything left becomes a pending report.

```sh
ramekin outbox list                           # pending reports across sessions
ramekin outbox show [<slug>/<session>/<path>] # print reports
ramekin outbox discard <slug>/<session>       # drop reports
```

Fixing the config is up to you on the host, for example by handing a report to an agent running there.

### Container environment context

A built-in system prompt (`ramekin-prompt.md`) is rendered per session, mounted read-only at `/root/.ramekin/ramekin-prompt.md`, and passed to the agent (`--append-system-prompt` for pi, `--append-system-prompt-file` for Claude). It tells the agent about the container environment — the workspace mount, ephemeral filesystem, read-only config, the outbox, and networking. `AGENTS.md`/`CLAUDE.md` remain fully available for user customization.

For Claude, ramekin turns on yolo mode: each Claude session mounts managed settings read-only at `/etc/claude-code/managed-settings.json`, setting `permissions.defaultMode = bypassPermissions`, and the base image sets `IS_SANDBOX=1` to acknowledge the container as the sandbox.

The base image also sets `RAMEKIN=1`, so host config mounted into the container, such as a pi extension or a Claude hook, can check for it to detect a ramekin session under any runtime.

### Custom Dockerfile

Place a `Dockerfile` at `.ramekin/Dockerfile` in your workspace to extend the base agent image. Use `FROM ramekin-agent` to layer on top — the base image carries both agents (the compose config picks the entrypoint per session) plus Node.js, git, jj, ripgrep, fd, just, jq, difftastic, dotslash, and ranger.

The workspace is used as the build context, so `COPY` instructions work relative to the project root.

```dockerfile
FROM ramekin-agent
RUN apt-get update && apt-get install -y ruby && rm -rf /var/lib/apt/lists/*
```

## Development

```sh
cargo check    # type-check
cargo fmt      # format
cargo clippy   # lint
cargo test     # run tests
just           # all four
just install   # cargo install from local source
```
