# Threat model

Ramekin runs coding agents with every permission prompt turned off: ramekin mounts managed settings that set Claude's `permissions.defaultMode` to `bypassPermissions`, and pi has no prompts to begin with. The container and its mounts are therefore the only thing standing between the agent and the host. This document describes what that boundary protects, who attacks it, where it holds, and where it doesn't.

It was last checked against the code at revision `d224f19` (Make nix the only toolchain). Revisit it whenever a change touches mounts, config layers, the bootstrap image, the nix build phase or store volume, persistence, or networking.

Each launch first runs a build phase: a short-lived container with the shared `ramekin-nix` store volume writable and the workspace and harness flake read-only, which builds the harness shell over the repo's own `flake.nix`. The agent's container then mounts the store read-only.

Out of scope: what model providers do with prompts, multi-user hosts, and network attackers between the host and the internet (TLS is assumed to hold).

## Assumptions

Every status below depends on these. If one breaks, re-read the risks that cite it.

- A1. The host user and host machine are trusted and not already compromised.
- A2. The `ramekin` binary and its release pipeline are trustworthy.
- A3. The container runtime isolates the container. Under Docker that means Linux namespaces with default capabilities and seccomp, inside Docker Desktop's VM on macOS or directly on the host kernel on Linux. Under Apple's `container`, each container is its own VM.
- A4. A read-only bind mount stays read-only. Remounting it writable needs `CAP_SYS_ADMIN`, which Docker's default capability set drops.
- A5. User-layer config (`$XDG_CONFIG_HOME/ramekin/`) and ramekin's state under `$XDG_DATA_HOME/ramekin/` are writable only by the host user, and never mounted into the container except where this document says so.
- A6. **The agent is not trusted.** Anything it reads — repo contents, issues, web pages, dependency source — can carry a prompt injection, so the agent may act for whoever wrote that text. This assumption drives the whole model.

## Assets

- The host filesystem outside the mounts: SSH keys, cloud credentials, browser profiles, other repos.
- Credentials the container can read: the agents' own auth (Claude's OAuth state in `~/.claude`, pi's `auth.json`), passthrough env vars, and credential dirs mounted by profiles (such as `~/.aws`).
- The integrity of the workspace, including its VCS metadata, because host tools later run code and config from it.
- The integrity of host agent config and ramekin config.
- Other repos' agent state: Claude transcripts and pi sessions.
- The shared nix store: every repo's session runs the tools in it.

## Actors

- The **hijacked agent**: the agent under an attacker's prompt injection (A6). This is the primary attacker, and it already has a shell inside the container.
- The **repo author**: whoever wrote a repo you run ramekin in, including one you cloned only to inspect. A repo's `flake.nix` is code the build phase runs.
- The **upstream supplier**: nixpkgs and its binary cache, the flake inputs a harness or project pins, and Hydra, which serves the static nix in the bootstrap image.
- The **host user**: the protected party. They run ramekin, review its outbox, and work in the same repos with host tools.

## How the pieces connect

The host user runs the `ramekin` CLI, which reads config from three places: the binary, the user's `~/.config/ramekin/`, and the workspace's `.ramekin/`. The CLI runs the nix build phase, then starts one container per session. The container sees the workspace read-write, host agent config read-only, agent state read-write, and the outbox read-write, and it has unrestricted network access.

The edges that matter most are the loops back to the host. The agent writes to the workspace, and the host later reads that workspace in two ways: ramekin reads `.ramekin/`, and the build phase evaluates `flake.nix`, on the next run, and host tools such as git, jj, direnv, and a host-side agent run config from it. The outbox is a second loop, ending at the host user and whatever agent they hand reports to.

```mermaid
flowchart LR
  subgraph Host
    user[Host user]
    ucfg[~/.config/ramekin]
    cli[ramekin CLI]
    tools[git / jj / direnv / host agent]
    state[$XDG_DATA_HOME/ramekin<br/>agent state, outbox]
    hcfg[Host agent config<br/>~/.claude, ~/.pi/agent]
    ws[Workspace<br/>incl. .ramekin/, .git/]
  end
  subgraph Container
    agent[Agent, root, no prompts]
  end
  subgraph Build[Build container]
    build[nix build phase]
  end
  store[(ramekin-nix<br/>store volume)]
  net((Internet))

  user --> cli
  ucfg --> cli
  ws -- ".ramekin/ read each run" --> cli
  cli -- runs --> build
  ws -- "ro, flake.nix" --> build
  ucfg -- "ro, harness flake" --> build
  build -- rw --> store
  build <--> net
  store -- ro --> agent
  cli -- starts --> agent
  hcfg -- ro --> agent
  ws <-- rw --> agent
  state <-- rw --> agent
  agent <--> net
  ws --> tools
  state -- outbox reports --> user
  user --> tools
```

## Risks

The following table summarizes each risk and its status. Statuses mean:

| Status | Meaning |
|---|---|
| Prevented by design | The attack cannot happen. |
| Mitigated | The attack fails unless an assumption breaks. |
| Addressable | Mitigation is possible but not yet done. |
| Open | Accepted; the attack succeeds. |

| ID | Risk | Status |
|---|---|---|
| R1 | A repo's project config or flake runs with the host user's trust | Addressable |
| R2 | The agent rewrites the project config or flake for its next session | Addressable |
| R3 | The agent plants config that host tools execute | Open |
| R4 | The agent exfiltrates credentials over the network | Addressable |
| R5 | One repo's Claude session contaminates every other repo's | Addressable |
| R6 | Outbox reports carry attacks to the host | Addressable |
| R7 | Root-owned setuid files escape onto Linux hosts | Addressable |
| R8 | Masks don't hold against the project layer | Addressable |
| R9 | A compromised upstream release lands in the session's tools | Open |
| R10 | The agent escapes the container | Mitigated |
| R11 | A host GitHub token leaks from a build | Prevented by design |
| R12 | The agent tampers with host agent config, its tools, or outbox metadata | Prevented by design |
| R13 | A project flake poisons the shared store | Addressable |
| R14 | Tracked files leak into the shared, readable store | Addressable |

### R1: A repo's project config or flake runs with the host user's trust

`.ramekin/config.kdl` is the highest-precedence config layer, and the code applies no restrictions to it. A repo author can commit one that mounts any host path, writable, by absolute path or by a relative path that climbs out of the workspace (`../../.ssh`). It can also pass through any host env var, select any profile, mount the Docker socket, and unmask paths the user layer hid. Running `ramekin` in a repo therefore trusts the repo author with the host user's home directory. Combined with R4, that's full credential theft from one `ramekin` invocation in a cloned repo.

The repo's `flake.nix` is the second half of this. The first launch in a cloned repo with a flake runs the author's derivations in the build phase, and until R13's build users exist they run as root against the store every repo shares. So running `ramekin` in a repo trusts its author twice: with the host home directory through the config, and with every later session's tools through the flake.

Mitigation would be a trust gate like direnv's `allow`: record a hash of each approved `.ramekin/config.kdl`, `flake.nix`, and `flake.lock` under `$XDG_DATA_HOME/ramekin/`, and refuse to run when any is new or changed. A narrower option for the config is to limit the project layer to workspace-relative mounts and literal env values; it does nothing for the flake.

### R2: The agent rewrites the project config or flake for its next session

The workspace is writable, `.ramekin/` lives in it, and ramekin reads `.ramekin/config.kdl` from the host on every run. A hijacked agent can add `mounts { "~" writable=#true }` and wait: the next session, in any agent, starts with the home directory mounted. This turns a contained compromise into a host compromise one restart later, and the host user never sees a prompt.

A read-only bind of `<workspace>/.ramekin` over itself closes the loop cheaply. The R1 trust gate also catches it, because the rewritten file no longer matches its approved hash.

`flake.nix` and `flake.lock` are loop files too: the next launch's build phase evaluates them with the store writable. Unlike `.ramekin/`, they can't be bound read-only, because editing them is how the agent adds tools. The build phase holds no credentials, host mounts, or agent state, so what the loop reaches is the store, which R13 covers; R13's build users are what contain it. The R1 trust gate, if built, should hash `flake.nix` and `flake.lock` alongside `.ramekin/config.kdl`.

### R3: The agent plants config that host tools execute

Anything in the workspace that a host tool executes is a path out of the container. Examples include `.git/config` (`core.fsmonitor`, `core.hooksPath`), `.git/hooks/`, `.jj/repo/config.toml`, `.envrc`, `.claude/settings.json` hooks for a host-side Claude, `justfile` recipes, and build scripts like `build.rs`. The host user triggers them by running everyday commands in the repo.

A `flake.nix` `shellHook` belongs on this list: a host-side `nix develop` or direnv `use flake` runs whatever the agent put there, and host builds run on the host's nix daemon. That's true of any repo with a flake and direnv, but under nix the agent is expected to edit `flake.nix`.

This is inherent to a writable workspace: the agent's job is to change code the host will run. Read-only overlays on `.git/hooks` and `.git/config` would narrow the surface at the cost of some VCS operations inside the container, but reviewing what the agent changed before running it on the host remains the real control. Status: Open.

### R4: The agent exfiltrates credentials over the network

The container has unrestricted egress, so anything the agent can read can leave. That includes the agents' own auth tokens, every passthrough env var, mounted credential dirs, and the workspace itself. The planned firewall sidecar would narrow this, but not close it: an allowlist that includes the model provider's API or GitHub still offers channels to send data through, such as gists or a second account's API key. Under nix, the allowlist also needs cache.nixos.org, the binary caches flake inputs use, and GitHub for flake inputs. The build container has network access and the read-only workspace, but no credentials.

### R5: One repo's Claude session contaminates every other repo's

Claude's config dir is fresh each session, but some of its persisted state is shared: `.credentials.json`, `history.jsonl` and `plugins/` mount read-write from `$XDG_DATA_HOME/ramekin/agents/claude/` and are shared by every repo. Transcripts under `projects/` and `~/.claude.json`, with its user-scope `mcpServers`, are per repo. A hijacked session in one repo can still read every other repo's prompts in `history.jsonl`, or install a plugin that loads in every later session.

Pi is better isolated, because its sessions are per repo, but its global `auth.json` and `models-store.json` are writable from every session.

Auth has to be shared so it survives switching repos. Closing the plugin vector needs per-repo `plugins/`, or a check at session start that flags new plugins.

The nix store volume is shared by every repo too. The agent's container mounts it read-only, so a session can't write it; R13 and R14 cover the build phase, which can.

### R6: Outbox reports carry attacks to the host

The outbox exists so the host user can hand reports to an agent on the host, which has no container around it. A report is agent-authored text, so it can carry a prompt injection aimed at that host agent. The format's rule — describe the problem, don't write a fix — is a convention the agent follows, not something ramekin enforces.

Two narrower problems are fixable in code. `ramekin outbox show` follows symlinks: `collect_files` classifies entries without following links, but `read_to_string` follows them, so a report that's a symlink to `~/.ssh/id_ed25519` prints the host file. `outbox list` and `outbox show` also print file names and bodies raw, so terminal escape sequences reach the host terminal. Refusing anything that isn't a regular file (via `symlink_metadata`) and stripping control characters before printing would fix both. The teardown log of discarded pi writes prints agent-chosen file names too.

### R7: Root-owned setuid files escape onto Linux hosts

The agent runs as root. Under rootful Docker on Linux, files it creates in the workspace or any writable mount are owned by root on the host, and bind mounts don't add `nosuid`. If the agent leaves a setuid-root binary in the workspace and the host user runs it, it runs as root on the host. Docker Desktop on macOS and Apple's runtime map file ownership to the host user, which should defeat this; that hasn't been tested. The Linux behavior is also reasoned from how bind mounts work rather than reproduced.

Running the container as the host user's UID (compose's `user:`), rootless Docker, or user-namespace remapping would close it. The nix store volume isn't host filesystem, and nix strips setuid bits from store paths anyway.

### R8: Masks don't hold against the project layer

A `/dev/null` mask in the user layer hides a path such as `.envrc` from the agent, but nothing makes that mask stick. The project layer can mount the path back, which the README documents as a feature, so masks only hold as long as R1 and R2 do. Separately, the build phase's flake evaluation copies tracked files past the masks, which R14 covers.

Either masks become a security control, which means user-layer masks that can't be overridden and that R14's fix also honors, or the README should state that they are a convenience.

### R9: A compromised upstream release lands in the session's tools

Inputs are pinned by hash only where a `flake.lock` is committed. The build phase runs with `--no-write-lock-file`, so a harness or project flake without a lock resolves its inputs afresh on every rebuild and records nothing; the harness template says to lock it, but ramekin doesn't check. Either way, substituted paths carry cache.nixos.org signatures (the image's `accept-flake-config = false` keeps a flake from adding its own substituter and key). With a lock, a compromised release has to land in nixpkgs or a pinned input, then survive a lock bump; without one, it only has to land. Trust shifts to nixpkgs maintainers, the cache.nixos.org key, and whoever bumps the harness's and project's locks. The bootstrap image also downloads a static nix from Hydra's latest build of nix's master branch, not a release, with no checksum, so it tracks whatever Hydra serves. Pinning a version and its sha256 in `assets/Dockerfile.nix`, bumped by Renovate, would bring it under the same review as the locks. A compromised tool runs with the agent's access, credentials included (R4). Tracking upstream through lock bumps is deliberate. Status: Open.

### R10: The agent escapes the container

The agent runs as root, but with Docker's default capabilities and seccomp profile, no Docker socket mounted by session assembly, and no privileged flags. Under Docker Desktop and Apple's runtime, an escape lands in a VM and still has to cross into macOS; on Linux, Docker shares the host kernel, so an escape reaches the host directly. Mitigated, resting on A3. The nix build container gets the same isolation, with no added capabilities: nix's build sandbox would need user namespaces, and R13's build users are the substitute rather than granting them. A project or user config that mounts the Docker socket gives this away, and R1 makes that possible for a repo author.

### R11: A host GitHub token leaks from a build

No build gets a host token: the bootstrap image build and the nix build phase run without one. (Image builds used to forward one for release-metadata lookups; that went with the base image.) If flake fetches hit GitHub rate limits, an `access-tokens` entry belongs in the build phase only, never the agent's container, and should be scoped to public reads.

### R12: The agent tampers with host agent config, its tools, or outbox metadata

Host agent config mounts read-only (A4), session mounts (workspace, agent state, prompt, outbox) are forced and can't be overridden by config, and each outbox's `.agent` sidecar sits next to the mounted directory rather than inside it. The harness flake mounts read-only into the build phase only, and the agent's container mounts the store, built profiles included, read-only and opens it as a read-only store. The agent can't edit its own instructions or tools, swap its prompt, or misattribute a report.

### R13: A project flake poisons the shared store

This is the highest-impact risk ramekin has, because every session goes through it. The build phase evaluates the project flake and realizes its devShell with `/nix` writable. Any derivation that builds rather than substitutes runs its builder there. Nix's build sandbox needs user namespaces, which Docker's default seccomp profile blocks, so builders run unsandboxed, and in single-user mode they run as root with network access. It needs no hijacked agent: the repo author's flake does this on the first launch in a cloned repo (R1), and a hijacked agent gets the same one launch after editing `flake.nix` (R2).

A root builder can rewrite anything under `/nix`, not only store paths:

- **Store paths**, including the `git`, `nix`, and `claude` every other repo's sessions run. Those sessions hold credentials (R4), so this is cross-repo persistence with credential access.
- **Profiles and stamps** under `/nix/var/ramekin`. Repointing another repo's profile changes what its next session enters.
- **Nix's fetcher and evaluation caches**, kept in the volume at `/nix/var/ramekin/cache` so relaunches don't refetch. A poisoned evaluation cache can hand another repo's build the wrong derivation.

`--rebuild` doesn't recover from this: the host skips the build container whenever its stamp copy matches and the volume exists, so a poisoned profile keeps being entered, and a rebuild trusts the poisoned store and caches. The recovery is to delete the volume (`docker volume rm ramekin-nix`, or its Apple `container` equivalent) and let the next launch rebuild from scratch.

The image already pins `accept-flake-config = false`, so a flake's `nixConfig` can't add a substituter and trusted key that serves a poisoned path under a legitimate store hash. The rest of the mitigation is a nix-daemon inside the build container with a `nixbld` build-users group: builders then run as unprivileged users who can write only their own outputs, while store paths, `/nix/var` (profiles, stamps, caches), and the database stay root-owned and written only by the daemon. That's per-container, so it stays runtime-neutral and needs no added capabilities. It isn't built yet.

### R14: Tracked files leak into the shared, readable store

Evaluating the project flake copies every git-tracked file into `/nix/store/<hash>-source`. Masks don't apply to that copy, so a masked tracked file (`.envrc`, a `secrets/` dir) is readable at its store path. Untracked files (`.env`, `target/`) are never copied. The store is shared, so the copy is readable from two places:

- **Another repo's agent session**, which mounts the whole store read-only.
- **Another repo's build phase.** A flake's builders read the store, run unsandboxed, and have network access, so a cloned repo's flake can collect every other repo's tracked source on its first launch and send it out, with no agent involved. R13's build users don't stop this, because store paths stay world-readable; only nix's build sandbox or a per-repo store would.

Deleting the project's source path after the build phase, when it isn't in the profile's closure (the common case, since devShells rarely reference `./`), would close most of it. Per-repo store volumes close it fully, at the cost of a store per repo. Until then, masks don't cover tracked files in a repo with a flake.

## Accepted risks

The following risks are accepted outright:

- The agent can delete or corrupt anything it can write: the workspace, writable mounts, caches, and agent state. Version control and backups are the recovery path.
- Sessions have no CPU, memory, or disk limits, so a runaway agent can exhaust host resources.
- Everything in the agent's context goes to the model provider.
- Workspace contents can leave over the network until R4's firewall exists, and partially after.

---

_Drafted with Claude Code (Claude Opus 5.5)._
