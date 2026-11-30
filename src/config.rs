use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use kdl::{KdlDocument, KdlNode};
use miette::{Context, IntoDiagnostic, Result, bail, ensure, miette};

use crate::runtime::{Runtime, Toolchain};

/// Configuration scope, ordered from lowest to highest precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// Compiled into the binary: staples, host agent-config mounts, and the
    /// trivial profiles.
    Binary,
    /// The active profile's own env and mounts, overlaid by every file layer.
    Profile,
    /// The user layer: every `*.kdl` in `~/.config/ramekin/`, merged.
    User,
    /// Project-level `<workspace>/.ramekin/config.kdl`, committed.
    Project,
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Binary => write!(f, "binary"),
            Self::Profile => write!(f, "profile"),
            Self::User => write!(f, "user"),
            Self::Project => write!(f, "project"),
        }
    }
}

/// The coding agent a session runs, described as data: how to launch it
/// and where its host config lives. The binary ships `pi` and `claude`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub name: String,
    /// The binary the container runs.
    pub command: String,
    /// Flag that takes the path of the rendered ramekin prompt.
    pub prompt_flag: String,
    /// Host directory where this agent keeps its config (and, mixed in with
    /// it, runtime state that must not enter the container).
    pub host_config_dir: String,
    /// The agent's config dir inside the container.
    pub container_config_dir: String,
    /// The config-shaped entries of the host agent dir. Only these mount
    /// into the container (read-only); the rest is host runtime state —
    /// credentials, transcripts, caches. Skip-if-missing makes
    /// over-inclusion cheap.
    pub config_allowlist: Vec<String>,
    /// What of the agent's container config dir survives a session.
    pub state: StatePolicy,
    /// Files ramekin writes into each session and mounts read-only, such
    /// as settings that put the agent in unattended mode.
    pub session_files: Vec<SessionFile>,
}

/// How an agent's state persists across sessions. Every agent gets a
/// fresh, empty config dir per session, discarded on teardown, with an
/// allowlist bound on top. A write outside the allowlist vanishes, and the
/// teardown report logs it unless it's known junk, so a path that deserves
/// persistence gets noticed.
///
/// Entries name files, or dirs with a trailing `/`, relative to the agent's
/// container config dir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatePolicy {
    /// Paths that persist across every repo, under
    /// `$XDG_DATA_HOME/ramekin/agents/<name>/`. An absolute container path
    /// (state outside the config dir) lives beside that dir instead, named
    /// without its leading dot: `/root/.claude.json` → `agents/claude.json`.
    pub global: Vec<String>,
    /// Paths that persist per repo, under `$XDG_DATA_HOME/ramekin/repos/<slug>/`,
    /// with absolute container paths named as in `global`. A per-repo file
    /// missing from a new repo starts as a copy of the global one at the
    /// same name, if there is one.
    pub per_repo: Vec<String>,
    /// Paths the agent writes that are known caches and scratch: discarded
    /// like any other unlisted write, but not reported.
    pub junk: Vec<String>,
}

/// A file written into the session dir and mounted read-only at `target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFile {
    pub target: String,
    pub contents: String,
}

/// Claude's managed settings: bypass-permissions mode, without the
/// once-per-machine acceptance dialog. Managed settings is the highest tier,
/// so this overrides whatever's in the mounted host `~/.claude`. The
/// container is the sandbox, so prompting is redundant.
pub const CLAUDE_MANAGED_SETTINGS: &str = include_str!("../assets/claude-managed-settings.json");

/// Where Claude Code reads managed settings on Linux.
pub const CLAUDE_MANAGED_SETTINGS_TARGET: &str = "/etc/claude-code/managed-settings.json";

impl Agent {
    pub fn pi() -> Self {
        Self {
            name: "pi".into(),
            command: "pi".into(),
            // Pi's --append-system-prompt accepts a file path.
            prompt_flag: "--append-system-prompt".into(),
            host_config_dir: "~/.pi/agent".into(),
            container_config_dir: PI_AGENT_DIR.into(),
            config_allowlist: strings(&[
                "AGENTS.md",
                "settings.json",
                "models.json",
                "keybindings.json",
                "extensions",
                "skills",
                // Package clones named in settings.json; the host pi keeps them current.
                "git",
            ]),
            // Credentials, the model catalog cache, and DotSlash downloads
            // persist globally, and session history per repo. Kept to what
            // pi is known to write; anything else shows up in the teardown
            // report as a candidate.
            state: StatePolicy {
                global: strings(&["auth.json", "models-store.json", DOTSLASH_CACHE]),
                per_repo: strings(&["sessions/"]),
                junk: Vec::new(),
            },
            session_files: Vec::new(),
        }
    }

    pub fn claude() -> Self {
        Self {
            name: "claude".into(),
            command: "claude".into(),
            // Claude's --append-system-prompt takes a literal string, so it
            // needs the -file variant to read the file rather than append
            // the literal path.
            prompt_flag: "--append-system-prompt-file".into(),
            host_config_dir: "~/.claude".into(),
            container_config_dir: "/root/.claude".into(),
            config_allowlist: strings(&[
                "CLAUDE.md",
                "settings.json",
                "skills",
                "agents",
                "commands",
                "hooks",
            ]),
            // OAuth credentials, prompt history, installed plugins, and
            // DotSlash downloads persist globally. Transcripts persist per
            // repo, like pi's sessions, and so does `~/.claude.json`: it
            // carries user-scope `mcpServers`, which would otherwise let one
            // repo's session launch commands in every other repo's.
            state: StatePolicy {
                global: strings(&[
                    ".credentials.json",
                    "history.jsonl",
                    "plugins/",
                    DOTSLASH_CACHE,
                ]),
                per_repo: strings(&["projects/", "/root/.claude.json"]),
                junk: strings(&["statsig/", "todos/", "shell-snapshots/", "debug/"]),
            },
            session_files: vec![SessionFile {
                target: CLAUDE_MANAGED_SETTINGS_TARGET.into(),
                contents: CLAUDE_MANAGED_SETTINGS.into(),
            }],
        }
    }

    /// The agents compiled into the binary.
    pub fn builtins() -> Vec<Self> {
        vec![Self::pi(), Self::claude()]
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

impl fmt::Display for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name)
    }
}

/// A named bundle of agent + provider plumbing: env vars and extra mounts.
/// Profiles merge by name across layers, last writer takes the whole
/// definition; fine-grained tweaks go through the ordinary layered `env`.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub name: String,
    /// The name of the agent this profile runs, resolved against the known
    /// agents once every layer has loaded.
    pub agent: String,
    pub env: Vec<EnvVar>,
    pub mounts: Vec<Mount>,
    pub args: Vec<String>,
}

impl Profile {
    /// The trivial profiles shipped in the binary: bare agents with no
    /// provider plumbing, so ramekin runs with zero config. Everything
    /// richer is defined in KDL.
    fn builtin() -> Vec<Self> {
        Agent::builtins()
            .into_iter()
            .map(|agent| Self {
                name: agent.name.clone(),
                agent: agent.name,
                env: Vec::new(),
                mounts: Vec::new(),
                args: Vec::new(),
            })
            .collect()
    }
}

/// Source that hides a target: binds nothing readable over whatever the
/// image, the workspace, or a lower layer would have put there.
pub const MASK_SOURCE: &str = "/dev/null";

/// The profile selected in the binary when no layer or flag picks one.
const DEFAULT_PROFILE: &str = "pi";

/// A mount as written in config: unexpanded paths, optional target.
#[derive(Debug, PartialEq, Clone)]
pub struct Mount {
    pub source: String,
    pub target: Option<String>,
    pub writable: bool,
}

/// A mount with tilde-expanded paths ready for Docker.
#[derive(Debug, PartialEq, Clone)]
pub struct ResolvedMount {
    pub source: PathBuf,
    pub target: String,
    pub writable: bool,
}

impl ResolvedMount {
    /// A mount that hides its target instead of binding anything readable.
    /// Merging treats it like any other mount; only emission cares, because
    /// what a mask binds depends on whether it hides a file or a directory.
    pub fn is_mask(&self) -> bool {
        self.source == Path::new(MASK_SOURCE)
    }
}

/// A cache's name, checked to be a single path component.
///
/// The name is `join`ed onto this repo's `caches/` directory, so an unchecked
/// one would let config write outside it. Parsing is the only way to build
/// one, which keeps that guarantee structural rather than a convention the
/// call site has to know about.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone)]
pub struct CacheName(String);

impl CacheName {
    pub fn parse(name: &str) -> Result<Self> {
        ensure!(!name.is_empty(), "a cache name can't be empty");
        ensure!(
            !name.contains('/'),
            "cache `{name}`: a name is one directory under this repo's caches, \
             so it can't contain `/`"
        );
        ensure!(
            !name.starts_with('.'),
            "cache `{name}`: a name can't start with `.`, which would hide the \
             directory or escape the one above it"
        );
        Ok(Self(name.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CacheName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl AsRef<Path> for CacheName {
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

/// A per-repo cache: a writable directory ramekin creates and keeps across
/// sessions, mounted at `target` in the container.
///
/// Unlike a `mounts` entry, the host side isn't configurable — it's
/// `$XDG_DATA_HOME/ramekin/repos/<slug>/caches/<name>`, created eagerly like
/// the sessions and outbox dirs. That keeps caches per repo (build
/// directories can't be shared: tools lock them, and a differing toolchain
/// invalidates their contents) without a host path in config, and without a
/// missing-source error — the directory is created before it's mounted.
#[derive(Debug, PartialEq, Clone)]
pub struct Cache {
    /// Directory name on the host, under this repo's `caches/`.
    pub name: CacheName,
    /// Container path, already resolved: `~` is the container home and a
    /// relative path resolves against the workspace mount.
    pub target: String,
}

/// An environment variable for the container. `value: None` means the
/// variable passes through from the host environment at run time.
#[derive(Debug, PartialEq, Clone)]
pub struct EnvVar {
    pub name: String,
    pub value: Option<String>,
}

/// A single configuration layer.
#[derive(Debug)]
pub struct ConfigLayer {
    pub scope: Scope,
    /// `None` for the binary scope; the file (or directory, for the user
    /// layer) the config came from otherwise.
    pub path: Option<PathBuf>,
    pub mounts: Vec<ResolvedMount>,
    pub env: Vec<EnvVar>,
    pub caches: Vec<Cache>,
}

/// A value tagged with the config scope it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopedValue<T> {
    pub scope: Scope,
    pub value: T,
}

/// All configuration layers, ordered from lowest to highest precedence,
/// plus the resolved profile.
#[derive(Debug)]
pub struct ScopedConfig {
    pub layers: Vec<ConfigLayer>,
    /// Every known profile (builtin trivial ones plus KDL definitions),
    /// merged by name — later layers take the whole definition.
    pub profiles: BTreeMap<String, ScopedValue<Profile>>,
    /// Every known agent (the builtins plus user-layer definitions),
    /// merged by name like profiles.
    pub agents: BTreeMap<String, ScopedValue<Agent>>,
    /// The layer that selected the active profile, or `None` for `-p`.
    pub selected_by: Option<Scope>,
    /// The active profile.
    pub profile: Profile,
    /// The active profile's agent.
    pub agent: Agent,
    /// The container runtime, from the highest layer that names one.
    pub runtime: ScopedValue<Runtime>,
    /// Where the session's tools come from, from the highest layer that
    /// names one.
    pub toolchain: ScopedValue<Toolchain>,
}

impl ScopedConfig {
    pub fn agent(&self) -> &Agent {
        &self.agent
    }
}

impl ScopedConfig {
    /// Load all configuration layers for the given workspace.
    ///
    /// `workspace_target` is the container path of the workspace mount;
    /// relative mount targets resolve against it.
    ///
    /// Layers are returned in precedence order (lowest first):
    /// 1. Binary (staples, host agent-config mounts, trivial profiles)
    /// 2. Profile (the active profile's env and mounts)
    /// 3. User (every `*.kdl` in `~/.config/ramekin/`, merged as one layer)
    /// 4. Project (`<workspace>/.ramekin/config.kdl`)
    ///
    /// `cli_profile` is the `-p` selection, which beats any layer's.
    ///
    /// Returns an error if a config file can't be parsed, if two files
    /// within the user layer define the same key, if the selected profile
    /// isn't defined anywhere, or if a configured mount's source doesn't
    /// exist on the host (unless a higher layer overrides or masks the
    /// target).
    pub fn load(
        workspace: &Path,
        workspace_target: &str,
        cli_profile: Option<&str>,
    ) -> Result<Self> {
        // Resolve the user config home here rather than in `load_from` so
        // tests can inject an isolated directory and stay independent of
        // whatever `~/.config/ramekin/` holds on the developer's machine.
        let xdg = xdg::BaseDirectories::with_prefix("ramekin");
        Self::load_from(
            xdg.get_config_home().as_deref(),
            workspace,
            workspace_target,
            cli_profile,
        )
    }

    /// The layered load with the user config directory injected. `config_home`
    /// is where the user layer's `*.kdl` files live; `None`, or a path that
    /// isn't a directory, skips the user layer.
    fn load_from(
        config_home: Option<&Path>,
        workspace: &Path,
        workspace_target: &str,
        cli_profile: Option<&str>,
    ) -> Result<Self> {
        let mut builders = Vec::new();

        // User layer: every *.kdl in the config dir, sorted by name for
        // deterministic merging. Which files exist (and which are symlinks
        // into dotfiles) is a dotfiles decision, not a ramekin one.
        if let Some(config_dir) = config_home.filter(|d| d.is_dir()) {
            let mut files: Vec<PathBuf> = fs_err::read_dir(config_dir)
                .into_diagnostic()?
                .filter_map(|entry| entry.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|ext| ext == "kdl") && p.is_file())
                .collect();
            files.sort();
            if !files.is_empty() {
                let mut builder = LayerBuilder::new(Scope::User, Some(config_dir.to_path_buf()));
                for file in &files {
                    builder.add_file(file, workspace, workspace_target)?;
                }
                builders.push(builder);
            }
        }

        // Project layer
        let project_path = workspace.join(".ramekin/config.kdl");
        if project_path.exists() {
            let mut builder = LayerBuilder::new(Scope::Project, Some(project_path.clone()));
            builder.add_file(&project_path, workspace, workspace_target)?;
            builders.push(builder);
        }

        // Profiles merge by name across layers, last writer takes the whole
        // definition. Selection: highest layer wins, CLI beats all, binary
        // default when nothing selects.
        let mut profiles: BTreeMap<String, ScopedValue<Profile>> = Profile::builtin()
            .into_iter()
            .map(|p| {
                (
                    p.name.clone(),
                    ScopedValue {
                        scope: Scope::Binary,
                        value: p,
                    },
                )
            })
            .collect();
        // Where each profile was defined, for error attribution: profile
        // mounts resolve only once one is selected, far from the file it
        // came from.
        let mut profile_files: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut agents: BTreeMap<String, ScopedValue<Agent>> = Agent::builtins()
            .into_iter()
            .map(|agent| {
                (
                    agent.name.clone(),
                    ScopedValue {
                        scope: Scope::Binary,
                        value: agent,
                    },
                )
            })
            .collect();
        let mut selection = (DEFAULT_PROFILE.to_string(), Some(Scope::Binary));
        let mut runtime = ScopedValue {
            scope: Scope::Binary,
            value: Runtime::Docker,
        };
        let mut toolchain = ScopedValue {
            scope: Scope::Binary,
            value: Toolchain::Dockerfile,
        };
        for builder in &builders {
            if let Some(value) = builder.runtime {
                runtime = ScopedValue {
                    scope: builder.scope,
                    value,
                };
            }
            if let Some(value) = builder.toolchain {
                toolchain = ScopedValue {
                    scope: builder.scope,
                    value,
                };
            }
            for profile in &builder.profiles {
                profiles.insert(
                    profile.name.clone(),
                    ScopedValue {
                        scope: builder.scope,
                        value: profile.clone(),
                    },
                );
            }
            for agent in &builder.agents {
                agents.insert(
                    agent.name.clone(),
                    ScopedValue {
                        scope: builder.scope,
                        value: agent.clone(),
                    },
                );
            }
            for (name, file) in &builder.profile_files {
                profile_files.insert(name.clone(), file.clone());
            }
            if let Some(name) = &builder.selection {
                selection = (name.clone(), Some(builder.scope));
            }
        }
        if let Some(name) = cli_profile {
            selection = (name.to_string(), None);
        }
        let (selected_name, selected_by) = selection;

        let profile = profiles
            .get(&selected_name)
            .map(|sv| sv.value.clone())
            .ok_or_else(|| {
                let known = profiles.keys().cloned().collect::<Vec<_>>().join(", ");
                let by = selected_by.map_or("-p".to_string(), |s| s.to_string());
                miette!(
                    "profile `{selected_name}` (selected by {by}) is not defined; \
                     known profiles: {known}",
                )
            })?;
        let agent = agents
            .get(&profile.agent)
            .map(|sv| sv.value.clone())
            .ok_or_else(|| {
                let known = agents.keys().cloned().collect::<Vec<_>>().join(", ");
                let file = profile_files
                    .get(&profile.name)
                    .map_or(String::new(), |f| format!("{}: ", f.display()));
                miette!(
                    "{file}profile `{}` runs agent `{}`, which is not defined; \
                     known agents: {known}",
                    profile.name,
                    profile.agent,
                )
            })?;

        // The binary layer's agent-config mounts depend on the resolved
        // agent, so the layer is assembled only now.
        let mut layers = vec![ConfigLayer {
            scope: Scope::Binary,
            path: None,
            mounts: binary_mounts(&agent),
            env: Vec::new(),
            caches: Vec::new(),
        }];
        layers.push(ConfigLayer {
            scope: Scope::Profile,
            path: None,
            mounts: profile
                .mounts
                .iter()
                .map(|m| m.resolve(workspace, workspace_target))
                .collect(),
            env: profile.env.clone(),
            caches: Vec::new(),
        });
        layers.extend(builders.into_iter().map(LayerBuilder::build));

        let config = Self {
            layers,
            profiles,
            agents,
            selected_by,
            profile,
            agent,
            runtime,
            toolchain,
        };
        config.check_configured_mount_sources(&profile_files)?;
        Ok(config)
    }

    /// Return merged mounts from all layers, de-duplicated by container target.
    ///
    /// Higher-precedence layers override mounts with the same target,
    /// including a `/dev/null` mount, which binds nothing readable over the
    /// target and so hides whatever the image or the workspace has there. A
    /// project wanting a path a lower layer hid mounts it back, like any
    /// other override. Output order is lexicographic by target, which puts
    /// parent paths before any child path (`/root/.pi/agent` precedes
    /// `/root/.pi/agent/AGENTS.md`). Docker processes mount declarations in
    /// order; a parent declared after its child would shadow the child. The
    /// deterministic ordering also keeps repeat runs identical.
    pub fn merged_mounts(&self) -> Vec<ScopedValue<&ResolvedMount>> {
        let mut by_target: BTreeMap<&str, ScopedValue<&ResolvedMount>> = BTreeMap::new();
        for layer in &self.layers {
            for mount in &layer.mounts {
                by_target.insert(
                    mount.target.as_str(),
                    ScopedValue {
                        scope: layer.scope,
                        value: mount,
                    },
                );
            }
        }
        by_target.into_values().collect()
    }

    /// Error on configured mounts (profile and file layers) whose host
    /// source doesn't exist: a mount that silently failed to bind looks
    /// like a bug in the container, so a missing source is config the host
    /// can't honor. Only merged winners are checked — a higher layer's
    /// mount at the same target, including a `/dev/null` mask, supersedes
    /// the missing one, which makes masking the opt-out. Binary-layer
    /// mounts are exempt: staples and agent-config entries stay
    /// skip-if-missing.
    fn check_configured_mount_sources(
        &self,
        profile_files: &BTreeMap<String, PathBuf>,
    ) -> Result<()> {
        for sv in self.merged_mounts() {
            if sv.scope == Scope::Binary || sv.value.source.exists() {
                continue;
            }
            let origin = match sv.scope {
                Scope::Profile => format!(
                    "profile `{}` (defined in {})",
                    self.profile.name,
                    profile_files
                        .get(&self.profile.name)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "an unknown file".to_string()),
                ),
                scope => self
                    .layers
                    .iter()
                    .find(|l| l.scope == scope)
                    .and_then(|l| l.path.as_ref())
                    .map(|p| format!("{scope} layer ({})", p.display()))
                    .unwrap_or_else(|| format!("{scope} layer")),
            };
            bail!(
                "{origin}: mount source {} does not exist on the host; create it, or hide the \
                 target with a /dev/null mount",
                sv.value.source.display(),
            );
        }
        Ok(())
    }

    /// The host source a mask at `target` hides, when a layer declared one.
    ///
    /// Emission needs the shape of what a mask covers, which the merged
    /// output no longer carries: the mask won precedence, so the mount it
    /// overrode is gone from the result.
    pub fn overridden_source(&self, target: &str) -> Option<&Path> {
        self.layers
            .iter()
            .rev()
            .flat_map(|layer| layer.mounts.iter())
            .find(|mount| mount.target == target && !mount.is_mask())
            .map(|mount| mount.source.as_path())
    }

    /// Merge caches from all layers, de-duplicated by name, so a higher layer
    /// can retarget a cache a lower one declared. Two names pointing at the
    /// same container path is a config error rather than a silent
    /// last-writer-wins, since one of the two host directories would then
    /// hold artifacts nothing ever reads.
    pub fn merged_caches(&self) -> Result<Vec<ScopedValue<&Cache>>> {
        let mut by_name: BTreeMap<&str, ScopedValue<&Cache>> = BTreeMap::new();
        for layer in &self.layers {
            for cache in &layer.caches {
                by_name.insert(
                    cache.name.as_str(),
                    ScopedValue {
                        scope: layer.scope,
                        value: cache,
                    },
                );
            }
        }

        let mut by_target: BTreeMap<&str, &str> = BTreeMap::new();
        for sv in by_name.values() {
            if let Some(other) = by_target.insert(sv.value.target.as_str(), sv.value.name.as_str())
            {
                bail!(
                    "caches `{other}` and `{}` both mount at {}; give them separate paths \
                     or drop one",
                    sv.value.name,
                    sv.value.target,
                );
            }
        }

        Ok(by_name.into_values().collect())
    }

    /// Merge environment variables from all layers, de-duplicated by name.
    ///
    /// Higher-precedence layers override variables with the same name.
    /// Output order is lexicographic by name for reproducibility.
    pub fn merged_env(&self) -> Vec<ScopedValue<&EnvVar>> {
        let mut by_name: BTreeMap<&str, ScopedValue<&EnvVar>> = BTreeMap::new();
        for layer in &self.layers {
            for var in &layer.env {
                by_name.insert(
                    var.name.as_str(),
                    ScopedValue {
                        scope: layer.scope,
                        value: var,
                    },
                );
            }
        }
        by_name.into_values().collect()
    }
}

// ---------------------------------------------------------------------------
// Layer assembly
// ---------------------------------------------------------------------------

/// Accumulates parsed config into one layer, erroring on keys defined twice
/// within the layer — which matters for the user layer, where multiple files
/// merge and a silent last-writer-wins would depend on filename order.
struct LayerBuilder {
    scope: Scope,
    path: Option<PathBuf>,
    mounts: Vec<ResolvedMount>,
    mount_targets: BTreeSet<String>,
    env: Vec<EnvVar>,
    env_names: BTreeSet<String>,
    profiles: Vec<Profile>,
    profile_names: BTreeSet<String>,
    /// File each profile was defined in, for error attribution when the
    /// profile is selected and one of its mounts is missing on the host.
    profile_files: BTreeMap<String, PathBuf>,
    agents: Vec<Agent>,
    agent_names: BTreeSet<String>,
    caches: Vec<Cache>,
    cache_names: BTreeSet<CacheName>,
    selection: Option<String>,
    runtime: Option<Runtime>,
    toolchain: Option<Toolchain>,
}

impl LayerBuilder {
    fn new(scope: Scope, path: Option<PathBuf>) -> Self {
        Self {
            scope,
            path,
            mounts: Vec::new(),
            mount_targets: BTreeSet::new(),
            env: Vec::new(),
            env_names: BTreeSet::new(),
            profiles: Vec::new(),
            profile_names: BTreeSet::new(),
            profile_files: BTreeMap::new(),
            agents: Vec::new(),
            agent_names: BTreeSet::new(),
            caches: Vec::new(),
            cache_names: BTreeSet::new(),
            selection: None,
            runtime: None,
            toolchain: None,
        }
    }

    fn add_file(&mut self, file: &Path, workspace: &Path, workspace_target: &str) -> Result<()> {
        let raw = parse_file(file)?;
        self.add(raw, file, workspace, workspace_target)
    }

    fn add(
        &mut self,
        raw: RawConfig,
        file: &Path,
        workspace: &Path,
        workspace_target: &str,
    ) -> Result<()> {
        for mount in &raw.mounts {
            // Existence is checked after merging, so a higher layer's
            // override or mask can still rescue a missing source.
            let resolved = mount.resolve(workspace, workspace_target);
            ensure!(
                self.mount_targets.insert(resolved.target.clone()),
                "{}: mount target {} is defined twice in the {} layer",
                file.display(),
                resolved.target,
                self.scope,
            );
            self.mounts.push(resolved);
        }
        for var in raw.env {
            ensure!(
                self.env_names.insert(var.name.clone()),
                "{}: env variable {} is defined twice in the {} layer",
                file.display(),
                var.name,
                self.scope,
            );
            self.env.push(var);
        }
        for profile in raw.profiles {
            ensure!(
                self.profile_names.insert(profile.name.clone()),
                "{}: profile `{}` is defined twice in the {} layer",
                file.display(),
                profile.name,
                self.scope,
            );
            self.profile_files
                .insert(profile.name.clone(), file.to_path_buf());
            self.profiles.push(profile);
        }
        for agent in raw.agents {
            // An agent mounts host paths and decides what persists outside
            // the workspace, so a committed project config can't define one
            // (R1): cloning a repo must not reach into the host's home.
            ensure!(
                self.scope != Scope::Project,
                "{}: agent `{}` can only be defined in the user layer \
                 (~/.config/ramekin/), since an agent mounts host paths",
                file.display(),
                agent.name,
            );
            ensure!(
                self.agent_names.insert(agent.name.clone()),
                "{}: agent `{}` is defined twice in the {} layer",
                file.display(),
                agent.name,
                self.scope,
            );
            self.agents.push(agent);
        }
        for cache in raw.caches {
            ensure!(
                self.cache_names.insert(cache.name.clone()),
                "{}: cache `{}` is defined twice in the {} layer",
                file.display(),
                cache.name,
                self.scope,
            );
            self.caches.push(Cache {
                target: resolve_container_target(&cache.target, workspace_target),
                ..cache
            });
        }
        for name in raw.selections {
            ensure!(
                self.selection.is_none(),
                "{}: the {} layer selects a profile twice",
                file.display(),
                self.scope,
            );
            self.selection = Some(name);
        }
        for runtime in raw.runtimes {
            ensure!(
                self.runtime.is_none(),
                "{}: the {} layer selects a runtime twice",
                file.display(),
                self.scope,
            );
            self.runtime = Some(runtime);
        }
        for toolchain in raw.toolchains {
            ensure!(
                self.toolchain.is_none(),
                "{}: the {} layer selects a toolchain twice",
                file.display(),
                self.scope,
            );
            self.toolchain = Some(toolchain);
        }
        Ok(())
    }

    fn build(self) -> ConfigLayer {
        ConfigLayer {
            scope: self.scope,
            path: self.path,
            mounts: self.mounts,
            env: self.env,
            caches: self.caches,
        }
    }
}

// ---------------------------------------------------------------------------
// KDL parsing
// ---------------------------------------------------------------------------

/// The parsed contents of a single config file.
#[derive(Debug, Default, PartialEq)]
struct RawConfig {
    mounts: Vec<Mount>,
    env: Vec<EnvVar>,
    caches: Vec<Cache>,
    profiles: Vec<Profile>,
    agents: Vec<Agent>,
    selections: Vec<String>,
    runtimes: Vec<Runtime>,
    toolchains: Vec<Toolchain>,
}

fn parse_file(path: &Path) -> Result<RawConfig> {
    let content = fs_err::read_to_string(path)
        .into_diagnostic()
        .wrap_err("failed to read config file")?;
    parse_config(&content).wrap_err_with(|| format!("failed to parse {}", path.display()))
}

fn parse_config(content: &str) -> Result<RawConfig> {
    let doc: KdlDocument = content.parse().into_diagnostic()?;
    let mut raw = RawConfig::default();
    for node in doc.nodes() {
        match node.name().value() {
            "mounts" => raw.mounts.extend(parse_mounts(node)?),
            "env" => raw.env.extend(parse_env(node)?),
            "cache" => raw.caches.extend(parse_cache(node)?),
            "runtime" => {
                ensure!(
                    node.children().is_none(),
                    "`runtime` takes a value (runtime \"apple\"), not a block"
                );
                raw.runtimes.push(single_string_arg(node)?.parse()?);
            }
            "toolchain" => {
                ensure!(
                    node.children().is_none(),
                    "`toolchain` takes a value (toolchain \"nix\"), not a block"
                );
                raw.toolchains.push(single_string_arg(node)?.parse()?);
            }
            // `profile "name" { ... }` defines; `profile "name"` selects.
            "profile" => match parse_profile(node)? {
                ProfileNode::Definition(profile) => raw.profiles.push(*profile),
                ProfileNode::Selection(name) => raw.selections.push(name),
            },
            "agent" => raw.agents.push(parse_agent(node)?),
            other => {
                bail!("unknown config node `{other}`");
            }
        }
    }
    Ok(raw)
}

enum ProfileNode {
    Definition(Box<Profile>),
    Selection(String),
}

fn parse_profile(node: &KdlNode) -> Result<ProfileNode> {
    let name = match node.entries() {
        [entry] if entry.name().is_none() => entry
            .value()
            .as_string()
            .ok_or_else(|| miette!("`profile` takes a string name, got {}", entry.value()))?
            .to_string(),
        _ => {
            bail!("`profile` takes exactly one string name");
        }
    };

    let Some(children) = node.children() else {
        return Ok(ProfileNode::Selection(name));
    };

    let mut agent = None;
    let mut env = Vec::new();
    let mut mounts = Vec::new();
    let mut args = Vec::new();
    for child in children.nodes() {
        match child.name().value() {
            "agent" => agent = Some(single_string_arg(child)?),
            "env" => env.extend(parse_env(child)?),
            "mounts" => mounts.extend(parse_mounts(child)?),
            "args" => args.extend(parse_args(child)?),
            other => {
                bail!("unknown `profile` field `{other}`");
            }
        }
    }

    Ok(ProfileNode::Definition(Box::new(Profile {
        agent: agent.ok_or_else(|| {
            miette!("profile `{name}` is missing `agent` (such as `pi` or `claude`)")
        })?,
        name,
        env,
        mounts,
        args,
    })))
}

/// Parse an `agent "name" { ... }` definition:
///
/// ```kdl
/// agent "newagent" {
///     command "newagent"
///     prompt-flag "--system-prompt-file"
///     config "~/.newagent" target="/root/.newagent" {
///         "AGENTS.md"
///     }
///     state {
///         global "auth.json"
///         per-repo "sessions/"
///         junk "cache/"
///     }
/// }
/// ```
///
/// `command` defaults to the name, and `target` to the host dir with `~`
/// mapped to the container home. Session files stay builtin-only: they
/// exist for settings ramekin itself must force, like Claude's managed
/// settings.
fn parse_agent(node: &KdlNode) -> Result<Agent> {
    let name =
        single_string_arg(node).map_err(|_| miette!("`agent` takes exactly one string name"))?;
    ensure!(
        !name.is_empty() && !name.contains('/') && !name.starts_with('.'),
        "agent `{name}`: a name can't be empty, contain `/`, or start with `.`, \
         since it names the agent's state directory"
    );
    let Some(children) = node.children() else {
        bail!("agent `{name}` needs a definition block; select an agent through a profile");
    };

    let mut command = None;
    let mut prompt_flag = None;
    let mut config = None;
    let mut state = StatePolicy {
        global: Vec::new(),
        per_repo: Vec::new(),
        junk: Vec::new(),
    };
    for child in children.nodes() {
        match child.name().value() {
            "command" => command = Some(single_string_arg(child)?),
            "prompt-flag" => prompt_flag = Some(single_string_arg(child)?),
            "config" => config = Some(parse_agent_config(&name, child)?),
            "state" => state = parse_state(&name, child)?,
            other => {
                bail!("unknown `agent` field `{other}`");
            }
        }
    }

    let (host_config_dir, container_config_dir, config_allowlist) =
        config.ok_or_else(|| miette!("agent `{name}` is missing `config`"))?;
    Ok(Agent {
        command: command.unwrap_or_else(|| name.clone()),
        prompt_flag: prompt_flag
            .ok_or_else(|| miette!("agent `{name}` is missing `prompt-flag`"))?,
        host_config_dir,
        container_config_dir,
        config_allowlist,
        state,
        session_files: Vec::new(),
        name,
    })
}

/// Parse an agent's `config "<host dir>" target="<container dir>" { ... }`,
/// whose children name the allowlisted entries.
fn parse_agent_config(agent: &str, node: &KdlNode) -> Result<(String, String, Vec<String>)> {
    let mut host = None;
    let mut target = None;
    for entry in node.entries() {
        let value = entry.value().as_string().ok_or_else(|| {
            miette!(
                "agent `{agent}`: `config` takes string values, got {}",
                entry.value()
            )
        })?;
        match entry.name().map(|n| n.value()) {
            None if host.is_none() => host = Some(value.to_string()),
            Some("target") if target.is_none() => target = Some(value.to_string()),
            _ => {
                bail!("agent `{agent}`: `config` takes a host dir and an optional `target`");
            }
        }
    }
    let host = host.ok_or_else(|| miette!("agent `{agent}`: `config` needs a host dir"))?;
    let target = target.as_deref().unwrap_or(&host);
    ensure!(
        target.starts_with('/') || target == "~" || target.starts_with("~/"),
        "agent `{agent}`: the config `target` must be an absolute container path \
         (or start with `~`)"
    );
    let target = resolve_container_target(target, "");
    let allowlist = match node.children() {
        Some(children) => children
            .nodes()
            .iter()
            .map(|child| {
                ensure!(
                    child.entries().is_empty() && child.children().is_none(),
                    "agent `{agent}`: config entries are bare names"
                );
                let entry = child.name().value().to_string();
                check_relative_entry(agent, &entry)?;
                Ok(entry)
            })
            .collect::<Result<_>>()?,
        None => Vec::new(),
    };
    Ok((host, target, allowlist))
}

/// Parse an agent's `state` block: `global`, `per-repo`, and `junk` nodes,
/// each taking one or more paths.
fn parse_state(agent: &str, node: &KdlNode) -> Result<StatePolicy> {
    ensure!(
        node.entries().is_empty(),
        "agent `{agent}`: `state` takes a block, not values"
    );
    let mut state = StatePolicy {
        global: Vec::new(),
        per_repo: Vec::new(),
        junk: Vec::new(),
    };
    for child in node.children().map(KdlDocument::nodes).unwrap_or_default() {
        let list = match child.name().value() {
            "global" => &mut state.global,
            "per-repo" => &mut state.per_repo,
            "junk" => &mut state.junk,
            other => {
                bail!("agent `{agent}`: unknown `state` field `{other}`");
            }
        };
        ensure!(
            child.children().is_none() && !child.entries().is_empty(),
            "agent `{agent}`: `{}` takes inline paths",
            child.name().value()
        );
        for entry in child.entries() {
            ensure!(
                entry.name().is_none(),
                "agent `{agent}`: state paths are bare strings, not properties"
            );
            let path = entry.value().as_string().ok_or_else(|| {
                miette!(
                    "agent `{agent}`: state paths are strings, got {}",
                    entry.value()
                )
            })?;
            // Absolute paths name state outside the config dir, such as
            // `/root/.claude.json`.
            if !path.starts_with('/') {
                check_relative_entry(agent, path)?;
            }
            ensure!(
                !path.split('/').any(|part| part == ".."),
                "agent `{agent}`: state path `{path}` can't contain `..`"
            );
            list.push(path.to_string());
        }
    }
    Ok(state)
}

/// An entry under an agent's config dir must stay under it.
fn check_relative_entry(agent: &str, entry: &str) -> Result<()> {
    ensure!(
        !entry.is_empty() && !entry.starts_with('/') && !entry.split('/').any(|part| part == ".."),
        "agent `{agent}`: `{entry}` must be a path inside the agent's config dir"
    );
    Ok(())
}

/// Parse an `args` node: bare string entries passed verbatim to the agent
/// binary (`args "--provider" "amazon-bedrock"`). No properties, no block.
fn parse_args(node: &KdlNode) -> Result<Vec<String>> {
    ensure!(
        node.children().is_none(),
        "`args` takes inline string values (args \"--flag\" \"value\"), not a block"
    );
    node.entries()
        .iter()
        .map(|entry| {
            ensure!(
                entry.name().is_none(),
                "`args` takes bare string values, not properties"
            );

            entry
                .value()
                .as_string()
                .map(str::to_string)
                .ok_or_else(|| miette!("`args` takes string values, got {}", entry.value()))
        })
        .collect()
}

/// Parse a `mounts` block. Exactly one syntax, mirroring `env`: a block with
/// one child node per mount, whose name is the host source path, with
/// optional `target` and `writable` properties.
fn parse_mounts(node: &KdlNode) -> Result<Vec<Mount>> {
    ensure!(
        node.entries().is_empty(),
        "`mounts` takes a block (mounts {{ \"~/path\" }}), not inline values"
    );

    let Some(children) = node.children() else {
        return Ok(Vec::new());
    };
    children.nodes().iter().map(parse_mount).collect()
}

fn parse_mount(node: &KdlNode) -> Result<Mount> {
    let source = node.name().value().to_string();
    // Catch the retired one-block-per-mount form (`mounts { source "..." }`)
    // and point at the current shape instead of misparsing its field names
    // as source paths.
    if matches!(source.as_str(), "source" | "target" | "writable") {
        bail!(
            "`{source}` is not a mount source: each mount is one node, \
             e.g. mounts {{ \"~/path\" target=\"/container/path\" writable=#true }}"
        );
    }
    ensure!(
        node.children().is_none(),
        "mount \"{source}\" takes properties (target=\"...\", writable=#true), not a block"
    );

    let mut target = None;
    let mut writable = false;
    for entry in node.entries() {
        let Some(name) = entry.name() else {
            ensure!(
                entry.value().as_string() != Some("writable"),
                "mount \"{source}\": write writable=#true to allow writes"
            );
            bail!(
                "mount \"{source}\": unexpected argument {}; the container path \
                 goes in target=\"...\"",
                entry.value()
            );
        };
        match name.value() {
            "target" => match entry.value().as_string() {
                Some(s) => target = Some(s.to_string()),
                None => {
                    bail!(
                        "mount \"{source}\": `target` takes a string, got {}",
                        entry.value()
                    );
                }
            },
            "writable" => match entry.value().as_bool() {
                Some(b) => writable = b,
                None => {
                    bail!(
                        "mount \"{source}\": `writable` takes #true or #false, got {}",
                        entry.value()
                    );
                }
            },
            other => {
                bail!(
                    "mount \"{source}\": unknown property `{other}` (expected `target` or `writable`)"
                );
            }
        }
    }

    Ok(Mount {
        source,
        target,
        writable,
    })
}

/// Parse an `env` block. Exactly one syntax: a block with one child node per
/// variable, whose single argument is the value. A bare child (no argument)
/// passes the host's value through at run time.
fn parse_env(node: &KdlNode) -> Result<Vec<EnvVar>> {
    ensure!(
        node.entries().is_empty(),
        "`env` takes a block (env {{ NAME \"value\" }}), not inline values"
    );

    let Some(children) = node.children() else {
        return Ok(Vec::new());
    };
    children
        .nodes()
        .iter()
        .map(|child| {
            let value = optional_string_arg(child)?;
            Ok(EnvVar {
                name: child.name().value().to_string(),
                value,
            })
        })
        .collect()
}

/// Parse a `cache` block: one child node per cache, named by the host
/// directory it gets under this repo's `caches/`, with the container path as
/// its argument. A bare node takes the name as its path too, which for the
/// common case (a build directory the tool looks for in the workspace) is
/// the whole declaration: `cache { target }`.
fn parse_cache(node: &KdlNode) -> Result<Vec<Cache>> {
    ensure!(
        node.entries().is_empty(),
        "`cache` takes a block (cache {{ target }}), not inline values"
    );

    let Some(children) = node.children() else {
        return Ok(Vec::new());
    };
    children
        .nodes()
        .iter()
        .map(|child| {
            let name = CacheName::parse(child.name().value())?;
            Ok(Cache {
                target: optional_string_arg(child)?.unwrap_or_else(|| name.to_string()),
                name,
            })
        })
        .collect()
}

/// The node's single string argument, required.
fn single_string_arg(node: &KdlNode) -> Result<String> {
    optional_string_arg(node)?
        .ok_or_else(|| miette!("`{}` requires a string value", node.name().value()))
}

/// The node's single string argument, if present. Errors on properties,
/// extra arguments, or non-string values.
fn optional_string_arg(node: &KdlNode) -> Result<Option<String>> {
    let entries = node.entries();
    match entries {
        [] => Ok(None),
        [entry] if entry.name().is_none() => match entry.value().as_string() {
            Some(s) => Ok(Some(s.to_string())),
            None => {
                bail!(
                    "`{}` takes a string value, got {}",
                    node.name().value(),
                    entry.value()
                );
            }
        },
        _ => {
            bail!("`{}` takes at most one string value", node.name().value());
        }
    }
}

// ---------------------------------------------------------------------------
// Builtin mounts and target resolution
// ---------------------------------------------------------------------------

/// Staple mounts every machine gets: read-only, skipped when missing on the
/// host, overridable (or maskable) by any config layer. The bar for a staple
/// is "true on every machine".
const STAPLES: &[&str] = &["~/.config/git", "~/.config/jj"];

/// Pi's agent dir inside the container.
const PI_AGENT_DIR: &str = "/root/.pi/agent";

/// DotSlash's download cache: global for every built-in agent, so they
/// share one host copy at `agents/dotslash/`.
const DOTSLASH_CACHE: &str = "/root/.cache/dotslash/";

/// Mounts compiled into the binary: staples plus the host's agent config for
/// the active agent.
///
/// Sources are canonicalized because agent dirs and staples commonly symlink
/// into dotfiles, and bind sources need real paths. Missing entries are
/// skipped.
fn binary_mounts(agent: &Agent) -> Vec<ResolvedMount> {
    let staples = STAPLES
        .iter()
        .map(|source| ((*source).to_string(), resolve_container_target(source, "")));
    let agent_config = agent.config_allowlist.iter().map(move |entry| {
        (
            format!("{}/{entry}", agent.host_config_dir),
            format!("{}/{entry}", agent.container_config_dir),
        )
    });

    staples
        .chain(agent_config)
        .filter_map(|(source, target)| {
            let expanded = PathBuf::from(shellexpand::tilde(&source).as_ref());
            let canonical = expanded.canonicalize().ok()?;
            Some(ResolvedMount {
                source: canonical,
                target,
                writable: false,
            })
        })
        .collect()
}

impl Mount {
    /// Expand tildes and derive the host source and container target paths.
    ///
    /// A relative source resolves against the workspace directory, the way a
    /// relative target resolves against the workspace mount, so a committed
    /// project config can name a file in its own repo without a host path.
    ///
    /// Existence isn't checked here — a missing source is layer policy
    /// (file layers error on the merged winner, the binary layer skips).
    /// Files and devices (such as `/dev/null`) resolve like directories —
    /// Docker binds them all the same way.
    pub fn resolve(&self, workspace: &Path, workspace_target: &str) -> ResolvedMount {
        let expanded = PathBuf::from(shellexpand::tilde(&self.source).as_ref());
        let expanded = if expanded.is_relative() {
            workspace.join(expanded)
        } else {
            expanded
        };

        let target = match &self.target {
            Some(t) => resolve_container_target(t, workspace_target),
            None => resolve_container_target(&self.source, workspace_target),
        };

        ResolvedMount {
            source: expanded,
            target,
            writable: self.writable,
        }
    }
}

/// Home directory inside the agent container. The ramekin Dockerfile runs
/// everything as root, so `~` in container target paths maps here. If the
/// image ever switches to a non-root user, update this constant.
const CONTAINER_HOME: &str = "/root";

/// Resolve a configured target into an absolute container path.
///
/// A leading `~` expands to the container home directory. A relative path is
/// resolved against the workspace mount. Absolute paths pass through unchanged.
fn resolve_container_target(path: &str, workspace_target: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        format!("{CONTAINER_HOME}/{rest}")
    } else if path == "~" {
        CONTAINER_HOME.to_string()
    } else if path.starts_with('/') {
        path.to_string()
    } else {
        format!("{workspace_target}/{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS: &str = "/workspace/test-slug";
    /// Host workspace for tests that resolve mounts; only relative sources
    /// touch it, and those tests point it at a temp dir instead.
    const WS_HOST: &str = "/nonexistent-workspace";

    /// A ScopedConfig with the given layers and an inert trivial profile,
    /// for tests that only exercise merging.
    fn scoped(layers: Vec<ConfigLayer>) -> ScopedConfig {
        ScopedConfig {
            layers,
            profiles: BTreeMap::new(),
            agents: BTreeMap::new(),
            selected_by: Some(Scope::Binary),
            runtime: ScopedValue {
                scope: Scope::Binary,
                value: Runtime::Docker,
            },
            toolchain: ScopedValue {
                scope: Scope::Binary,
                value: Toolchain::Dockerfile,
            },
            profile: Profile {
                name: DEFAULT_PROFILE.into(),
                agent: "pi".into(),
                env: Vec::new(),
                mounts: Vec::new(),
                args: Vec::new(),
            },
            agent: Agent::pi(),
        }
    }

    #[test]
    fn parse_mounts_block() {
        let raw = parse_config(
            r#"
            mounts {
                "~/.config/git"
                "~/.local/share/ranger" writable=#true
                "~/Downloads" target="/root/downloads"
                "/x" writable=#false
            }
            "#,
        )
        .unwrap();
        assert_eq!(raw.mounts.len(), 4);
        assert_eq!(raw.mounts[0].source, "~/.config/git");
        assert!(!raw.mounts[0].writable);
        assert!(raw.mounts[1].writable);
        assert_eq!(raw.mounts[2].target, Some("/root/downloads".into()));
        assert!(!raw.mounts[2].writable);
        assert!(!raw.mounts[3].writable);
    }

    #[test]
    fn parse_env_block() {
        let raw = parse_config(
            r#"
            env {
                API_KEY "secret123"
                NODE_ENV "production"
                GITHUB_TOKEN
            }
            "#,
        )
        .unwrap();
        assert_eq!(raw.env.len(), 3);
        assert_eq!(raw.env[0].name, "API_KEY");
        assert_eq!(raw.env[0].value.as_deref(), Some("secret123"));
        // Bare variable: pass the host's value through at run time.
        assert_eq!(raw.env[2].name, "GITHUB_TOKEN");
        assert_eq!(raw.env[2].value, None);
    }

    #[test]
    fn env_flat_props_form_is_rejected() {
        // The old `env FOO="bar"` inline form is gone: one shape, no synonyms.
        let result = parse_config(r#"env FOO="bar""#);
        assert!(result.is_err());
    }

    #[test]
    fn unknown_node_is_rejected() {
        let result = parse_config(r#"pi { source "~/x" }"#);
        assert!(result.is_err());
    }

    #[test]
    fn unknown_mount_property_is_rejected() {
        let result = parse_config(r#"mounts { "/x" bogus="y" }"#);
        assert!(result.is_err());
    }

    #[test]
    fn mount_positional_argument_is_rejected() {
        // The target goes in a property, not a bare argument.
        let result = parse_config(r#"mounts { "/x" "/y" }"#);
        assert!(result.is_err());
    }

    #[test]
    fn mount_block_form_is_rejected() {
        // The old one-block-per-mount form is gone: one shape, no synonyms.
        let err = parse_config(r#"mounts { source "/x" target "/y" }"#).unwrap_err();
        assert!(err.to_string().contains("not a mount source"), "{err}");
    }

    #[test]
    fn mount_bare_writable_suggests_the_property() {
        let err = parse_config(r#"mounts { "/x" writable }"#).unwrap_err();
        assert!(err.to_string().contains("writable=#true"), "{err}");
    }

    #[test]
    fn invalid_syntax_is_rejected() {
        let result = parse_config("mounts { missing closing brace");
        assert!(result.is_err());
    }

    #[test]
    fn duplicate_env_within_layer_is_an_error() {
        let mut builder = LayerBuilder::new(Scope::User, None);
        let a = parse_config(r#"env { FOO "1" }"#).unwrap();
        let b = parse_config(r#"env { FOO "2" }"#).unwrap();
        builder
            .add(a, Path::new("a.kdl"), Path::new(WS_HOST), WS)
            .unwrap();
        let err = builder
            .add(b, Path::new("b.kdl"), Path::new(WS_HOST), WS)
            .unwrap_err();
        assert!(err.to_string().contains("FOO"), "{err}");
    }

    #[test]
    fn duplicate_mount_target_within_layer_is_an_error() {
        let mut builder = LayerBuilder::new(Scope::User, None);
        let a = parse_config(r#"mounts { "/tmp" target="/t" }"#).unwrap();
        let b = parse_config(r#"mounts { "/dev/null" target="/t" }"#).unwrap();
        builder
            .add(a, Path::new("a.kdl"), Path::new(WS_HOST), WS)
            .unwrap();
        let err = builder
            .add(b, Path::new("b.kdl"), Path::new(WS_HOST), WS)
            .unwrap_err();
        assert!(err.to_string().contains("/t"), "{err}");
    }

    #[test]
    fn missing_source_participates_in_duplicate_detection() {
        // A mount with a missing source still claims its target, so a second
        // mount at the same target is a duplicate however missing the first
        // source is.
        let mut builder = LayerBuilder::new(Scope::User, None);
        let a = parse_config(r#"mounts { "/nonexistent-a" target="/t" }"#).unwrap();
        let b = parse_config(r#"mounts { "/tmp" target="/t" }"#).unwrap();
        builder
            .add(a, Path::new("a.kdl"), Path::new(WS_HOST), WS)
            .unwrap();
        let err = builder
            .add(b, Path::new("b.kdl"), Path::new(WS_HOST), WS)
            .unwrap_err();
        assert!(err.to_string().contains("/t"), "{err}");
    }

    #[test]
    fn resolve_container_target_with_subpath() {
        assert_eq!(
            resolve_container_target("~/.config/git", WS),
            "/root/.config/git"
        );
    }

    #[test]
    fn resolve_container_target_bare() {
        assert_eq!(resolve_container_target("~", WS), "/root");
    }

    #[test]
    fn resolve_container_target_absolute_unchanged() {
        assert_eq!(resolve_container_target("/some/path", WS), "/some/path");
    }

    #[test]
    fn resolve_container_target_relative_uses_workspace() {
        assert_eq!(
            resolve_container_target(".envrc", WS),
            "/workspace/test-slug/.envrc"
        );
    }

    #[test]
    fn resolve_stays_total_for_a_nonexistent_source() {
        // Existence is layer policy, not path math: resolution returns the
        // paths either way.
        let mount = Mount {
            source: "/nonexistent/path/that/does/not/exist".into(),
            target: None,
            writable: false,
        };
        let resolved = mount.resolve(Path::new(WS_HOST), WS);
        assert_eq!(
            resolved.source,
            PathBuf::from("/nonexistent/path/that/does/not/exist")
        );
        assert_eq!(resolved.target, "/nonexistent/path/that/does/not/exist");
    }

    #[test]
    fn resolve_with_file_source_and_relative_target() {
        let mount = Mount {
            source: "/dev/null".into(),
            target: Some(".envrc".into()),
            writable: false,
        };
        let resolved = mount.resolve(Path::new(WS_HOST), WS);
        assert_eq!(resolved.source, PathBuf::from("/dev/null"));
        assert_eq!(resolved.target, "/workspace/test-slug/.envrc");
    }

    #[test]
    fn relative_source_resolves_against_the_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        fs_err::write(workspace.path().join(".envrc"), "export FOO=1").unwrap();
        let mount = Mount {
            source: ".envrc".into(),
            target: None,
            writable: false,
        };

        let resolved = mount.resolve(workspace.path(), WS);

        assert_eq!(resolved.source, workspace.path().join(".envrc"));
        assert_eq!(resolved.target, "/workspace/test-slug/.envrc");
    }

    #[test]
    fn resolve_expands_tilde_in_explicit_target() {
        let mount = Mount {
            source: "/tmp".into(),
            target: Some("~/downloads".into()),
            writable: true,
        };
        let resolved = mount.resolve(Path::new(WS_HOST), WS);
        assert_eq!(resolved.target, "/root/downloads");
    }

    #[test]
    fn resolve_derives_target_from_source_when_no_tilde() {
        let mount = Mount {
            source: "/tmp".into(),
            target: None,
            writable: true,
        };
        let resolved = mount.resolve(Path::new(WS_HOST), WS);
        assert_eq!(resolved.target, "/tmp");
    }

    #[test]
    fn parse_cache_block() {
        let raw = parse_config(
            r#"
            cache {
                target "/root/target"
                uv "~/.cache/uv"
            }
            "#,
        )
        .unwrap();
        assert_eq!(
            raw.caches,
            vec![
                Cache {
                    name: cache_name("target"),
                    target: "/root/target".into(),
                },
                Cache {
                    name: cache_name("uv"),
                    target: "~/.cache/uv".into(),
                },
            ]
        );
    }

    /// Cache targets resolve like mount targets, so a relative one lands in
    /// the workspace — shadowing the host's build dir with the container's.
    #[test]
    fn cache_target_resolves_against_the_workspace() {
        let raw = parse_config(r#"cache { target "target" }"#).unwrap();
        let mut builder = LayerBuilder::new(Scope::Project, None);
        builder
            .add(raw, Path::new("c.kdl"), Path::new(WS_HOST), WS)
            .unwrap();
        let layer = builder.build();
        assert_eq!(layer.caches[0].target, "/workspace/test-slug/target");
    }

    #[test]
    fn cache_name_cannot_escape_its_directory() {
        let err = parse_config(r#"cache { "../elsewhere" "/root/target" }"#).unwrap_err();
        assert!(err.to_string().contains("can't contain `/`"), "{err}");

        let err = parse_config(r#"cache { ".." "/root/target" }"#).unwrap_err();
        assert!(err.to_string().contains("can't start with `.`"), "{err}");
    }

    #[test]
    fn cache_name_cannot_be_empty() {
        let err = CacheName::parse("").unwrap_err();
        assert!(err.to_string().contains("can't be empty"), "{err}");
    }

    /// A bare node names a directory in the workspace, so `cache { target }`
    /// covers a build dir the tool already looks for there.
    #[test]
    fn bare_cache_takes_its_name_as_the_path() {
        let raw = parse_config(r#"cache { target }"#).unwrap();
        assert_eq!(
            raw.caches,
            vec![Cache {
                name: cache_name("target"),
                target: "target".into(),
            }]
        );

        let mut builder = LayerBuilder::new(Scope::Project, None);
        builder
            .add(raw, Path::new("c.kdl"), Path::new(WS_HOST), WS)
            .unwrap();
        assert_eq!(
            builder.build().caches[0].target,
            "/workspace/test-slug/target"
        );
    }

    #[test]
    fn merged_caches_deduplicates_by_name() {
        let cache = |name: &str, target: &str| Cache {
            name: cache_name(name),
            target: target.into(),
        };
        let user = ConfigLayer {
            caches: vec![cache("target", "/root/target"), cache("uv", "/root/uv")],
            ..layer(Scope::User, vec![])
        };
        let project = ConfigLayer {
            caches: vec![cache("target", "/root/elsewhere")],
            ..layer(Scope::Project, vec![])
        };
        let config = scoped(vec![user, project]);
        let merged = config.merged_caches().unwrap();
        assert_eq!(merged.len(), 2);
        let target = merged
            .iter()
            .find(|sv| sv.value.name.as_str() == "target")
            .unwrap();
        assert_eq!(target.value.target, "/root/elsewhere");
        assert_eq!(target.scope, Scope::Project);
    }

    #[test]
    fn two_caches_at_one_target_is_an_error() {
        let cache = |name: &str| Cache {
            name: cache_name(name),
            target: "/root/target".into(),
        };
        let user = ConfigLayer {
            caches: vec![cache("a"), cache("b")],
            ..layer(Scope::User, vec![])
        };
        let err = scoped(vec![user]).merged_caches().unwrap_err().to_string();
        assert!(err.contains("both mount at /root/target"), "{err}");
    }

    #[test]
    fn scope_display() {
        assert_eq!(Scope::Binary.to_string(), "binary");
        assert_eq!(Scope::User.to_string(), "user");
        assert_eq!(Scope::Project.to_string(), "project");
    }

    fn layer(scope: Scope, mounts: Vec<ResolvedMount>) -> ConfigLayer {
        ConfigLayer {
            scope,
            path: None,
            mounts,
            env: Vec::new(),
            caches: Vec::new(),
        }
    }

    fn cache_name(name: &str) -> CacheName {
        CacheName::parse(name).unwrap()
    }

    fn mount(source: &str, target: &str, writable: bool) -> ResolvedMount {
        ResolvedMount {
            source: PathBuf::from(source),
            target: target.into(),
            writable,
        }
    }

    #[test]
    fn merged_mounts_accumulates_across_layers() {
        let config = scoped(vec![
            layer(Scope::Binary, vec![mount("/a", "/a", false)]),
            layer(Scope::User, vec![mount("/b", "/b", true)]),
            layer(Scope::Project, vec![mount("/c", "/c", true)]),
        ]);
        let merged = config.merged_mounts();
        assert_eq!(merged.len(), 3);
        let a = merged.iter().find(|sv| sv.value.target == "/a").unwrap();
        assert_eq!(a.scope, Scope::Binary);
        let b = merged.iter().find(|sv| sv.value.target == "/b").unwrap();
        assert_eq!(b.scope, Scope::User);
        let c = merged.iter().find(|sv| sv.value.target == "/c").unwrap();
        assert_eq!(c.scope, Scope::Project);
    }

    #[test]
    fn merged_mounts_deduplicates_by_target() {
        let config = scoped(vec![
            layer(
                Scope::User,
                vec![
                    mount("/user/git", "/root/.config/git", false),
                    mount("/user/jj", "/root/.config/jj", false),
                ],
            ),
            layer(
                Scope::Project,
                // Override the user git mount with a different source
                vec![mount("/project/git", "/root/.config/git", true)],
            ),
        ]);
        let merged = config.merged_mounts();
        // /root/.config/git appears in both layers; project layer wins
        assert_eq!(merged.len(), 2);
        let jj = merged
            .iter()
            .find(|sv| sv.value.target == "/root/.config/jj")
            .unwrap();
        assert_eq!(jj.scope, Scope::User);
        let git = merged
            .iter()
            .find(|sv| sv.value.target == "/root/.config/git")
            .unwrap();
        assert_eq!(git.scope, Scope::Project);
        assert_eq!(git.value.source, PathBuf::from("/project/git"));
        assert!(git.value.writable);
    }

    #[test]
    fn merged_mounts_orders_parents_before_children() {
        let config = scoped(vec![
            layer(
                Scope::Binary,
                vec![mount("/host/agents-md", "/root/.pi/agent/AGENTS.md", false)],
            ),
            layer(
                Scope::User,
                vec![mount("/host/agent-dir", "/root/.pi/agent", true)],
            ),
        ]);
        let merged = config.merged_mounts();
        let targets: Vec<&str> = merged.iter().map(|sv| sv.value.target.as_str()).collect();
        assert_eq!(
            targets,
            vec!["/root/.pi/agent", "/root/.pi/agent/AGENTS.md"]
        );
    }

    #[test]
    fn dev_null_overrides_an_inherited_mount() {
        let config = scoped(vec![
            layer(
                Scope::Binary,
                vec![mount("/host/skills", "/root/.pi/agent/skills", false)],
            ),
            layer(
                Scope::Project,
                vec![mount("/dev/null", "/root/.pi/agent/skills", false)],
            ),
        ]);
        let merged = config.merged_mounts();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].value.source, PathBuf::from("/dev/null"));
        assert_eq!(merged[0].scope, Scope::Project);
    }

    #[test]
    fn a_higher_layer_mounts_back_what_a_lower_one_hid() {
        let config = scoped(vec![
            layer(
                Scope::User,
                vec![mount("/dev/null", "/workspace/test-slug/.envrc", false)],
            ),
            layer(
                Scope::Project,
                vec![mount(
                    "/host/workspace/.envrc",
                    "/workspace/test-slug/.envrc",
                    false,
                )],
            ),
        ]);
        let merged = config.merged_mounts();
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].value.source,
            PathBuf::from("/host/workspace/.envrc")
        );
    }

    #[test]
    fn dev_null_without_inherited_mount_stays_a_bind() {
        let config = scoped(vec![layer(
            Scope::Project,
            vec![mount("/dev/null", "/workspace/test-slug/.envrc", false)],
        )]);
        let merged = config.merged_mounts();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].value.source, PathBuf::from("/dev/null"));
    }

    #[test]
    fn stacked_masks_still_blank_the_file() {
        let config = scoped(vec![
            layer(
                Scope::User,
                vec![mount("/dev/null", "/workspace/test-slug/.envrc", false)],
            ),
            layer(
                Scope::Project,
                vec![mount("/dev/null", "/workspace/test-slug/.envrc", false)],
            ),
        ]);
        let merged = config.merged_mounts();
        assert_eq!(merged.len(), 1, "stacked masks must not cancel each other");
        assert_eq!(merged[0].value.source, PathBuf::from("/dev/null"));
    }

    #[test]
    fn mount_overriding_mask_survives() {
        let config = scoped(vec![
            layer(Scope::Binary, vec![mount("/host/skills", "/s", false)]),
            layer(Scope::User, vec![mount("/dev/null", "/s", false)]),
            layer(Scope::Project, vec![mount("/project/skills", "/s", false)]),
        ]);
        let merged = config.merged_mounts();
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].value.source, PathBuf::from("/project/skills"));
        assert_eq!(merged[0].scope, Scope::Project);
    }

    #[test]
    fn load_with_no_project_config() {
        // Use a workspace with no .ramekin/ config files
        let config = ScopedConfig::load_from(None, Path::new("/tmp"), WS, None).unwrap();
        // Binary layer is always first (lowest precedence)
        assert_eq!(config.layers.first().unwrap().scope, Scope::Binary);
        // No project layer
        assert!(!config.layers.iter().any(|l| l.scope == Scope::Project));
    }

    #[test]
    fn load_with_project_config() {
        let dir = tempfile::tempdir().unwrap();
        let ramekin_dir = dir.path().join(".ramekin");
        fs_err::create_dir_all(&ramekin_dir).unwrap();
        fs_err::write(
            ramekin_dir.join("config.kdl"),
            "mounts {\n\"/tmp\" target=\"/container/tmp\"\n}\nenv {\nFOO \"bar\"\n}\n",
        )
        .unwrap();

        let config = ScopedConfig::load_from(None, dir.path(), WS, None).unwrap();

        let project = config
            .layers
            .iter()
            .find(|l| l.scope == Scope::Project)
            .expect("project layer missing");
        assert_eq!(project.mounts.len(), 1);
        assert_eq!(project.mounts[0].target, "/container/tmp");
        assert_eq!(project.env.len(), 1);
        assert_eq!(project.env[0].name, "FOO");
    }

    #[test]
    fn missing_project_mount_source_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let ramekin_dir = dir.path().join(".ramekin");
        fs_err::create_dir_all(&ramekin_dir).unwrap();
        fs_err::write(
            ramekin_dir.join("config.kdl"),
            r#"mounts { "/nonexistent/path/xyz" target="/root/thing" }"#,
        )
        .unwrap();

        let err = ScopedConfig::load_from(None, dir.path(), WS, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("project layer"), "{err}");
        assert!(err.contains("config.kdl"), "{err}");
        assert!(err.contains("/nonexistent/path/xyz"), "{err}");
        assert!(err.contains("/dev/null"), "{err}");
    }

    #[test]
    fn missing_user_mount_source_is_an_error() {
        let config_home = tempfile::tempdir().unwrap();
        fs_err::write(
            config_home.path().join("config.kdl"),
            r#"mounts { "/nonexistent/path/xyz" target="/root/thing" }"#,
        )
        .unwrap();
        let workspace = tempfile::tempdir().unwrap();

        let err = ScopedConfig::load_from(Some(config_home.path()), workspace.path(), WS, None)
            .unwrap_err()
            .to_string();
        let home = config_home.path().display().to_string();
        assert!(err.contains("user layer"), "{err}");
        assert!(err.contains(&home), "{err}");
        assert!(err.contains("/nonexistent/path/xyz"), "{err}");
    }

    #[test]
    fn missing_profile_mount_source_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let ramekin_dir = dir.path().join(".ramekin");
        fs_err::create_dir_all(&ramekin_dir).unwrap();
        fs_err::write(
            ramekin_dir.join("config.kdl"),
            r#"
            profile "work" {
                agent "pi"
                mounts { "/nonexistent/path/xyz" target="/root/thing" }
            }
            profile "work"
            "#,
        )
        .unwrap();

        let err = ScopedConfig::load_from(None, dir.path(), WS, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("profile `work`"), "{err}");
        assert!(err.contains("config.kdl"), "{err}");
        assert!(err.contains("/nonexistent/path/xyz"), "{err}");
    }

    #[test]
    fn a_higher_layer_mask_opts_out_of_the_missing_source_error() {
        // The mask wins the target, so the missing source beneath it is moot.
        let config_home = tempfile::tempdir().unwrap();
        fs_err::write(
            config_home.path().join("config.kdl"),
            r#"mounts { "/nonexistent/path/xyz" target="/root/thing" }"#,
        )
        .unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let ramekin_dir = workspace.path().join(".ramekin");
        fs_err::create_dir_all(&ramekin_dir).unwrap();
        fs_err::write(
            ramekin_dir.join("config.kdl"),
            r#"mounts { "/dev/null" target="/root/thing" }"#,
        )
        .unwrap();

        let config =
            ScopedConfig::load_from(Some(config_home.path()), workspace.path(), WS, None).unwrap();
        let merged = config.merged_mounts();
        let winner = merged
            .iter()
            .find(|sv| sv.value.target == "/root/thing")
            .unwrap();
        assert!(winner.value.is_mask());
        assert_eq!(winner.scope, Scope::Project);
    }

    #[test]
    fn a_higher_layer_override_opts_out_of_the_missing_source_error() {
        let config_home = tempfile::tempdir().unwrap();
        fs_err::write(
            config_home.path().join("config.kdl"),
            r#"mounts { "/nonexistent/path/xyz" target="/root/thing" }"#,
        )
        .unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let ramekin_dir = workspace.path().join(".ramekin");
        fs_err::create_dir_all(&ramekin_dir).unwrap();
        fs_err::write(
            ramekin_dir.join("config.kdl"),
            r#"mounts { "/tmp" target="/root/thing" }"#,
        )
        .unwrap();

        let config =
            ScopedConfig::load_from(Some(config_home.path()), workspace.path(), WS, None).unwrap();
        let merged = config.merged_mounts();
        let winner = merged
            .iter()
            .find(|sv| sv.value.target == "/root/thing")
            .unwrap();
        assert_eq!(winner.value.source, PathBuf::from("/tmp"));
        assert_eq!(winner.scope, Scope::Project);
    }

    #[test]
    fn an_unselected_profile_with_a_missing_source_is_fine() {
        // Profile mounts resolve only when selected; a profile meant for
        // another machine doesn't constrain this one.
        let dir = tempfile::tempdir().unwrap();
        let ramekin_dir = dir.path().join(".ramekin");
        fs_err::create_dir_all(&ramekin_dir).unwrap();
        fs_err::write(
            ramekin_dir.join("config.kdl"),
            r#"
            profile "work" {
                agent "pi"
                mounts { "/nonexistent/path/xyz" target="/root/thing" }
            }
            "#,
        )
        .unwrap();

        let config = ScopedConfig::load_from(None, dir.path(), WS, None).unwrap();
        assert_eq!(config.profile.name, "pi");
    }

    #[test]
    fn user_layer_loads_from_injected_config_home() {
        // The user layer reads from the injected config home, not the
        // developer's real `~/.config/ramekin/`. A bare `profile` selection
        // there overrides the binary `pi` default.
        let config_home = tempfile::tempdir().unwrap();
        fs_err::write(
            config_home.path().join("config.kdl"),
            "profile \"claude\"\n",
        )
        .unwrap();
        let workspace = tempfile::tempdir().unwrap();

        let config =
            ScopedConfig::load_from(Some(config_home.path()), workspace.path(), WS, None).unwrap();

        assert_eq!(config.selected_by, Some(Scope::User));
        assert_eq!(config.agent(), &Agent::claude());
    }

    #[test]
    fn merged_env_deduplicates_by_name() {
        let user = ConfigLayer {
            scope: Scope::User,
            path: None,
            mounts: vec![],
            env: vec![
                EnvVar {
                    name: "FOO".into(),
                    value: Some("user".into()),
                },
                EnvVar {
                    name: "BAR".into(),
                    value: Some("user".into()),
                },
            ],
            caches: Vec::new(),
        };
        let project = ConfigLayer {
            scope: Scope::Project,
            path: None,
            mounts: vec![],
            env: vec![EnvVar {
                name: "FOO".into(),
                value: Some("project".into()),
            }],
            caches: Vec::new(),
        };
        let config = scoped(vec![user, project]);
        let merged = config.merged_env();
        assert_eq!(merged.len(), 2);
        let foo = merged.iter().find(|sv| sv.value.name == "FOO").unwrap();
        assert_eq!(foo.value.value.as_deref(), Some("project"));
        assert_eq!(foo.scope, Scope::Project);
        let bar = merged.iter().find(|sv| sv.value.name == "BAR").unwrap();
        assert_eq!(bar.scope, Scope::User);
    }

    #[test]
    fn parse_profile_definition() {
        let raw = parse_config(
            r#"
            profile "claude-bedrock" {
                agent "claude"
                env {
                    CLAUDE_CODE_USE_BEDROCK "1"
                    AWS_PROFILE
                }
                mounts { "~/.aws" }
            }
            "#,
        )
        .unwrap();
        assert!(raw.selections.is_empty());
        assert_eq!(raw.profiles.len(), 1);
        let p = &raw.profiles[0];
        assert_eq!(p.name, "claude-bedrock");
        assert_eq!(p.agent, "claude");
        assert_eq!(p.env.len(), 2);
        assert_eq!(p.env[1].name, "AWS_PROFILE");
        assert_eq!(p.env[1].value, None);
        assert_eq!(p.mounts.len(), 1);
        assert_eq!(p.mounts[0].source, "~/.aws");
    }

    #[test]
    fn parse_profile_with_args() {
        let raw = parse_config(
            r#"
            profile "pi-bedrock" {
                agent "pi"
                args "--provider" "amazon-bedrock"
            }
            "#,
        )
        .unwrap();
        let p = &raw.profiles[0];
        assert_eq!(p.args, vec!["--provider", "amazon-bedrock"]);
    }

    #[test]
    fn parse_profile_concatenates_multiple_args_nodes() {
        let raw = parse_config(
            r#"
            profile "x" {
                agent "pi"
                args "--provider" "amazon-bedrock"
                args "--model" "some-model"
            }
            "#,
        )
        .unwrap();
        assert_eq!(
            raw.profiles[0].args,
            vec!["--provider", "amazon-bedrock", "--model", "some-model"]
        );
    }

    #[test]
    fn parse_profile_rejects_non_string_args() {
        let result = parse_config("profile \"x\" {\n    agent \"pi\"\n    args 42\n}");
        assert!(result.is_err());
    }

    #[test]
    fn parse_profile_selection() {
        let raw = parse_config(r#"profile "pi-glm""#).unwrap();
        assert!(raw.profiles.is_empty());
        assert_eq!(raw.selections, vec!["pi-glm".to_string()]);
    }

    #[test]
    fn runtime_defaults_to_docker() {
        let dir = tempfile::tempdir().unwrap();
        let config = ScopedConfig::load_from(None, dir.path(), WS, None).unwrap();
        assert_eq!(config.runtime.value, Runtime::Docker);
        assert_eq!(config.runtime.scope, Scope::Binary);
    }

    #[test]
    fn project_runtime_beats_user_runtime() {
        let home = tempfile::tempdir().unwrap();
        fs_err::write(home.path().join("config.kdl"), "runtime \"apple\"\n").unwrap();
        let user_only = tempfile::tempdir().unwrap();
        let config =
            ScopedConfig::load_from(Some(home.path()), user_only.path(), WS, None).unwrap();
        assert_eq!(config.runtime.value, Runtime::Apple);
        assert_eq!(config.runtime.scope, Scope::User);

        let workspace = tempfile::tempdir().unwrap();
        fs_err::create_dir_all(workspace.path().join(".ramekin")).unwrap();
        fs_err::write(
            workspace.path().join(".ramekin/config.kdl"),
            "runtime \"docker\"\n",
        )
        .unwrap();
        let config =
            ScopedConfig::load_from(Some(home.path()), workspace.path(), WS, None).unwrap();
        assert_eq!(config.runtime.value, Runtime::Docker);
        assert_eq!(config.runtime.scope, Scope::Project);
    }

    #[test]
    fn runtime_named_twice_in_a_layer_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        fs_err::write(home.path().join("a.kdl"), "runtime \"apple\"\n").unwrap();
        fs_err::write(home.path().join("b.kdl"), "runtime \"docker\"\n").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let err =
            ScopedConfig::load_from(Some(home.path()), workspace.path(), WS, None).unwrap_err();
        assert!(err.to_string().contains("runtime twice"), "{err}");
    }

    #[test]
    fn toolchain_defaults_to_dockerfile_and_layers_like_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let config = ScopedConfig::load_from(None, dir.path(), WS, None).unwrap();
        assert_eq!(config.toolchain.value, Toolchain::Dockerfile);
        assert_eq!(config.toolchain.scope, Scope::Binary);

        let home = tempfile::tempdir().unwrap();
        fs_err::write(home.path().join("config.kdl"), "toolchain \"nix\"\n").unwrap();
        let config = ScopedConfig::load_from(Some(home.path()), dir.path(), WS, None).unwrap();
        assert_eq!(config.toolchain.value, Toolchain::Nix);
        assert_eq!(config.toolchain.scope, Scope::User);
    }

    #[test]
    fn malformed_toolchain_is_rejected() {
        assert!(parse_config(r#"toolchain "apt""#).is_err());
        assert!(parse_config("toolchain").is_err());
        assert!(parse_config(r#"toolchain "nix" { x }"#).is_err());
    }

    #[test]
    fn malformed_runtime_is_rejected() {
        assert!(parse_config(r#"runtime "podman""#).is_err());
        assert!(parse_config("runtime").is_err());
        assert!(parse_config(r#"runtime "apple" { x }"#).is_err());
    }

    #[test]
    fn profile_without_agent_is_rejected() {
        let result = parse_config(r#"profile "x" { env { FOO "1" } }"#);
        assert!(result.is_err());
    }

    #[test]
    fn profile_with_unknown_agent_is_rejected() {
        let workspace = tempfile::tempdir().unwrap();
        fs_err::create_dir_all(workspace.path().join(".ramekin")).unwrap();
        fs_err::write(
            workspace.path().join(".ramekin/config.kdl"),
            "profile \"x\" { agent \"glm\" }\nprofile \"x\"\n",
        )
        .unwrap();
        let err = ScopedConfig::load_from(None, workspace.path(), WS, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("agent `glm`"), "{msg}");
        assert!(msg.contains("known agents: claude, pi"), "{msg}");
    }

    const NEWAGENT: &str = r#"
        agent "newagent" {
            prompt-flag "--system-prompt-file"
            config "~/.newagent" {
                "AGENTS.md"
                "config.toml"
            }
            state {
                global "auth.json"
                per-repo "sessions/" "/root/.newagent.json"
                junk "cache/"
            }
        }
        profile "new" {
            agent "newagent"
        }
    "#;

    #[test]
    fn parse_agent_definition() {
        let raw = parse_config(NEWAGENT).unwrap();
        assert_eq!(
            raw.agents,
            vec![Agent {
                name: "newagent".into(),
                command: "newagent".into(),
                prompt_flag: "--system-prompt-file".into(),
                host_config_dir: "~/.newagent".into(),
                container_config_dir: "/root/.newagent".into(),
                config_allowlist: strings(&["AGENTS.md", "config.toml"]),
                state: StatePolicy {
                    global: strings(&["auth.json"]),
                    per_repo: strings(&["sessions/", "/root/.newagent.json"]),
                    junk: strings(&["cache/"]),
                },
                session_files: Vec::new(),
            }]
        );
    }

    #[test]
    fn parse_agent_with_explicit_command_and_target() {
        let raw = parse_config(
            r#"
            agent "x" {
                command "x-cli"
                prompt-flag "--prompt"
                config "/opt/x" target="~/.x"
            }
            "#,
        )
        .unwrap();
        let agent = &raw.agents[0];
        assert_eq!(agent.command, "x-cli");
        assert_eq!(agent.container_config_dir, "/root/.x");
        assert!(agent.config_allowlist.is_empty());
        assert!(agent.state.global.is_empty());
    }

    #[test]
    fn malformed_agents_are_rejected() {
        for kdl in [
            // Missing fields.
            r#"agent "x" { config "~/.x" }"#,
            r#"agent "x" { prompt-flag "--p" }"#,
            // A bare `agent` is a profile field, not a selection.
            r#"agent "x""#,
            // Names that escape the state dir.
            r#"agent "../x" { prompt-flag "--p"; config "~/.x" }"#,
            r#"agent ".x" { prompt-flag "--p"; config "~/.x" }"#,
            // A relative target has no workspace to resolve against.
            r#"agent "x" { prompt-flag "--p"; config "~/.x" target="x" }"#,
            // Entries that escape the config dir.
            r#"agent "x" { prompt-flag "--p"; config "~/.x" { "../y" } }"#,
            r#"agent "x" { prompt-flag "--p"; config "~/.x"; state { global "../y" } }"#,
            r#"agent "x" { prompt-flag "--p"; config "~/.x"; state { per-repo "/root/../y" } }"#,
            // Unknown fields.
            r#"agent "x" { prompt-flag "--p"; config "~/.x"; model "y" }"#,
            r#"agent "x" { prompt-flag "--p"; config "~/.x"; state { keep "y" } }"#,
        ] {
            assert!(parse_config(kdl).is_err(), "accepted: {kdl}");
        }
    }

    #[test]
    fn user_layer_agent_runs_through_a_profile() {
        let home = tempfile::tempdir().unwrap();
        fs_err::write(home.path().join("agents.kdl"), NEWAGENT).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let config =
            ScopedConfig::load_from(Some(home.path()), workspace.path(), WS, Some("new")).unwrap();
        assert_eq!(config.agent().name, "newagent");
        assert_eq!(config.agents.get("newagent").unwrap().scope, Scope::User);
        assert_eq!(config.agents.get("pi").unwrap().scope, Scope::Binary);
    }

    #[test]
    fn user_layer_can_redefine_a_builtin_agent() {
        let home = tempfile::tempdir().unwrap();
        fs_err::write(
            home.path().join("config.kdl"),
            r#"
            agent "pi" {
                prompt-flag "--append-system-prompt"
                config "~/.pi/agent" { "AGENTS.md" }
            }
            "#,
        )
        .unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let config =
            ScopedConfig::load_from(Some(home.path()), workspace.path(), WS, None).unwrap();
        // The builtin `pi` profile picks up the user's definition by name.
        assert_eq!(config.agent().config_allowlist, vec!["AGENTS.md"]);
        assert_eq!(config.agents.get("pi").unwrap().scope, Scope::User);
    }

    #[test]
    fn project_layer_cannot_define_an_agent() {
        let workspace = tempfile::tempdir().unwrap();
        fs_err::create_dir_all(workspace.path().join(".ramekin")).unwrap();
        fs_err::write(workspace.path().join(".ramekin/config.kdl"), NEWAGENT).unwrap();
        let err = ScopedConfig::load_from(None, workspace.path(), WS, None).unwrap_err();
        assert!(
            err.to_string()
                .contains("only be defined in the user layer"),
            "{err}"
        );
    }

    #[test]
    fn agent_defined_twice_in_the_user_layer_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        fs_err::write(home.path().join("a.kdl"), NEWAGENT).unwrap();
        fs_err::write(
            home.path().join("b.kdl"),
            r#"agent "newagent" { prompt-flag "--p"; config "~/.n" }"#,
        )
        .unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let err =
            ScopedConfig::load_from(Some(home.path()), workspace.path(), WS, None).unwrap_err();
        assert!(err.to_string().contains("defined twice"), "{err}");
    }

    #[test]
    fn builtin_trivial_profile_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let config = ScopedConfig::load_from(None, dir.path(), WS, None).unwrap();
        assert_eq!(config.profile.name, "pi");
        assert_eq!(config.selected_by, Some(Scope::Binary));
        assert_eq!(config.agent(), &Agent::pi());
    }

    #[test]
    fn project_selection_beats_binary_default() {
        let dir = tempfile::tempdir().unwrap();
        let ramekin_dir = dir.path().join(".ramekin");
        fs_err::create_dir_all(&ramekin_dir).unwrap();
        fs_err::write(ramekin_dir.join("config.kdl"), "profile \"claude\"\n").unwrap();

        let config = ScopedConfig::load_from(None, dir.path(), WS, None).unwrap();
        assert_eq!(config.profile.name, "claude");
        assert_eq!(config.selected_by, Some(Scope::Project));
        assert_eq!(config.agent(), &Agent::claude());
    }

    #[test]
    fn cli_selection_beats_layers() {
        let dir = tempfile::tempdir().unwrap();
        let ramekin_dir = dir.path().join(".ramekin");
        fs_err::create_dir_all(&ramekin_dir).unwrap();
        fs_err::write(ramekin_dir.join("config.kdl"), "profile \"claude\"\n").unwrap();

        let config = ScopedConfig::load_from(None, dir.path(), WS, Some("pi")).unwrap();
        assert_eq!(config.profile.name, "pi");
        // `-p` isn't a layer; selected_by is None.
        assert_eq!(config.selected_by, None);
        assert_eq!(config.agent(), &Agent::pi());
    }

    #[test]
    fn unknown_profile_selection_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = ScopedConfig::load_from(None, dir.path(), WS, Some("bogus")).unwrap_err();
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn profile_env_and_mounts_form_a_layer_below_project() {
        let dir = tempfile::tempdir().unwrap();
        let ramekin_dir = dir.path().join(".ramekin");
        fs_err::create_dir_all(&ramekin_dir).unwrap();
        fs_err::write(
            ramekin_dir.join("config.kdl"),
            r#"
            profile "pi-glm" {
                agent "pi"
                env {
                    ANTHROPIC_BASE_URL "https://open.bigmodel.cn/api/anthropic"
                    ZHIPU_API_KEY
                }
                mounts {
                    "/tmp" target="/root/extra"
                }
            }
            profile "pi-glm"
            env {
                ANTHROPIC_BASE_URL "https://elsewhere.example"
            }
            "#,
        )
        .unwrap();

        let config = ScopedConfig::load_from(None, dir.path(), WS, None).unwrap();
        assert_eq!(config.profile.name, "pi-glm");

        // Layered env overlays the profile's env per variable.
        let merged = config.merged_env();
        let base_url = merged
            .iter()
            .find(|sv| sv.value.name == "ANTHROPIC_BASE_URL")
            .unwrap();
        assert_eq!(base_url.scope, Scope::Project);
        assert_eq!(
            base_url.value.value.as_deref(),
            Some("https://elsewhere.example")
        );
        let key = merged
            .iter()
            .find(|sv| sv.value.name == "ZHIPU_API_KEY")
            .unwrap();
        assert_eq!(key.scope, Scope::Profile);
        assert_eq!(key.value.value, None);

        // Profile mounts join the merge at profile scope.
        let mounts = config.merged_mounts();
        let extra = mounts
            .iter()
            .find(|sv| sv.value.target == "/root/extra")
            .unwrap();
        assert_eq!(extra.scope, Scope::Profile);
    }

    #[test]
    fn later_layer_redefines_profile_wholesale() {
        let dir = tempfile::tempdir().unwrap();
        let ramekin_dir = dir.path().join(".ramekin");
        fs_err::create_dir_all(&ramekin_dir).unwrap();
        // Redefine the builtin trivial `pi` profile from the project layer.
        fs_err::write(
            ramekin_dir.join("config.kdl"),
            r#"
            profile "pi" {
                agent "claude"
            }
            "#,
        )
        .unwrap();

        let config = ScopedConfig::load_from(None, dir.path(), WS, None).unwrap();
        // The default selection still names `pi`, but the project layer's
        // definition wins wholesale: it now runs claude.
        assert_eq!(config.profile.name, "pi");
        assert_eq!(config.selected_by, Some(Scope::Binary));
        assert_eq!(config.agent(), &Agent::claude());
        assert_eq!(config.profiles.get("pi").unwrap().scope, Scope::Project);
    }

    #[test]
    fn agent_allowlists() {
        assert!(
            Agent::pi()
                .config_allowlist
                .iter()
                .any(|e| e == "AGENTS.md")
        );
        assert!(
            Agent::pi()
                .config_allowlist
                .iter()
                .any(|e| e == "settings.json")
        );
        assert!(
            Agent::pi()
                .config_allowlist
                .iter()
                .any(|e| e == "extensions")
        );
        assert!(
            Agent::claude()
                .config_allowlist
                .iter()
                .any(|e| e == "CLAUDE.md")
        );
        assert!(
            Agent::claude()
                .config_allowlist
                .iter()
                .any(|e| e == "hooks")
        );
        assert_eq!(Agent::claude().container_config_dir, "/root/.claude");
    }
}
