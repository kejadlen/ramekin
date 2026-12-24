# Nix redesign

Status: done (2026-12), apart from N1's build users. The harness flake
template is at `nix/harness/`, the placeholder project at
`nix/empty-project/`, and nix is the only toolchain, running the two-phase
session under Docker and Apple. See "What step 2 found" below. Assumes every repo
ramekin runs against carries a `flake.nix`, and that jj repos are colocated
(so nix sees a `.git`).

## Goals

1. **The repo declares its own environment** — the container's project
   toolchain is exactly the repo's `devShells.default`, with no second copy
   in a `.ramekin/Dockerfile`.
2. **Harness tools stay fresh without hand-maintained pins** — pi and
   claude-code move fast; today every `--rebuild` pulls latest, and the
   redesign shouldn't make that worse.
3. **One mechanism** — tools arrive one way, cache one way, and update one
   way, instead of apt + curl-the-latest-tag + npm + per-repo Dockerfiles.
4. **Keep the sandbox** — profiles, mounts, persistence policies, caches,
   the outbox, and the runtime seam are unaffected.

## Principles

Ramekin today does two jobs: **provisioning** (the base Dockerfile resolving
latest releases with curl and jq, aarch64 hardcoded, git built from source;
then a per-repo `FROM ramekin-agent` layer) and **sandboxing** (everything
else). Nix is good at the first and has nothing to say about the second, so
this redesign touches only provisioning.

It follows the three tiers from `../config-redesign.md`:

- **The binary** keeps the session model and the bootstrap image.
- **The host's existing files** hold content — now including the harness
  tool set, as a flake in dotfiles, next to the agent config it already
  mounts.
- **KDL** keeps the remainder, unchanged.

## Design

### Three layers

1. **Image: a bootstrap.** A static `nix` binary installed outside `/nix`,
   CA certs, the Claude managed settings, `IS_SANDBOX=1`, `RAMEKIN=1`.
   No git, no agents, no tools. It changes almost never, so per-project
   image builds and the GitHub-token BuildKit secret go away.
2. **Harness flake: the agent's tools, on the host.** A flake at
   `~/.config/ramekin/flake.nix` (symlinked from dotfiles), mounted
   read-only into the container like the rest of the host config. It
   layers the harness tools over the project's devShell.
3. **Project flake: the project's toolchain.** The repo's own `flake.nix`,
   riding the workspace mount.

### The harness flake

The harness takes the project as an input it never resolves for real —
ramekin overrides it per session — and builds a shell per agent. The
sketch below is the original; `nix/harness/flake.nix` is the current
version, which differs in two ways: each agent gets its own shell
(`devShells.<system>.<agent>`, plus a tools-only `default`), so a session
carries only the agent it runs; and the harness extends the project's
shell with `overrideAttrs` rather than `inputsFrom`, so the repo's env
vars, shellHook, and PATH order stay exactly as the repo wrote them, with
harness packages after its own. (`mkShell` puts `packages` ahead of
`inputsFrom`, so the sketch would have put the harness first.)

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    agents.url = "...";  # a daily-bumped packaging of pi + claude-code
    # Placeholder; ramekin overrides it with the workspace every session.
    project.url = "github:kejadlen/ramekin?dir=nix/empty-project";
  };

  outputs = { nixpkgs, agents, project, ... }:
    let
      forLinux = nixpkgs.lib.genAttrs [ "aarch64-linux" "x86_64-linux" ];
    in {
      devShells = forLinux (system:
        let pkgs = nixpkgs.legacyPackages.${system};
        in {
          default = pkgs.mkShell {
            inputsFrom = pkgs.lib.optional
              (project ? devShells.${system}.default)
              project.devShells.${system}.default;
            packages = [
              agents.packages.${system}.pi
              agents.packages.${system}.claude-code
            ] ++ (with pkgs; [
              git jujutsu ripgrep fd just jq difftastic zizmor bc
            ]);
          };
        });
    };
}
```

- **Git lives here, not in the image.** Nix fetches git repos with its
  built-in libgit2 (2.20+; confirm against the chosen static build), so the
  bootstrap doesn't need a `git` binary, and git's version moves with
  everything else in `flake.lock`.
- **The repo wins.** The harness only appends to the project's shell: a
  repo that pins its own node or git keeps it first on PATH, and nothing
  the repo sets is overridden.
- **Repos without a flake** just aren't overridden: the placeholder is an
  empty flake ramekin publishes at `nix/empty-project/` (`outputs = _: {}`),
  and the `optional` guard yields the harness tools alone. The same guard
  covers a flake that defines no linux devShell — `ramekin config` should
  say so rather than leave it silent.
- **ranger** isn't in nixpkgs (nixpkgs' `ranger` is the file manager). The
  template takes it from ranger's own flake, following the harness's
  nixpkgs. There's no binary cache for it, so the first build phase
  compiles it.
- Ramekin ships the template at `nix/harness/flake.nix`, to copy into
  dotfiles. A root `templates` output (`nix flake init -t`) would mean a
  root flake, which isn't worth it for one file.

### Session

Config resolution is unchanged. A session then runs in two phases against
a persistent `ramekin-nix` volume holding the store, shared across sessions
and repos, with the harness dir mounted read-only (target TBD, e.g.
`/root/.config/ramekin`):

1. **Build.** A short-lived container with `/nix` mounted **writable**, the
   workspace and harness mounted read-only, and nothing else: no agent, no
   passthrough env, no agent state, no outbox. It realizes the environment
   into a per-repo profile and exits:

   ```sh
   nix develop /root/.config/ramekin#<agent> \
     --override-input project /workspace/<slug> \
     --no-write-lock-file \
     --profile /nix/var/ramekin/<slug> \
     -c true
   ```

2. **Run.** The agent container as today, with `/nix` mounted
   **read-only**, entering the already-built profile:

   ```sh
   eval "$(nix print-dev-env /nix/var/ramekin/<slug>)"; exec pi …
   ```

   Entering a built profile needs no store writes and no evaluation.
   `nix develop <profile> -c pi …` works too, but it first tries to
   resolve `nixpkgs#bashInteractive`, which fails in the session and logs
   `error (ignored)` on every launch; `print-dev-env` prints the same rc
   script without that lookup.

   - The override is the **bare path**, not `path:`. Nix sees a git repo
     and copies only tracked files; `path:` would copy everything,
     including `target/` (which a cache shadows inside the workspace) and
     untracked junk.
   - `--no-write-lock-file` because the harness is read-only. The harness
     `flake.lock` is the host's; overriding `project` doesn't need to
     record anything.
   - `--profile` keeps the built environment as a per-repo GC root and
     warm cache. The build phase can skip itself when neither lock nor
     `flake.nix` changed since the profile was made, so a relaunch costs
     one container start.

Concurrent builds of the same repo serialize on nix's own store locks; the
profile swap is an atomic symlink, so a running session keeps the
environment it started with.

Caches (`cache { target }`) still matter — the host is darwin and the
container linux — but now only invalidate when the pinned toolchain
changes.

### Store integrity

Agents run as root in bypass-permissions mode and can be prompt-injected
(a web page, an issue, a dependency's README). A store they can write is a
store they can poison: overwrite `git` or `claude` once, and every later
session in every repo runs that binary, with that repo's workspace and
passthrough secrets in reach. That breaks the property that a session can
mostly only hurt its own repo. (Claude's shared, writable `~/.claude` is
already a smaller hole of the same kind.) More likely than malice is
accident: an agent running `nix-collect-garbage` to free space sees only
its own container's processes as roots, so it can delete paths another
running session is using.

The blast radius is ramekin sessions, not the host — the volume holds linux
binaries the Mac never executes — and recovery is deleting the volume.

The two-phase session above is the mitigation: the agent never holds a
writable store, the build container never holds an agent or secrets, and it
works identically under Docker and Apple with no sidecar. It does not stop
the project's *flake* from writing the store during the build phase — see
N1 under the threat model, which adds build users to close that. The cost is ad-hoc
`nix shell nixpkgs#foo`: a missing tool means editing `flake.nix` and
relaunching. Alternatives, if that cost bites:

- **Verify at start** — `nix store verify -r --sigs-needed 1` over the
  profile's closure checks substituted paths against cache.nixos.org
  signatures, which a root attacker can't forge. Locally built paths (the
  devShell itself, possibly pi) aren't signed, so this is detection, not
  prevention. Cheap enough to layer on top of any option.
- **nix-daemon sidecar** owning the volume, agents mounting the store
  read-only plus the daemon socket. Keeps `nix shell` working, and fits
  compose and the planned firewall sidecar — but not Apple's single
  `container run`.
- **Per-repo store volumes**, writable. Caps the blast radius at one repo,
  at the cost of duplicating every toolchain on disk.
- **Shared writable store**, no hardening. Simplest; accepts both risks.

### Freshness

Bumping is `nix flake update` on the host, in the harness dir. The change is
a `flake.lock` diff in dotfiles: reviewable, and the same on every machine.
The agents input should be a packaging that someone (a bot, ideally not us)
bumps daily, so pi and claude-code stay within a day of latest with no
hash maintenance. Everything else tracks nixpkgs-unstable.

The project's own `flake.lock` is the project's business; ramekin never
updates it.

### What changes elsewhere

- **Removed:** most of `assets/Dockerfile`, `.ramekin/Dockerfile` support,
  `Runtime::build`'s per-project builds and the `Build` struct, GitHub
  token forwarding, the hardcoded aarch64 downloads.
- **`--rebuild`** means "drop the cached dev profile for this repo."
- **`ramekin config`** reports the harness flake, whether the project has a
  linux devShell, and the dev profile's state, in place of Dockerfile
  status.
- **`ramekin gc`** (new) collects garbage in the store volume from a
  build-phase container, keeping the per-repo profiles. It should refuse
  while sessions are running, since their in-use paths are invisible to it.
  Agents can't GC at all.
- **`ramekin-prompt.md`:** missing *project* tools go in the repo's
  `flake.nix` (a workspace edit — a normal, reviewable diff, picked up on
  the next launch); `/nix` is read-only, so there's no `nix shell` for
  one-offs; problems with *harness* tools go to the outbox, like any other
  read-only shared config.
- **Networking:** sessions now reach cache.nixos.org (and the agents
  input's cache, if it has one) — an allowlist entry once the firewall
  sidecar exists.

## Threat model

How the design changes `../threat-model.md`. This delta was applied when
nix became the default (step 4); N1 and N2 are R13 and R14 there. A6 (the agent is not trusted) still drives
everything, and one new fact matters throughout: **a project's flake is
code, and the build phase runs it.** Both the repo author and a hijacked
agent (which is encouraged to edit `flake.nix`) can write it.

### New risks

**N1: A project flake poisons the shared store.** *(Addressable)* The
build phase evaluates the project flake and realizes its devShell with
`/nix` writable. Any derivation that builds rather than substitutes runs
its builder there. Nix's build sandbox needs user namespaces, which
Docker's default seccomp profile blocks, so builders run unsandboxed; in
single-user mode they run as root and can rewrite any store path —
including the `git` and `claude` every other repo's session runs. That
reopens the cross-repo persistence the two-phase session was meant to
close, one launch after an agent edits `flake.nix` (an R2-shaped loop).

Mitigation: run a nix-daemon *inside the build container* with a
`nixbld` build-users group. Builders then run as unprivileged users who
can write only their own outputs, while store paths stay root-owned and
read-only. This is per-container, so it stays runtime-neutral, and it
needs no added capabilities. Also pin `accept-flake-config = false` in the
image's `nix.conf`, so a flake's `nixConfig` can't add a substituter and
trusted key that serves a poisoned path under a legitimate store hash. The
R1 trust gate, if built, should hash `flake.nix` and `flake.lock` alongside
`.ramekin/config.kdl`.

**N2: Tracked files leak into a shared, readable store.** *(Addressable)*
Evaluating the project flake copies every git-tracked file into
`/nix/store/<hash>-source`. Masks don't apply to that copy, so a masked
tracked file (`.envrc`, a `secrets/` dir) is readable at its store path.
And the store is shared, so repo B's session can read repo A's source.
Untracked files (`.env`, `target/`) are never copied.

Mitigation: after the build phase, delete the project's source path when
it isn't in the profile's closure, which is the common case (devShells
rarely reference `./`). Per-repo store volumes close it fully, at the disk
cost noted under store integrity. Either way, the threat model should say
that masks don't cover tracked files once a flake is evaluated.

### Changes to existing risks

- **R2** gains `flake.nix` and `flake.lock` as loop files. Unlike
  `.ramekin/`, they can't be bound read-only, because editing them is how
  the agent adds tools. N1's build users are what contain the loop.
- **R3** gains `shellHook`: a host-side `nix develop` or direnv `use flake`
  runs whatever an agent put there, and host builds run on the darwin
  daemon with its relaxed sandbox. This is already true of any repo with
  a flake and direnv, but the design makes agent edits to `flake.nix`
  routine. Still Open; review before entering the shell on the host.
- **R4** gains allowlist entries for the firewall: cache.nixos.org, the
  agents input's cache, and GitHub for flake inputs. The build container
  has network access and the read-only workspace, but no credentials.
- **R5** gains the store as a cross-repo vector. The agent phase can't
  write it (read-only mount); N1 and N2 cover the build phase.
- **R7** is unchanged for the workspace. The store volume isn't host
  filesystem, and nix strips setuid bits from store paths anyway.
- **R8**'s build-context half disappears with `.ramekin/Dockerfile`. Its
  flake equivalent is N2.
- **R9** narrows. Every input is pinned by hash in a `flake.lock`, and
  substituted paths carry cache.nixos.org signatures, so a compromised
  release has to land in nixpkgs or the agents input and then survive a
  reviewed lock bump. Trust shifts to nixpkgs maintainers, the
  cache.nixos.org key, and whoever bumps the agents input. Still Open,
  since tracking upstream remains deliberate.
- **R10** is unchanged, and both phases get the same isolation. Don't
  grant extra capabilities to make nix's build sandbox work; N1's build
  users are the substitute.
- **R11** goes away: no image builds forward a GitHub token. If flake
  input fetches hit GitHub rate limits, an `access-tokens` entry belongs
  in the build phase only, never the agent phase.
- **R12** extends to the harness flake and its lock (read-only mount) and
  to the built profiles (read-only store in the agent phase).

## Alternatives considered

- **Ramekin's own flake ships the harness tools** (a pinned `agent-tools`
  set plus a `mkSessionShell` helper). Freshness then depends on bumping
  ramekin's lock, and the tool set isn't the user's to edit without a
  release. The harness-on-host version moves the same flake into dotfiles.
- **Agents outside nix**, npm-installed into a versioned prefix with an
  atomic `current` symlink, everything else via nix. Keeps today's "latest
  on rebuild" exactly, but leaves two mechanisms.
- **Staples from an unlocked nixpkgs** (`nix profile install
  github:NixOS/nixpkgs/nixpkgs-unstable#…` on rebuild). Fresh with no
  hashes, but unreproducible across machines.
- **DotSlash files on the host** for every tool, with git + dotslash in the
  image. Elegant and lazy, but each file pins a URL and hash, so most tools
  need a `ramekin tools update` generator, and pi (an npm package) doesn't
  fit at all.
- **Build a per-project image on the host** with
  `dockerTools.streamLayeredImage`. Needs a linux builder on the Mac and a
  reload on every lock change; in-container builds against the store
  volume need neither and behave the same under both runtimes.

## Sequencing

1. Write the harness flake (and `nix/empty-project/`), and check it covers
   everything `assets/Dockerfile` installs. No ramekin changes. *(Done.)*
2. Bootstrap image + store volume + the two-phase session (build container,
   then a read-only-store agent container), behind a KDL switch
   (`toolchain "nix"`), alongside the Dockerfile path. *(Done for Docker.
   Apple is written but untested on a Mac; N1's build users are still
   open.)*
3. Dev profile caching, `--rebuild` semantics, `ramekin config` reporting,
   `ramekin gc`, prompt update. *(Done.)*
4. Flip the default; warn when a `.ramekin/Dockerfile` is present.
   *(Done. `toolchain "dockerfile"` opts out. Ramekin's own repo runs on
   its root flake's `devShells.default`; its `.ramekin/Dockerfile` is
   ignored until step 5 deletes it.)*
5. Delete the Dockerfile path. Ramekin's own `.ramekin/Dockerfile` (rustup)
   is replaced by a `devShells.default` in this repo's flake. *(Done. The
   `toolchain` node is gone, and naming it is an error.)*

## What step 2 found

Tested end to end under Docker: `ramekin` built the bootstrap image, ran
the build phase against a repo with a flake, and started pi from the
built profile with `/nix` mounted read-only.

- **The image is alpine plus a static nix** from Hydra's latest
  `buildStatic.nix-cli` on master, fetched with `ADD` per architecture.
  Alpine supplies only `/bin/sh` and the CA bundle.
- **A read-only store needs two settings.** The agent container opens
  it as `local?read-only=true` (the `read-only-local-store` feature);
  without it nix tries to remount `/nix/store` writable and fails. That
  mode reads only the database file, so the image sets
  `use-sqlite-wal = false`, or the build phase's writes sit in a WAL the
  agent can't see.
- **Bash comes from the store.** Entering the profile needs a `bash`
  before the shell exists. The build phase links the devShell's
  `stdenv.shell` beside the profile (`<profile>-bash`, also a GC root),
  and the agent container puts it first on PATH.
- **An empty volume bootstraps fine** under Docker, since nix lives
  outside `/nix`.
- **The fetcher cache lives in the volume** (`XDG_CACHE_HOME` under
  `/nix/var/ramekin/cache` in the build phase), so locked inputs aren't
  downloaded again on every launch.
- **The build phase skips itself** when a stamp of what it reads (the
  build script, the agent, every harness file, the repo's tracked `*.nix`
  files and `flake.lock`) matches the one beside the profile. It still
  starts one container to check, which keeps a deleted volume from being
  trusted; a warm relaunch measured about 5 seconds including the image
  check. The stamp over-invalidates on purpose: any harness file,
  KDL included, forces a rebuild. Reporting a project flake with no linux
  devShell still needs an evaluation, so `ramekin config` doesn't yet.
- **The whole harness dir is copied into the store.** It isn't a git
  repo inside the container, so nix copies all of `~/.config/ramekin/`,
  KDL files included, into the shared store. Literal env values in KDL
  become readable from every session; passthrough env doesn't.
- **`ramekin gc`** drops each profile's older generations (each is a GC
  root until then), keeps the current one and its bash, and runs
  `nix store gc`. It refuses while any container, running or stopped,
  mounts the volume.
- **Apple volumes are per-VM disk images.** A named volume is an ext4
  image that each container's VM mounts as a block device, so two VMs
  writing it corrupt it, and a reader can see a stale or torn filesystem
  while another VM writes. Ramekin keeps one writer at a time: the host
  skips the build container when its stamp copy matches, so up-to-date
  sessions share the store read-only; a rebuild or `ramekin gc` refuses
  while anything else holds the volume; and no session starts while a
  build or gc does. Docker volumes are directories on one kernel, so
  Docker has none of these limits.
- **Not yet:** testing Apple on a Mac (volume auto-creation, read-only
  ext4 mounts in several VMs, `container list`'s JSON, libgit2's
  ownership check over virtiofs), and N1's build users (builds run
  unsandboxed as root in the build container).

## Open questions

- **Is losing `nix shell` tolerable?** The read-only store trades it away
  (see store integrity). If agents keep needing one-offs, the daemon
  sidecar is the upgrade under Docker.
- **Build users in the build container.** Does a per-container
  nix-daemon with `nixbld` users (N1) work in both runtimes without extra
  capabilities, and how much does it add to a cold build phase?
- **Apple containers and shared volumes.** Answered by design rather
  than locking: one writer at a time (see "What step 2 found"). If
  rebuilds that wait on other sessions get annoying, the alternatives are
  a per-session copy-on-write clone of the volume image or a store on a
  bind-mounted host directory, which APFS's case-insensitivity makes
  unattractive.
- **Bootstrapping an empty volume.** Works under Docker, with nix outside
  `/nix`. Apple auto-creates a named volume on first use; untested.
- **Packaging the agents.** nixpkgs has both: `pi-coding-agent` (1.6.0 on
  2026-11-23's unstable, built from `earendil-works/pi`, so it's the
  maintained package) and `claude-code` (2.1.330, two patch releases behind
  that day). The template uses those. `claude-code` is unfree, so
  cache.nixos.org doesn't carry it, and every machine builds it by
  downloading the release from `downloads.claude.ai`; that host goes on
  the firewall allowlist for the build phase. If nixpkgs lags too much,
  numtide's `llm-agents.nix` is the daily-bumped alternative (still
  unchecked).
- **New files in colocated jj repos.** Nix only sees git-tracked files; a
  file that's new in jj's working-copy commit may not be in git's index, so
  a `flake.nix` importing a just-added `.nix` file could fail to evaluate.
  Test how current jj handles the index.
- **Eval cost on large repos.** Copying tracked files into the store on
  every re-evaluation; the dev profile hides relaunches but not lock
  changes.
- **Harness mount target and config.** Fixed path, or a KDL node to point
  at a different harness dir per machine?
