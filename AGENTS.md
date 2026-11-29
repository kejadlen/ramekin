# Agents

## Project

Ramekin is a containerized harness for running coding agents — the [pi coding agent](https://github.com/badlogic/pi-mono) or Claude Code, selected via profiles. A Rust CLI builds a Docker image carrying both agents, generates a compose config at runtime, and attaches the user's terminal to the agent container. Network restriction via a firewall sidecar is planned but not yet implemented.

## Repository layout

```
Cargo.toml              # Single-crate workspace
src/
  main.rs               # CLI: agent state, session assembly, outbox commands
  config.rs             # KDL parsing, config layers, profiles, mount resolution and merging
  outbox.rs             # Pending config problem reports: scan, show, discard
  runtime.rs            # Container runtimes (Docker, Apple): image builds, session runs, compose generation
build.rs                # Sets RAMEKIN_VERSION from env or git rev
assets/
  Dockerfile            # Base image: both agents (+ IS_SANDBOX, RAMEKIN)
  Dockerfile.nix        # Bootstrap image for `toolchain "nix"`: static nix, CA certs, nix.conf
  nix-build.sh          # The nix build phase, run by `sh -c` in the build container
  nix-gc.sh             # `ramekin gc`: drop old profile generations, collect the store
  claude-managed-settings.json  # Mounted into Claude sessions: bypass-permissions mode
  ramekin-prompt.md     # System prompt template appended inside the container
nix/
  harness/flake.nix     # Template harness flake (agent tools over the project devShell); not yet used by the CLI
  empty-project/flake.nix  # The harness's placeholder `project` input: no outputs
clippy.toml             # Disallows std::fs in favor of fs-err
justfile                # Local dev tasks (check, fmt, clippy, test, install)
.github/workflows/
  ci.yml                # CI: fmt + clippy + test
  release.yml           # CalVer release: build macOS + Linux binaries + DotSlash
```

## Build and test

```sh
cargo check    # Type-check
cargo fmt      # Format
cargo clippy   # Lint
cargo test     # Run tests
just           # All four
```

## Conventions

- Rust edition 2024, resolver v2 workspace.
- Error handling uses `miette`. Prefer `wrap_err` / `bail!` over `.unwrap()`. Use `.into_diagnostic()` to convert standard errors before `?` or `.wrap_err()`.
- File I/O uses `fs-err` instead of `std::fs`. The clippy config enforces this.
- Logging uses `tracing` with `tracing-subscriber` and `EnvFilter`. Use `tracing::info`, `tracing::error`, etc. — not `println!` or `eprintln!`.
- All CI checks must pass: `cargo fmt --all --check`, `cargo clippy --workspace -- -D warnings`, `cargo test --workspace`.

## Architecture notes

- The config redesign is documented in `docs/config-redesign.md`; all four steps of its sequencing are implemented.
- Config files are parsed directly with the `kdl` crate (`parse_config` in `config.rs`), not serde: the grammar is `mounts` blocks (one child node per mount: name = host source, `target`/`writable` properties), one `env` block syntax (bare child = host passthrough), `profile` nodes (with children = definition carrying `agent`/`env`/`mounts`/`args`, bare = selection), `agent` definitions (`command`, `prompt-flag`, `config` with its allowlist, `state` with `global`/`per-repo`/`junk`; user layer only), and a `runtime` node. Unknown nodes fail loudly.
- Config merges layers, lowest precedence first: binary (staples `~/.config/git`/`~/.config/jj` plus the active agent's config allowlist, mounted read-only, canonicalized, skip-if-missing), profile (the active profile's env, mounts, and args), user (every `*.kdl` in `~/.config/ramekin/`, merged as one layer, duplicate keys within the layer are errors), and project (`.ramekin/config.kdl`). A `/dev/null` source masks (removes) a mount inherited from a lower layer. `env` merges per variable; profiles merge by name, last writer takes the whole definition.
- Profiles subsume agent selection: the binary ships trivial `pi`/`claude` profiles, selection precedence is binary < user < project < `-p`. `Agent` (in `config.rs`) is data, not an enum: each agent's command, prompt flag, host config dir, allowlist, and container config dir, with `Agent::pi()`/`Agent::claude()` as the built-ins. User-layer `agent` nodes add or replace agents by name; a profile names its agent as a string, resolved in `load_from` after every layer loads (unknown names error there). Session files stay builtin-only; `AgentState` (in `main.rs`) carries its persistent host paths and session mounts.
- Persistence follows each agent's `StatePolicy` (in `config.rs`), applied by `AgentState` in `main.rs`, the same way for every agent: a fresh session dir at the container config dir, with `global` entries from `$XDG_DATA_HOME/ramekin/agents/<name>/` and `per_repo` entries from `$XDG_DATA_HOME/ramekin/repos/<slug>/` bound on top. Entries are files, or dirs with a trailing `/`; an absolute entry like `/root/.claude.json` is named without its dot (`repos/<slug>/claude.json`), and a missing per-repo file is seeded from the global file of the same name. Teardown logs discarded writes except `junk`. An agent's `session_files` (Claude's managed settings) are written per session and mounted read-only.
- Each workspace mounts at `/workspace/<slug>` (slug is `<dirname>-<hash>`, never a shared `/workspace`) so cwd-keyed agent state stays distinct per repo; compose's `working_dir` puts the agent there on start.
- The `Runtime` enum (`src/runtime.rs`) is the seam between session assembly and the container CLI: `main.rs` builds a `runtime::Session` (binds, masks, env, command) and the runtime renders it. A top-level `runtime "docker"|"apple"` KDL node selects it, highest layer wins, Docker by default. Apple runs one foreground `container run -it --rm`, mounts with `-v` (its `--mount` rejects single files), and hides masks with `--masked-path` because the host's `/dev/null` doesn't survive its VM boundary.
- Docker compose config is generated at runtime via `serde_yaml` over a typed `ComposeConfig` struct, not a static file. Volume mounts use the long-form bind syntax (`{type: bind, source, target, read_only}`), ordered lexicographically by target so parents precede children. Passthrough env vars render as bare names in the environment list.
- One base image (`ramekin-agent`) carries both agents; it has no ENTRYPOINT, and the generated compose config sets `entrypoint` to `pi` or `claude` per session. A project `.ramekin/Dockerfile` builds `FROM ramekin-agent` with a repo-specific tag. Image builds forward a host GitHub token (env vars or `gh auth token`) as a BuildKit secret for API calls.
- The outbox (`src/outbox.rs`) is the agent's only channel back to shared config: each session mounts a fresh dir at `/root/.ramekin/outbox` where the agent writes Markdown problem reports (not fixes); an `.agent` sidecar written outside the mount records whose config they concern; `ramekin outbox list|show|discard` reviews them.
- `toolchain "nix"` (`runtime::Toolchain`, the default; `toolchain "dockerfile"` opts back into image builds) swaps image builds for a two-phase session: `Ramekin::build_nix_env` builds the bootstrap image and runs `assets/nix-build.sh` in a one-shot container (`Runtime::run_oneshot`) with the `ramekin-nix` volume writable at `/nix`, the workspace and `~/.config/ramekin` read-only, and `RAMEKIN_AGENT` naming the harness shell to build into `/nix/var/ramekin/<slug>`; then the agent container mounts the volume read-only and runs `nix develop <profile> -c <agent> …` with `nix_session_env` (the linked bash on PATH, a read-only local store, no flake registry). The image's `use-sqlite-wal = false` keeps the store database readable from a read-only mount. The build phase skips itself when `nix_stamp` (a hash of the build script, the agent, the harness dir, and the repo's tracked nix files) matches the stamp beside the profile; `--rebuild` forces it, and a host copy at `repos/<slug>/nix-stamp` feeds `ramekin config`. The prompt's `{{TOOLS}}` note differs per toolchain. The host skips the build container when its stamp copy matches and the volume exists. Under Apple (`Runtime::shares_volumes_live` is false: each VM mounts the volume's ext4 image), a build or gc needs the volume to itself and no session starts while a `-build`/`-gc` container holds it; `apple_volume_users` finds holders by searching `container list --all --format json`, whose schema is undocumented. Apple sessions and one-shots pass `--memory 4G` (`APPLE_MEMORY` in `runtime.rs`) because the machine's default VM memory (2 GiB upstream, as low as 1 GiB) OOM-kills nix builds that rewrite large ELFs in place (claude-code's is 385 MB) and starves agent sessions. `ramekin gc` refuses while `Runtime::volume_users` finds containers on the volume, then runs `assets/nix-gc.sh` (drop non-current `<profile>-<n>-link` generations, `nix store gc`) in a one-shot container with only the volume.
- `Ramekin::resolve` is side-effect free (so `ramekin config` never mutates state); materialization happens in `run` via `AgentState::prepare`/`prepare_session`.
- The `ramekin-prompt.md` template is rendered per session (`{{WORKSPACE_PATH}}` → the workspace target), mounted read-only at `/root/.ramekin/ramekin-prompt.md`, and passed via `--append-system-prompt` (pi) / `--append-system-prompt-file` (Claude — its plain flag takes a literal string).
- Version is set at build time via the `RAMEKIN_VERSION` env var (used by CI) or falls back to `<YYYY-MM-DD-HHMM>+<jj change id>-dev`.

## Dependencies

- Production dependencies use `*` (unpinned) versions, except for pre-release crates which pin the exact version.
- Dev dependencies also use `*`. Do not pin to the version `cargo add` resolves.
- `Cargo.lock` is committed.

## Version control

- VCS is [jj](https://martinvonz.github.io/jj/latest/), not git.
- Run `just` before committing to catch format, lint, and test failures.
- Each logical change gets its own commit (`jj new -m "..."`). Do not bundle unrelated changes.
- Keep commits out of the working copy: describe with `jj describe -m`, then `jj new` before starting the next change.
- Unrelated files already in the working copy should be restored (`jj restore <path>`) before committing.

## Task management

Tasks are tracked with `ranger` (backlog name: `ramekin`). Use the `ranger` skill for commands and workflow. Pick up the next queued task from the top of the queue unless directed otherwise.

Key commands:
- `ranger task list --backlog ramekin` — list tasks
- `ranger task show <key>` — show task details
- `ranger task edit <key> --state done` — mark complete
