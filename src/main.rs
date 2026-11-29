mod config;
mod outbox;
mod runtime;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use miette::{Context, IntoDiagnostic, Result, bail, miette};
use tracing::{error, info, warn};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

const DOCKERFILE: &str = include_str!("../assets/Dockerfile");
const RAMEKIN_PROMPT: &str = include_str!("../assets/ramekin-prompt.md");
const NIX_DOCKERFILE: &str = include_str!("../assets/Dockerfile.nix");
const NIX_BUILD_SCRIPT: &str = include_str!("../assets/nix-build.sh");
const NIX_GC_SCRIPT: &str = include_str!("../assets/nix-gc.sh");

/// Tag of the nix bootstrap image: a static nix and CA certs.
const NIX_IMAGE: &str = "ramekin-nix";

/// The store volume, shared by every session and repo, mounted at `/nix`:
/// writable in the build phase, read-only in the agent's container.
const NIX_VOLUME: &str = "ramekin-nix";

/// Where the build phase keeps each repo's built profile, inside the store
/// volume.
const NIX_PROFILES: &str = "/nix/var/ramekin";

/// Where the host's harness flake dir mounts in the build phase.
const HARNESS_TARGET: &str = "/root/.config/ramekin";

/// The prompt's note on adding tools, per toolchain.
const PROMPT_TOOLS_DOCKERFILE: &str = "System packages installed with `apt-get` do not persist \
    across sessions — use a custom `.ramekin/Dockerfile` to add permanent dependencies.";
const PROMPT_TOOLS_NIX: &str = "Tools come from nix: the project's own `flake.nix` \
    (`devShells.default`) plus a harness the user maintains on the host. `/nix` is read-only, \
    so `nix shell`, `nix profile install`, and other store writes fail. Add a missing project \
    tool to the repo's `flake.nix`; it's picked up on the next launch. A problem with a tool \
    the project's flake doesn't provide belongs in the outbox.";

const VERSION: &str = env!("RAMEKIN_VERSION");

/// Tag of the base image. One image carries both agents — the generated
/// compose config picks the entrypoint per session — so concurrent sessions
/// of different agents build the same idempotent tag.
const BASE_IMAGE: &str = "ramekin-agent";

/// Container path of the rendered per-session system prompt.
const PROMPT_TARGET: &str = "/root/.ramekin/ramekin-prompt.md";

#[derive(Parser)]
#[command(about = "Run a coding agent (pi or Claude Code) in a containerized environment", version = VERSION)]
struct Cli {
    /// Workspace directory to mount (defaults to current directory)
    #[arg(global = true, default_value = ".")]
    workspace: PathBuf,

    /// Profile to run (a named agent + provider bundle)
    #[arg(short, long, global = true)]
    profile: Option<String>,

    #[command(subcommand)]
    command: Option<Cmd>,

    /// Extra arguments forwarded to the agent inside the container (after --)
    #[arg(last = true, global = true)]
    agent_args: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start a containerized agent session
    Run {
        /// Force a full image rebuild (ignores Docker layer cache), and under
        /// `toolchain "nix"` rebuild the dev profile too
        #[arg(long)]
        rebuild: bool,
    },
    /// Show resolved paths and mount configuration
    Config,
    /// Collect garbage in the nix store volume, keeping each repo's current
    /// dev profile (`toolchain "nix"`)
    Gc,
    /// Review config problems reported by agents
    Outbox {
        #[command(subcommand)]
        command: OutboxCmd,
    },
    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        shell: Shell,
    },
}

#[derive(Subcommand)]
enum OutboxCmd {
    /// List pending reports across all repos and sessions
    List,
    /// Print reports
    Show {
        /// A single report (`<slug>/<session>/<path>`) or session
        /// (`<slug>/<session>`); all reports when omitted
        entry: Option<String>,
    },
    /// Drop reports once they're dealt with
    Discard {
        /// A single report (`<slug>/<session>/<path>`) or a whole session
        /// (`<slug>/<session>`)
        entry: String,
    },
}

fn main() -> Result<()> {
    miette::set_panic_hook();
    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Cmd::Run { rebuild: false });

    // Completions doesn't need workspace resolution.
    if let Cmd::Completions { shell } = command {
        clap_complete::generate(
            shell,
            &mut Cli::command(),
            "ramekin",
            &mut std::io::stdout(),
        );
        return Ok(());
    }

    // Outbox review is host-global: it spans repos and needs no workspace,
    // profile, or agent resolution.
    if let Cmd::Outbox { command } = command {
        return run_outbox(command);
    }

    let ramekin = Ramekin::resolve(cli.workspace, cli.profile.as_deref())?;

    match command {
        Cmd::Run { rebuild } => ramekin.run(rebuild, &cli.agent_args),
        Cmd::Config => ramekin.config(),
        Cmd::Gc => ramekin.gc(),
        Cmd::Completions { .. } | Cmd::Outbox { .. } => unreachable!(),
    }
}

// ---------------------------------------------------------------------------
// Outbox commands
// ---------------------------------------------------------------------------

fn run_outbox(command: OutboxCmd) -> Result<()> {
    let data_home = xdg::BaseDirectories::with_prefix("ramekin")
        .get_data_home()
        .ok_or_else(|| miette!("could not determine XDG data home"))?;

    match command {
        OutboxCmd::List => {
            let reports = outbox::scan(&data_home)?;
            if reports.is_empty() {
                println!("no pending reports");
                return Ok(());
            }
            for r in reports {
                println!("{} ({})", r.entry(), agent_label(&r));
            }
        }
        OutboxCmd::Show { entry } => {
            let reports = match entry {
                Some(entry) => outbox::find(&data_home, &entry)?,
                None => outbox::scan(&data_home)?,
            };
            for r in reports {
                let body = fs_err::read_to_string(&r.file).into_diagnostic()?;
                println!("--- {} ({})\n{body}", r.entry(), agent_label(&r));
            }
        }
        OutboxCmd::Discard { entry } => {
            for report in outbox::find(&data_home, &entry)? {
                outbox::remove(&data_home, &report)?;
                println!("discarded {}", report.entry());
            }
        }
    }
    Ok(())
}

fn agent_label(report: &outbox::Report) -> &str {
    report.agent.as_deref().unwrap_or("unknown agent")
}

// ---------------------------------------------------------------------------
// AgentState
// ---------------------------------------------------------------------------

/// Host-side persistent state for the active agent, and how it mounts,
/// following the agent's `StatePolicy`.
struct AgentState {
    agent: config::Agent,
    /// `$XDG_DATA_HOME/ramekin/agents/<name>/`, holding globally kept state.
    state_dir: PathBuf,
    /// `$XDG_DATA_HOME/ramekin/repos/<slug>/`, holding per-repo kept dirs.
    repo_dir: PathBuf,
    /// `$XDG_DATA_HOME/ramekin/agents/`, where kept files from outside the
    /// config dir sit beside the state dir.
    agents_dir: PathBuf,
}

impl AgentState {
    fn for_agent(agent: &config::Agent, data_home: &Path, repo_slug: &str) -> Self {
        let agents_dir = data_home.join("agents");
        Self {
            agent: agent.clone(),
            state_dir: agents_dir.join(&agent.name),
            repo_dir: data_home.join(format!("repos/{repo_slug}")),
            agents_dir,
        }
    }

    /// Every persisted path, global then per repo.
    fn persisted(&self) -> Vec<Persisted> {
        let state = &self.agent.state;
        let global = state
            .global
            .iter()
            .map(|entry| self.locate(entry, &self.state_dir, &self.agents_dir, false));
        let per_repo = state
            .per_repo
            .iter()
            .map(|entry| self.locate(entry, &self.repo_dir, &self.repo_dir, true));
        global.chain(per_repo).collect()
    }

    /// Where an entry lives on the host: under `base` when it's relative to
    /// the config dir, or under `outside` when it's an absolute container
    /// path, named without its leading dot.
    fn locate(&self, entry: &str, base: &Path, outside: &Path, per_repo: bool) -> Persisted {
        let (name, dir) = split_dir(entry);
        let (host, target) = if name.starts_with('/') {
            (outside.join(outside_name(name)), name.to_string())
        } else {
            (
                base.join(name),
                format!("{}/{name}", self.agent.container_config_dir),
            )
        };
        Persisted {
            host,
            target,
            dir,
            per_repo,
        }
    }

    /// Where a per-repo file would have lived had it been global, so a new
    /// repo can start from it.
    fn global_seed(&self, entry: &str) -> PathBuf {
        let (name, _) = split_dir(entry);
        if name.starts_with('/') {
            self.agents_dir.join(outside_name(name))
        } else {
            self.state_dir.join(name)
        }
    }

    /// Materialize persistent host-side state. Idempotent.
    fn prepare(&self, xdg: &xdg::BaseDirectories) -> Result<()> {
        fs_err::create_dir_all(&self.state_dir).into_diagnostic()?;
        if self.agent.name == "pi" {
            migrate_legacy_pi_auth(xdg, &self.state_dir)?;
        }
        // A per-repo file that used to be global (Claude's `~/.claude.json`)
        // starts each new repo from the global copy, so identity and
        // onboarding carry over. The global copy is no longer mounted, so
        // sessions can't change what later repos start from.
        for entry in &self.agent.state.per_repo {
            let path = self.locate(entry, &self.repo_dir, &self.repo_dir, true);
            let seed = self.global_seed(entry);
            if !path.dir && !path.host.exists() && seed.is_file() {
                fs_err::create_dir_all(&self.repo_dir).into_diagnostic()?;
                info!(from = %seed.display(), to = %path.host.display(), "seeding per-repo state");
                fs_err::copy(&seed, &path.host).into_diagnostic()?;
            }
        }
        // Bind sources have to exist before the container starts.
        for path in self.persisted() {
            if path.dir {
                fs_err::create_dir_all(&path.host).into_diagnostic()?;
            } else {
                if let Some(parent) = path.host.parent() {
                    fs_err::create_dir_all(parent).into_diagnostic()?;
                }
                init_state_file(&path.host)?;
            }
        }
        Ok(())
    }

    /// Create the session-scoped files and dirs this agent's mounts need.
    fn prepare_session(&self, session_dir: &Path) -> Result<()> {
        fs_err::create_dir_all(session_dir.join("agent")).into_diagnostic()?;
        if !self.agent.session_files.is_empty() {
            fs_err::create_dir_all(session_dir.join("files")).into_diagnostic()?;
        }
        for (i, file) in self.agent.session_files.iter().enumerate() {
            fs_err::write(session_file_path(session_dir, i), &file.contents).into_diagnostic()?;
        }
        Ok(())
    }

    /// Agent-state mounts for one session: a fresh empty writable config
    /// dir, with the kept pieces bound on top. Read-only host-config mounts
    /// from the binary layer sit above these.
    fn mounts(&self, session_dir: &Path) -> Vec<config::ResolvedMount> {
        let rw = |source: PathBuf, target: String| config::ResolvedMount {
            source,
            target,
            writable: true,
        };
        let mut mounts = vec![rw(
            self.report_dir(session_dir),
            self.agent.container_config_dir.clone(),
        )];
        mounts.extend(self.persisted().into_iter().map(|p| rw(p.host, p.target)));
        // Session-mounted rather than baked into the image, so the image
        // carries nothing agent-specific.
        mounts.extend(
            self.agent
                .session_files
                .iter()
                .enumerate()
                .map(|(i, file)| config::ResolvedMount {
                    source: session_file_path(session_dir, i),
                    target: file.target.clone(),
                    writable: false,
                }),
        );
        mounts
    }

    /// The session-scoped config dir, whose writes the teardown report
    /// inspects before it's discarded.
    fn report_dir(&self, session_dir: &Path) -> PathBuf {
        session_dir.join("agent")
    }

    /// Labelled host paths for `ramekin config` output: the state dir, then
    /// anything persisted outside it.
    fn state_labels(&self) -> Vec<(String, PathBuf)> {
        let mut labels = vec![("state".to_string(), self.state_dir.clone())];
        labels.extend(
            self.persisted()
                .into_iter()
                .filter(|p| !p.host.starts_with(&self.state_dir))
                .map(|p| {
                    let label = if p.per_repo { "repo" } else { "global" };
                    (label.to_string(), p.host)
                }),
        );
        labels
    }
}

/// One persisted path: where it lives on the host and where it mounts.
struct Persisted {
    host: PathBuf,
    target: String,
    dir: bool,
    per_repo: bool,
}

/// Host name for a path outside the config dir: its file name without the
/// leading dot (`/root/.claude.json` → `claude.json`).
fn outside_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().trim_start_matches('.').to_string())
        .unwrap_or_default()
}

/// Split a state entry into its path and whether a trailing `/` marks it
/// as a dir.
fn split_dir(entry: &str) -> (&str, bool) {
    match entry.strip_suffix('/') {
        Some(name) => (name, true),
        None => (entry, false),
    }
}

/// Where the `index`th session file is written in the session dir.
fn session_file_path(session_dir: &Path, index: usize) -> PathBuf {
    session_dir.join(format!("files/{index}"))
}

/// Migrate pi auth from the pre-redesign location
/// (`~/.config/ramekin/agent/auth.json`) before the init in `prepare` would
/// claim the path with an empty file.
fn migrate_legacy_pi_auth(xdg: &xdg::BaseDirectories, state_dir: &Path) -> Result<()> {
    let auth_file = state_dir.join("auth.json");
    if !auth_file.exists()
        && let Some(old) = xdg
            .get_config_home()
            .map(|config_home| config_home.join("agent/auth.json"))
            .filter(|p| p.exists())
    {
        info!(from = %old.display(), to = %auth_file.display(), "migrating pi auth");
        fs_err::copy(&old, &auth_file).into_diagnostic()?;
    }
    Ok(())
}

/// Create a state file that has to exist before it can be bind-mounted.
/// JSON files start as `{}` so the agent can parse them; anything else
/// starts empty.
fn init_state_file(file: &Path) -> Result<()> {
    if file.extension().is_some_and(|ext| ext == "json") {
        init_json_file(file)
    } else {
        match fs_err::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(file)
        {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e).into_diagnostic(),
        }
    }
}

/// Create a file containing `{}\n` unless it already exists. `create_new`
/// is race-safe: two concurrent first runs can't clobber each other, and
/// losing the race is fine — the file exists.
fn init_json_file(file: &Path) -> Result<()> {
    match fs_err::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)
    {
        Ok(mut f) => f.write_all(b"{}\n").into_diagnostic()?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).into_diagnostic(),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Ramekin
// ---------------------------------------------------------------------------

struct Ramekin {
    workspace: PathBuf,
    /// Container path of the workspace mount: `/workspace/<slug>`. Per-repo
    /// so anything the agent keys by cwd (pi's session grouping, claude's
    /// `projects` map and transcripts) gets a distinct path per repo instead
    /// of every repo looking like the same `/workspace` project.
    workspace_target: String,
    repo_slug: String,
    xdg: xdg::BaseDirectories,
    data_home: PathBuf,
    cache_dir: PathBuf,
    custom_dockerfile: Option<PathBuf>,
    config: config::ScopedConfig,
    agent_state: AgentState,
}

impl Ramekin {
    /// Resolve all paths and load config layers. Side-effect free: nothing
    /// is created or written until `run` calls `prepare`, so `ramekin
    /// config` can inspect state without mutating it.
    fn resolve(workspace_arg: PathBuf, cli_profile: Option<&str>) -> Result<Self> {
        let workspace = workspace_arg
            .canonicalize()
            .into_diagnostic()
            .wrap_err_with(|| {
                format!("workspace path does not exist: {}", workspace_arg.display())
            })?;

        let xdg = xdg::BaseDirectories::with_prefix("ramekin");
        let data_home = xdg
            .get_data_home()
            .ok_or_else(|| miette!("could not determine XDG data home"))?;
        let cache_dir = xdg
            .get_cache_home()
            .ok_or_else(|| miette!("could not determine XDG cache home"))?;

        let repo_slug = repo_slug(&workspace);
        let workspace_target = format!("/workspace/{repo_slug}");

        let custom_dockerfile_path = workspace.join(".ramekin/Dockerfile");
        let custom_dockerfile = custom_dockerfile_path
            .is_file()
            .then_some(custom_dockerfile_path);

        let config = config::ScopedConfig::load(&workspace, &workspace_target, cli_profile)
            .wrap_err("failed to load ramekin configuration")?;

        let agent_state = AgentState::for_agent(config.agent(), &data_home, &repo_slug);

        Ok(Self {
            workspace,
            workspace_target,
            repo_slug,
            xdg,
            data_home,
            cache_dir,
            custom_dockerfile,
            config,
            agent_state,
        })
    }

    /// Host directory backing this repo's caches, one subdirectory per
    /// configured `cache`.
    fn repo_caches_dir(&self) -> PathBuf {
        self.data_home
            .join(format!("repos/{}/caches", self.repo_slug))
    }

    /// Mounts for the configured caches. Forced like the session mounts: the
    /// container path comes from config, the host path never does.
    fn cache_mounts(&self) -> Result<Vec<config::ResolvedMount>> {
        let base = self.repo_caches_dir();
        Ok(self
            .config
            .merged_caches()?
            .into_iter()
            .map(|sv| config::ResolvedMount {
                source: base.join(&sv.value.name),
                target: sv.value.target.clone(),
                writable: true,
            })
            .collect())
    }

    /// Session plumbing mounts shared by both agents: the rendered prompt,
    /// the outbox, and the workspace.
    fn session_mounts(&self, session_dir: &Path, outbox_dir: &Path) -> Vec<config::ResolvedMount> {
        let mut mounts = self.agent_state.mounts(session_dir);
        mounts.push(config::ResolvedMount {
            source: session_dir.join("ramekin-prompt.md"),
            target: PROMPT_TARGET.into(),
            writable: false,
        });
        mounts.push(config::ResolvedMount {
            source: outbox_dir.to_path_buf(),
            target: outbox::OUTBOX_TARGET.into(),
            writable: true,
        });
        mounts.push(config::ResolvedMount {
            source: self.workspace.clone(),
            target: self.workspace_target.clone(),
            writable: true,
        });
        mounts
    }

    /// Host path a mask at `target` hides, when ramekin can name one: a
    /// path inside the workspace maps back to the host repo, and anywhere
    /// else the mount a lower layer declared is what the mask covers.
    /// Neither exists for a path the image alone supplies.
    fn hidden_host_path(&self, target: &str) -> Option<PathBuf> {
        if let Some(rel) = target
            .strip_prefix(&self.workspace_target)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            return Some(self.workspace.join(rel));
        }
        self.config.overridden_source(target).map(Path::to_path_buf)
    }

    /// Merge config mounts with the forced ones (session plumbing and
    /// caches), ordered lexicographically by target so parents precede
    /// children.
    fn final_mounts<'a>(
        &'a self,
        forced: &'a [config::ResolvedMount],
    ) -> Vec<&'a config::ResolvedMount> {
        let mut by_target: BTreeMap<&str, &config::ResolvedMount> = self
            .config
            .merged_mounts()
            .into_iter()
            .map(|sv| (sv.value.target.as_str(), sv.value))
            .collect();
        for mount in forced {
            by_target.insert(mount.target.as_str(), mount);
        }
        by_target.into_values().collect()
    }

    /// Host source in display form: paths under ramekin's data or cache
    /// directory shorten to `…`, since the sections above name those roots.
    fn shorten_source(&self, path: &Path) -> String {
        for home in [&self.data_home, &self.cache_dir] {
            if let Ok(rest) = path.strip_prefix(home) {
                return format!("…/{}", rest.display());
            }
        }
        path.display().to_string()
    }

    /// Layer tag for the mount tree, e.g. `[binary]`, `[profile pi]`,
    /// `[project .ramekin/config.kdl]`. The user layer's home is fixed, so
    /// it carries no path; the project path is relative to the workspace.
    fn layer_tag(&self, scope: config::Scope) -> String {
        match scope {
            config::Scope::Binary => "[binary]".to_string(),
            config::Scope::Profile => format!("[profile {}]", self.config.profile.name),
            config::Scope::User => "[user]".to_string(),
            config::Scope::Project => self
                .config
                .layers
                .iter()
                .find(|l| l.scope == scope)
                .and_then(|l| l.path.as_ref())
                .and_then(|p| p.strip_prefix(&self.workspace).ok())
                .map(|p| format!("[project {}]", p.display()))
                .unwrap_or_else(|| "[project]".to_string()),
        }
    }

    fn config(&self) -> Result<()> {
        println!("Profile");
        let selected_by = self
            .config
            .selected_by
            .map_or("-p".to_string(), |scope| scope.to_string());
        println!(
            "  {} (agent {}, selected by {selected_by})",
            self.config.profile.name,
            self.config.agent(),
        );
        for (name, sv) in &self.config.profiles {
            let marker = if *name == self.config.profile.name {
                "*"
            } else {
                " "
            };
            println!("  {marker} {name} ({}, agent {})", sv.scope, sv.value.agent);
        }

        println!();
        println!("Agents");
        for (name, sv) in &self.config.agents {
            let marker = if *name == self.config.agent().name {
                "*"
            } else {
                " "
            };
            println!(
                "  {marker} {name} ({}, {} -> {})",
                sv.scope, sv.value.host_config_dir, sv.value.container_config_dir
            );
        }

        println!();
        println!("Runtime");
        println!(
            "  {} (selected by {})",
            self.config.runtime.value, self.config.runtime.scope
        );

        println!();
        println!("Toolchain");
        println!(
            "  {} (selected by {})",
            self.config.toolchain.value, self.config.toolchain.scope
        );
        if self.config.toolchain.value == runtime::Toolchain::Nix {
            self.print_nix_status();
        }

        println!();
        println!("Ramekin directories");
        for (label, path) in self.agent_state.state_labels() {
            println!("  {label:<8} {}", path.display());
        }
        println!("  cache    {}", self.cache_dir.display());
        let outbox_dir = self
            .data_home
            .join(format!("repos/{}/outbox", self.repo_slug));
        println!("  outbox   {}", outbox_dir.display());

        let merged_env = self.config.merged_env();

        let scope_label = |scope: config::Scope| -> String {
            if scope == config::Scope::Profile {
                return format!("profile ({})", self.config.profile.name);
            }
            self.config
                .layers
                .iter()
                .find(|l| l.scope == scope)
                .and_then(|l| l.path.as_ref())
                .map(|p| format!("{scope} ({})", p.display()))
                .unwrap_or_else(|| scope.to_string())
        };

        // Mounts: config layers, caches, and session plumbing as one tree
        // over the container filesystem, with later insertions winning a
        // shared target just as they do in `final_mounts`. Sources
        // materialize per run; the placeholders show where they land.
        let placeholder = self.cache_dir.join("sessions/<session>");
        let outbox_placeholder = outbox_dir.join("<session>");
        let mut rows: BTreeMap<String, MountRow> = BTreeMap::new();
        for sv in self.config.merged_mounts() {
            let hides = if sv.value.is_mask() {
                self.hidden_host_path(&sv.value.target)
                    .map(|path| path.display().to_string())
            } else {
                None
            };
            rows.insert(
                sv.value.target.clone(),
                MountRow {
                    source: self.shorten_source(&sv.value.source),
                    writable: sv.value.writable,
                    tag: self.layer_tag(sv.scope),
                    hides,
                },
            );
        }
        for mount in self.session_mounts(&placeholder, &outbox_placeholder) {
            rows.insert(
                mount.target.clone(),
                MountRow {
                    source: self.shorten_source(&mount.source),
                    writable: mount.writable,
                    tag: "[session]".to_string(),
                    hides: None,
                },
            );
        }
        // Insertion order mirrors `final_mounts`' forced list (session
        // mounts, then caches), so a cache retargeting a session path wins
        // here too.
        for sv in self.config.merged_caches()? {
            rows.insert(
                sv.value.target.clone(),
                MountRow {
                    source: self.shorten_source(&self.repo_caches_dir().join(&sv.value.name)),
                    writable: true,
                    tag: format!("[cache {}]", sv.scope),
                    hides: None,
                },
            );
        }
        println!();
        println!(
            "Mounts  {} read-only · {} masked · … = a ramekin data/cache dir",
            GLYPH_READ_ONLY, GLYPH_MASK
        );
        print!("{}", render_mount_tree(&rows));

        // Environment
        if !merged_env.is_empty() {
            println!();
            println!("Environment");
            let scopes: BTreeSet<_> = merged_env.iter().map(|sv| sv.scope).collect();
            for scope in scopes {
                println!("  {}", scope_label(scope));
                for sv in merged_env.iter().filter(|sv| sv.scope == scope) {
                    match &sv.value.value {
                        Some(value) => println!("    {}={value}", sv.value.name),
                        None => println!("    {} (passed through from host)", sv.value.name),
                    }
                }
            }
        }

        println!();
        println!("Dockerfile");
        match &self.custom_dockerfile {
            Some(path) => println!("  ✓ {} (FROM {BASE_IMAGE})", path.display()),
            None => {
                println!("  embedded ({BASE_IMAGE})");
                println!(
                    "  ✗ {} (not found)",
                    self.workspace.join(".ramekin/Dockerfile").display()
                );
            }
        }

        Ok(())
    }

    /// Build the base image, and the project image over it when the repo
    /// has a `.ramekin/Dockerfile`, returning the tag to run.
    fn build_dockerfile_image(&self, rebuild: bool) -> Result<String> {
        let runtime = self.config.runtime.value;
        // Write the embedded Dockerfile to the cache directory
        let base_dockerfile = self.cache_dir.join("Dockerfile");
        fs_err::write(&base_dockerfile, DOCKERFILE).into_diagnostic()?;

        // The base image fetches release metadata from the GitHub API at
        // build time. Pass a host token so the build doesn't get rate-limited.
        let gh_token = host_github_token();
        if gh_token.is_some() {
            info!("authenticated GitHub API for image build");
        }

        if rebuild {
            info!("rebuilding base image (no cache)");
        } else {
            info!("building base image");
        }
        runtime.build(&runtime::Build {
            tag: BASE_IMAGE,
            dockerfile: &base_dockerfile,
            context: &self.cache_dir,
            no_cache: rebuild,
            pull: rebuild,
            github_token: gh_token.as_deref(),
        })?;

        // Rebuilt every run rather than only when missing, so a changed
        // Dockerfile never serves a stale layer; layer caching keeps it cheap.
        let image = match &self.custom_dockerfile {
            Some(custom) => {
                info!("building project image from .ramekin/Dockerfile");
                let image = project_image_name(&self.repo_slug);
                runtime.build(&runtime::Build {
                    tag: &image,
                    dockerfile: custom,
                    context: &self.workspace,
                    no_cache: rebuild,
                    pull: false,
                    github_token: None,
                })?;
                image
            }
            None => BASE_IMAGE.to_string(),
        };

        Ok(image)
    }

    /// The nix build phase: build the bootstrap image, then realize the
    /// harness shell for this session's agent into this repo's profile, in
    /// a container that holds the store writable and nothing else of the
    /// session's. Returns the profile's container path.
    fn build_nix_env(&self, rebuild: bool, session_id: &str) -> Result<String> {
        let runtime = self.config.runtime.value;
        let harness = self
            .xdg
            .get_config_home()
            .ok_or_else(|| miette!("could not determine XDG config home"))?;
        if !harness.join("flake.nix").is_file() {
            bail!(
                "toolchain \"nix\" (the default) needs a harness flake at {}; \
                 start from nix/harness/flake.nix in the ramekin repo, or set \
                 toolchain \"dockerfile\" in config.kdl to use the base image",
                harness.join("flake.nix").display()
            );
        }
        if self.custom_dockerfile.is_some() {
            warn!(
                "ignoring .ramekin/Dockerfile: toolchain \"nix\" takes tools from flakes; \
                 move them to the repo's flake.nix, or set toolchain \"dockerfile\" in \
                 .ramekin/config.kdl"
            );
        }

        self.build_nix_image(rebuild)?;

        let profile = format!("{NIX_PROFILES}/{}", self.repo_slug);
        let stamp = self.nix_stamp(&harness)?;

        // Under Apple each container is a VM with its own mount of the
        // volume's ext4 image, so the store must not change under a
        // reader: no session starts during a build or gc, and no build
        // starts while anything else has the volume.
        let exclusive = !runtime.shares_volumes_live();
        let users = if exclusive {
            runtime.volume_users(NIX_VOLUME)?
        } else {
            Vec::new()
        };
        if let Some(writer) = users
            .iter()
            .find(|name| name.ends_with("-build") || name.ends_with("-gc"))
        {
            bail!("{writer} is writing the nix store; relaunch once it finishes");
        }

        // The stamp check also runs in the build container, which is the
        // one to trust; skipping the container on the host saves a VM
        // start, and is what lets Apple sessions share the store.
        let built = fs_err::read_to_string(self.nix_stamp_path()).ok();
        if !rebuild
            && built.as_deref() == Some(stamp.as_str())
            && runtime.volume_exists(NIX_VOLUME)?
        {
            info!(%profile, "nix environment is up to date");
            return Ok(profile);
        }
        if !users.is_empty() {
            bail!(
                "the nix environment needs a rebuild, but {} {} using the store; \
                 under the apple runtime a rebuild needs it to itself, so stop \
                 them first",
                users.join(", "),
                if users.len() == 1 { "is" } else { "are" },
            );
        }

        let command = nix_build_command(
            &profile,
            self.workspace
                .join("flake.nix")
                .is_file()
                .then_some(self.workspace_target.as_str()),
        );
        info!(%profile, "building the nix environment");
        runtime.run_oneshot(&runtime::Oneshot {
            name: &format!("ramekin-{session_id}-build"),
            image: NIX_IMAGE,
            entrypoint: "sh",
            command: &command,
            binds: &[
                config::ResolvedMount {
                    source: self.workspace.clone(),
                    target: self.workspace_target.clone(),
                    writable: false,
                },
                config::ResolvedMount {
                    source: harness.canonicalize().into_diagnostic()?,
                    target: HARNESS_TARGET.to_string(),
                    writable: false,
                },
            ],
            volumes: &[runtime::Volume {
                name: NIX_VOLUME,
                target: "/nix",
                read_only: false,
            }],
            env: &[
                config::EnvVar {
                    name: "RAMEKIN_AGENT".to_string(),
                    value: Some(self.config.agent().name.clone()),
                },
                // nix's fetcher cache (tarball and git checkouts) lives with
                // the store, so a relaunch doesn't download inputs again.
                config::EnvVar {
                    name: "XDG_CACHE_HOME".to_string(),
                    value: Some(format!("{NIX_PROFILES}/cache")),
                },
                config::EnvVar {
                    name: "RAMEKIN_STAMP".to_string(),
                    value: Some(stamp.clone()),
                },
                config::EnvVar {
                    name: "RAMEKIN_REBUILD".to_string(),
                    value: Some(if rebuild { "1" } else { "" }.to_string()),
                },
            ],
        })?;
        // A host copy, so `ramekin config` can say whether the next launch
        // rebuilds. The volume's copy is the one the build phase trusts.
        let host_stamp = self.nix_stamp_path();
        if let Some(parent) = host_stamp.parent() {
            fs_err::create_dir_all(parent).into_diagnostic()?;
        }
        fs_err::write(&host_stamp, &stamp).into_diagnostic()?;
        Ok(profile)
    }

    /// The nix toolchain's inputs and whether the next launch rebuilds.
    fn print_nix_status(&self) {
        let Some(harness) = self.xdg.get_config_home() else {
            return;
        };
        let flake = harness.join("flake.nix");
        let mark = |present: bool| if present { "✓" } else { "✗" };
        println!("  {} harness {}", mark(flake.is_file()), flake.display());
        let project = self.workspace.join("flake.nix");
        println!(
            "  {} project {}{}",
            mark(project.is_file()),
            project.display(),
            if project.is_file() {
                ""
            } else {
                " (harness tools only)"
            }
        );
        if !flake.is_file() {
            return;
        }
        let built = fs_err::read_to_string(self.nix_stamp_path()).ok();
        let state = match (built, self.nix_stamp(&harness)) {
            (_, Err(e)) => format!("unknown ({e})"),
            (None, Ok(_)) => "not built yet".to_string(),
            (Some(built), Ok(now)) if built == now => "up to date".to_string(),
            (Some(_), Ok(_)) => "changed; the next launch rebuilds".to_string(),
        };
        println!("  profile {NIX_PROFILES}/{}: {state}", self.repo_slug);
    }

    /// Build the nix bootstrap image.
    fn build_nix_image(&self, rebuild: bool) -> Result<()> {
        fs_err::create_dir_all(&self.cache_dir).into_diagnostic()?;
        let dockerfile = self.cache_dir.join("Dockerfile.nix");
        fs_err::write(&dockerfile, NIX_DOCKERFILE).into_diagnostic()?;
        info!("building nix bootstrap image");
        self.config.runtime.value.build(&runtime::Build {
            tag: NIX_IMAGE,
            dockerfile: &dockerfile,
            context: &self.cache_dir,
            no_cache: rebuild,
            pull: rebuild,
            github_token: None,
        })
    }

    /// `ramekin gc`: drop old profile generations and collect the store,
    /// from a container that mounts the volume and nothing else. A running
    /// session's paths are invisible to the collector (its build phase
    /// may be mid-build, and its profile may be one generation behind), so
    /// gc refuses while any container has the volume mounted.
    fn gc(&self) -> Result<()> {
        let runtime = self.config.runtime.value;
        let users = runtime.volume_users(NIX_VOLUME)?;
        if !users.is_empty() {
            bail!(
                "the {NIX_VOLUME} volume is in use by {}; stop those sessions first",
                users.join(", ")
            );
        }
        self.build_nix_image(false)?;
        runtime.run_oneshot(&runtime::Oneshot {
            name: &format!("ramekin-{}-gc", session_id()),
            image: NIX_IMAGE,
            entrypoint: "sh",
            command: &["-c".to_string(), NIX_GC_SCRIPT.to_string()],
            binds: &[],
            volumes: &[runtime::Volume {
                name: NIX_VOLUME,
                target: "/nix",
                read_only: false,
            }],
            env: &[],
        })
    }

    /// Where the host keeps this repo's last nix build stamp.
    fn nix_stamp_path(&self) -> PathBuf {
        self.data_home
            .join(format!("repos/{}/nix-stamp", self.repo_slug))
    }

    /// This session's nix build stamp; see the free `nix_stamp`.
    fn nix_stamp(&self, harness: &Path) -> Result<String> {
        nix_stamp(harness, &self.workspace, &self.config.agent().name)
    }

    fn run(&self, rebuild: bool, agent_args: &[String]) -> Result<()> {
        let agent = self.config.agent();
        info!(
            profile = %self.config.profile.name,
            agent = %agent,
            workspace = %self.workspace.display(),
            target = %self.workspace_target,
            "starting agent"
        );

        fs_err::create_dir_all(&self.cache_dir).into_diagnostic()?;
        self.agent_state.prepare(&self.xdg)?;

        let runtime = self.config.runtime.value;
        let session_id = session_id();
        let nix = match self.config.toolchain.value {
            runtime::Toolchain::Dockerfile => None,
            runtime::Toolchain::Nix => Some(self.build_nix_env(rebuild, &session_id)?),
        };
        let image = match &nix {
            Some(_) => NIX_IMAGE.to_string(),
            None => self.build_dockerfile_image(rebuild)?,
        };

        // Session-scoped: runtime files, rendered prompt, and fresh agent
        // dirs, all under a random session id so concurrent runs don't
        // interfere.
        let session_dir = self
            .xdg
            .create_cache_directory(format!("sessions/{session_id}"))
            .into_diagnostic()
            .wrap_err("failed to create session directory")?;
        self.agent_state.prepare_session(&session_dir)?;

        let tools = match self.config.toolchain.value {
            runtime::Toolchain::Dockerfile => PROMPT_TOOLS_DOCKERFILE,
            runtime::Toolchain::Nix => PROMPT_TOOLS_NIX,
        };
        let prompt = RAMEKIN_PROMPT
            .replace("{{WORKSPACE_PATH}}", &self.workspace_target)
            .replace("{{TOOLS}}", tools);
        fs_err::write(session_dir.join("ramekin-prompt.md"), prompt).into_diagnostic()?;

        let outbox_dir =
            outbox::create_session(&self.data_home, &self.repo_slug, &session_id, &agent.name)
                .wrap_err("failed to create session outbox")?;

        // Caches are created rather than skipped when absent: a cache that
        // silently didn't mount would look like nothing but slow builds.
        let mut forced_mounts = self.session_mounts(&session_dir, &outbox_dir);
        for mount in self.cache_mounts()? {
            fs_err::create_dir_all(&mount.source).into_diagnostic()?;
            forced_mounts.push(mount);
        }
        let mounts = self.final_mounts(&forced_mounts);

        // Mount targets inside the agent dir show up on the host as empty
        // artifacts the runtime creates to serve as mount points; the
        // teardown report has to know to skip them.
        // Known junk is skipped the same way, so the report only names
        // writes that might deserve persistence.
        let agent_dir_mountpoints: BTreeSet<PathBuf> = mounts
            .iter()
            .filter_map(|m| {
                m.target
                    .strip_prefix(&format!("{}/", agent.container_config_dir))
                    .map(PathBuf::from)
            })
            .chain(
                agent
                    .state
                    .junk
                    .iter()
                    .map(|j| PathBuf::from(split_dir(j).0)),
            )
            .collect();

        let (masks, binds): (Vec<_>, Vec<_>) = mounts.into_iter().partition(|m| m.is_mask());
        let binds: Vec<config::ResolvedMount> = binds.into_iter().cloned().collect();
        let masks: Vec<runtime::Mask> = masks
            .into_iter()
            .map(|m| runtime::Mask {
                target: m.target.clone(),
                over_dir: self
                    .hidden_host_path(&m.target)
                    .is_some_and(|path| path.is_dir()),
                writable: m.writable,
            })
            .collect();
        let mut command = agent_command(agent, &self.config.profile.args, agent_args);
        let mut entrypoint = agent.command.as_str();
        let mut env = self.config.merged_env();
        let mut volumes = Vec::new();
        let nix_env;
        if let Some(profile) = &nix {
            // Enter the built profile, then run the agent inside it.
            command = ["develop", profile, "-c", &agent.command]
                .into_iter()
                .map(str::to_string)
                .chain(command)
                .collect();
            entrypoint = "nix";
            volumes.push(runtime::Volume {
                name: NIX_VOLUME,
                target: "/nix",
                read_only: true,
            });
            nix_env = nix_session_env(profile);
            env.extend(nix_env.iter().map(|var| config::ScopedValue {
                scope: config::Scope::Binary,
                value: var,
            }));
        }
        let status = runtime.run(&runtime::Session {
            name: &format!("ramekin-{session_id}"),
            dir: &session_dir,
            image: &image,
            working_dir: &self.workspace_target,
            entrypoint,
            command: &command,
            binds: &binds,
            masks: &masks,
            volumes: &volumes,
            env: &env,
        })?;

        // Anything the agent wrote to its session-scoped dir is about to be
        // discarded; log it so a path that deserves persistence gets noticed
        // instead of silently vanishing.
        let report_dir = self.agent_state.report_dir(&session_dir);
        match discarded_writes(&report_dir, &agent_dir_mountpoints) {
            Ok(paths) => {
                for path in paths {
                    warn!(path = %path.display(), "discarding session-scoped agent write");
                }
            }
            Err(e) => error!("failed to inspect session agent dir: {e}"),
        }

        // A non-empty outbox survives teardown as pending reports.
        match outbox::finish_session(&self.data_home, &self.repo_slug, &session_id) {
            Ok(0) => {}
            Ok(pending) => {
                info!("{pending} config report(s) pending — review with `ramekin outbox list`");
            }
            Err(e) => error!("failed to finalize session outbox: {e}"),
        }

        if let Err(e) = fs_err::remove_dir_all(&session_dir) {
            error!("failed to clean up session dir: {e}");
        }

        if !status.success() {
            bail!("agent exited with error ({})", status);
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Collect every file the agent wrote into its session-scoped agent dir.
///
/// The dir starts empty, so anything found here (other than the empty
/// artifacts Docker created as mount points, listed in `mountpoints` as
/// agent-dir-relative paths) is durable-looking state the agent produced
/// that ramekin is about to throw away. Logging these is the learning loop
/// for promoting a path into the persistent set — or confirming it's junk.
fn discarded_writes(agent_dir: &Path, mountpoints: &BTreeSet<PathBuf>) -> Result<Vec<PathBuf>> {
    fn walk(
        dir: &Path,
        root: &Path,
        skip: &BTreeSet<PathBuf>,
        found: &mut Vec<PathBuf>,
    ) -> Result<()> {
        for entry in fs_err::read_dir(dir).into_diagnostic()? {
            let entry = entry.into_diagnostic()?;
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .expect("walk stays under root")
                .to_path_buf();
            // A mount point (and everything a mount put under it) is not an
            // agent write; skip the whole subtree.
            if skip.contains(&rel) {
                continue;
            }
            if entry.file_type().into_diagnostic()?.is_dir() {
                walk(&path, root, skip, found)?;
            } else {
                found.push(rel);
            }
        }
        Ok(())
    }

    let mut found = Vec::new();
    walk(agent_dir, agent_dir, mountpoints, &mut found)?;
    found.sort();
    Ok(found)
}

/// Look up a GitHub token from the host environment for build-time API calls.
///
/// Tries env vars first, then falls back to `gh auth token`. Returns `None`
/// if no token is available; the build degrades to anonymous API access.
fn host_github_token() -> Option<String> {
    for var in ["RAMEKIN_GH_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(v) = std::env::var(var)
            && !v.is_empty()
        {
            return Some(v);
        }
    }
    let output = Command::new("gh").args(["auth", "token"]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!token.is_empty()).then_some(token)
}

/// Generate a random session ID for scoping the compose project and cache dir.
fn session_id() -> String {
    format!("{:08x}", fastrand::u32(..))
}

/// FNV-1a 64-bit hash. Deterministic across Rust toolchain versions, unlike DefaultHasher.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    const BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x00000100000001B3;
    let mut hash = BASIS;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Fingerprint of everything the nix build phase reads: the build
/// script, the agent, every file in the harness dir, and the repo's tracked
/// `*.nix` files and `flake.lock` (nix copies only tracked files, but reads
/// their working-tree contents). A repo without a flake contributes
/// nothing.
fn nix_stamp(harness: &Path, workspace: &Path, agent: &str) -> Result<String> {
    let mut files = Vec::new();
    collect_files(harness, harness, &mut files)?;
    let mut inputs: Vec<(String, PathBuf)> = files
        .into_iter()
        .map(|rel| (format!("harness/{}", rel.display()), harness.join(rel)))
        .collect();
    if workspace.join("flake.nix").is_file() {
        for rel in tracked_nix_files(workspace) {
            inputs.push((format!("project/{rel}"), workspace.join(rel)));
        }
    }
    inputs.sort();
    let mut bytes = Vec::new();
    for part in [NIX_BUILD_SCRIPT, agent] {
        bytes.extend_from_slice(part.as_bytes());
        bytes.push(0);
    }
    for (label, path) in inputs {
        bytes.extend_from_slice(label.as_bytes());
        bytes.push(0);
        // A tracked file deleted from the working tree hashes as absent.
        if let Ok(contents) = fs_err::read(&path) {
            bytes.extend_from_slice(&contents.len().to_le_bytes());
            bytes.extend_from_slice(&contents);
        }
        bytes.push(0);
    }
    Ok(format!("{:016x}", fnv1a_64(&bytes)))
}

/// Every regular file under `dir`, relative to `base`, following symlinks
/// the way nix does when it copies the harness dir.
fn collect_files(base: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs_err::read_dir(dir).into_diagnostic()? {
        let path = entry.into_diagnostic()?.path();
        if path.is_dir() {
            collect_files(base, &path, files)?;
        } else if path.is_file() {
            files.push(path.strip_prefix(base).into_diagnostic()?.to_path_buf());
        }
    }
    Ok(())
}

/// The repo's git-tracked `*.nix` files and `flake.lock`, relative to the
/// workspace. Falls back to the top-level flake files when git can't say.
fn tracked_nix_files(workspace: &Path) -> Vec<String> {
    let listed = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["ls-files", "-z", "--", "*.nix", "*flake.lock"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| {
            out.stdout
                .split(|&b| b == 0)
                .filter(|name| !name.is_empty())
                .map(|name| String::from_utf8_lossy(name).into_owned())
                .collect::<Vec<_>>()
        });
    listed.unwrap_or_else(|| vec!["flake.nix".to_string(), "flake.lock".to_string()])
}

/// Create a slug for a workspace path: `<dirname>-<hash>`.
fn repo_slug(workspace: &Path) -> String {
    let name = workspace
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "root".into());
    let hash = fnv1a_64(workspace.as_os_str().as_encoded_bytes());
    format!("{name}-{hash:08x}")
}

/// Docker image tag for a workspace's project image, built from its
/// `.ramekin/Dockerfile`. Kept distinct from the base tag so `docker compose
/// up` builds the project layer instead of reusing the base image that
/// shares the tag. Lowercased because Docker repository names must be
/// lowercase.
fn project_image_name(repo_slug: &str) -> String {
    format!("ramekin-{repo_slug}").to_lowercase()
}

// ---------------------------------------------------------------------------
// Mount tree for `ramekin config`
//
// One tree per top-level container path, siblings in bind order (parents
// precede children). A mount's children are mounts bound on top of it, so
// the shape of the tree shows stacking — pi's writable ephemeral agent dir
// with read-only config and persistent state bound inside it.

/// Glyphs for the mount tree. Writable mounts are unmarked, matching the
/// old `(ro)` suffix convention where read-only is the exception.
const GLYPH_READ_ONLY: &str = "\u{1f512}"; // 🔒
const GLYPH_MASK: &str = "\u{2205}"; // ∅

/// One mount as a line of the tree: the source bound at the target, its
/// writability, and the layer it came from.
#[derive(Clone, Debug)]
struct MountRow {
    source: String,
    writable: bool,
    /// Layer tag rendered after the source, e.g. `[session]`.
    tag: String,
    /// Host path a mask at this target hides; `None` for real binds.
    hides: Option<String>,
}

/// A node of the container-path tree: an optional mount plus the mounts
/// nested under it.
struct MountNode {
    /// Full container path, leading components included.
    path: String,
    row: Option<MountRow>,
    /// Keyed by path component, so siblings render lexicographically.
    children: BTreeMap<String, MountNode>,
}

impl MountNode {
    fn new(path: String) -> Self {
        Self {
            path,
            row: None,
            children: BTreeMap::new(),
        }
    }

    fn insert(&mut self, target: &str, row: MountRow) {
        let mut node = self;
        let mut path = String::new();
        for component in target.split('/').filter(|c| !c.is_empty()) {
            path.push('/');
            path.push_str(component);
            node = node
                .children
                .entry(component.to_string())
                .or_insert_with(|| Self::new(path.clone()));
        }
        node.row = Some(row);
    }
}

/// Merge chains of non-mount nodes into their single child, so unmounted
/// path prefixes don't add tree levels: `/root/.local/share/ranger` with
/// nothing else under it renders as one line. Applied to every node except
/// the implicit filesystem root, whose children become forest roots.
fn collapse_unmounted_chains(node: &mut MountNode) {
    for child in node.children.values_mut() {
        collapse_unmounted_chains(child);
    }
    if node.row.is_none() && node.children.len() == 1 {
        let Some((_, child)) = node.children.pop_first() else {
            unreachable!("length checked above");
        };
        node.path = child.path;
        node.row = child.row;
        node.children = child.children;
    }
}

/// A rendered line before source-column alignment.
enum TreeLine {
    /// A bare grouping node: just its path.
    Bare(String),
    /// A mount split into columns: the name part (glyph beside the name
    /// included), the source (`← …` or `∅ hides …`), and the tag.
    Mount {
        left: String,
        source: String,
        tag: String,
    },
}

/// Display width for aligning the source column: every character is one
/// cell except the lock, which emoji-aware terminals render double-width.
fn display_width(text: &str) -> usize {
    text.chars().count() + text.matches(GLYPH_READ_ONLY).count()
}

/// Render the mount rows as a forest, one tree per top-level container
/// path, with sources aligned behind the longest name and tags behind the
/// longest source.
fn render_mount_tree(rows: &BTreeMap<String, MountRow>) -> String {
    let mut root = MountNode::new(String::new());
    for (target, row) in rows {
        root.insert(target, row.clone());
    }
    for child in root.children.values_mut() {
        collapse_unmounted_chains(child);
    }

    // A depth-1 non-mount prefix such as `/root` would own nearly the whole
    // tree as a bare root line, so expand it into its children instead.
    let mut roots = Vec::new();
    for child in std::mem::take(&mut root.children).into_values() {
        if child.row.is_none() && child.path.matches('/').count() == 1 {
            roots.extend(child.children.into_values());
        } else {
            roots.push(child);
        }
    }

    let mut lines = Vec::new();
    for root in &roots {
        lines.push(tree_line(root, 0, "", ""));
        collect_subtree(root, root.path.len(), "", &mut lines);
    }

    // Column per field: one space past the longest name, two past the
    // longest source (matching the inline form's separator).
    let name_column = lines
        .iter()
        .filter_map(|line| match line {
            TreeLine::Mount { left, .. } => Some(display_width(left)),
            TreeLine::Bare(_) => None,
        })
        .max()
        .unwrap_or(0)
        + 1;
    let tag_column = lines
        .iter()
        .filter_map(|line| match line {
            TreeLine::Mount { source, .. } => Some(display_width(source)),
            TreeLine::Bare(_) => None,
        })
        .max()
        .unwrap_or(0)
        + 2;

    let mut out = String::new();
    for line in &lines {
        match line {
            TreeLine::Bare(text) => out.push_str(text),
            TreeLine::Mount { left, source, tag } => {
                out.push_str(left);
                out.push_str(&" ".repeat(name_column - display_width(left)));
                out.push_str(source);
                out.push_str(&" ".repeat(tag_column - display_width(source)));
                out.push_str(tag);
            }
        }
        out.push('\n');
    }
    out
}

/// A node's own line: its path relative to the forest root (`base` is the
/// root's path length, 0 for the root itself), the read-only glyph beside
/// the name, and the source (or mask) as the aligned right half.
fn tree_line(node: &MountNode, base: usize, prefix: &str, connector: &str) -> TreeLine {
    // Roots (`base` 0) keep their absolute path; descendants drop the
    // root's prefix and the `/` separator, rendering `sessions/xyz` style.
    let path = if base == 0 {
        node.path.as_str()
    } else {
        &node.path[base + 1..]
    };
    let Some(row) = &node.row else {
        return TreeLine::Bare(format!("{prefix}{connector}{path}"));
    };
    // Masks are hiding, not binding, so they carry no writability glyph.
    let left = if row.writable || row.hides.is_some() {
        format!("{prefix}{connector}{path}")
    } else {
        format!("{prefix}{connector}{path} {GLYPH_READ_ONLY}")
    };
    let source = if let Some(hides) = &row.hides {
        format!("{GLYPH_MASK} hides {hides}")
    } else {
        format!("← {}", row.source)
    };
    TreeLine::Mount {
        left,
        source,
        tag: row.tag.clone(),
    }
}

fn collect_subtree(node: &MountNode, base: usize, prefix: &str, lines: &mut Vec<TreeLine>) {
    let children: Vec<_> = node.children.values().collect();
    for (i, child) in children.iter().enumerate() {
        let last = i + 1 == children.len();
        let connector = if last { "└── " } else { "├── " };
        lines.push(tree_line(child, base, prefix, connector));
        let continuation = if last { "    " } else { "│   " };
        collect_subtree(child, base, &format!("{prefix}{continuation}"), lines);
    }
}

/// The build phase's `sh` arguments: the embedded script, the harness and
/// profile paths, and, when the repo has a flake, the override that swaps it
/// in for the harness's empty placeholder. The override is the bare path,
/// not `path:`, so nix copies only git-tracked files.
fn nix_build_command(profile: &str, project: Option<&str>) -> Vec<String> {
    let mut command: Vec<String> = ["-c", NIX_BUILD_SCRIPT, "sh", HARNESS_TARGET, profile]
        .into_iter()
        .map(str::to_string)
        .collect();
    if let Some(project) = project {
        command.extend(["--override-input", "project", project].map(str::to_string));
    }
    command
}

/// Env for an agent container entering a built profile: the bash the build
/// phase linked, ahead of the image's PATH, and nix opening the store
/// read-only. `nix develop` looks up `nixpkgs` in the flake registry for an
/// interactive bash; with no registry it falls back to that PATH.
fn nix_session_env(profile: &str) -> Vec<config::EnvVar> {
    vec![
        config::EnvVar {
            name: "PATH".to_string(),
            value: Some(format!(
                "{profile}-bash/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
            )),
        },
        config::EnvVar {
            name: "NIX_CONFIG".to_string(),
            value: Some("store = local?read-only=true\nflake-registry =".to_string()),
        },
    ]
}

/// Arguments for the agent binary: the ramekin prompt, then the profile's
/// pinned args, then the per-run trailing args, so a `ramekin -- ...` flag
/// still wins.
fn agent_command(
    agent: &config::Agent,
    profile_args: &[String],
    agent_args: &[String],
) -> Vec<String> {
    [agent.prompt_flag.clone(), PROMPT_TARGET.to_string()]
        .into_iter()
        .chain(profile_args.iter().cloned())
        .chain(agent_args.iter().cloned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_image_name_is_repo_specific_and_distinct_from_base() {
        let name = project_image_name("lit-rs-deadbeef");
        // Building under the base tag would overwrite the base the project
        // Dockerfile builds `FROM`.
        assert_ne!(name, BASE_IMAGE);
        // Docker repository names must be lowercase.
        assert_eq!(name, name.to_lowercase(), "got: {name}");
    }

    #[test]
    fn agent_command_places_profile_args_before_cli_args() {
        let profile_args = vec!["--provider".to_string(), "amazon-bedrock".to_string()];
        let cli_args = vec!["--model".to_string(), "override".to_string()];
        let command = agent_command(&config::Agent::pi(), &profile_args, &cli_args);
        assert_eq!(
            command,
            [
                "--append-system-prompt",
                PROMPT_TARGET,
                "--provider",
                "amazon-bedrock",
                "--model",
                "override"
            ]
        );
    }

    #[test]
    fn nix_build_command_overrides_the_project_only_for_a_flake() {
        let without = nix_build_command("/nix/var/ramekin/x-1", None);
        assert_eq!(without[0], "-c");
        assert_eq!(without[1], NIX_BUILD_SCRIPT);
        assert_eq!(
            &without[2..],
            ["sh", HARNESS_TARGET, "/nix/var/ramekin/x-1"]
        );

        let with = nix_build_command("/nix/var/ramekin/x-1", Some("/workspace/x-1"));
        assert_eq!(
            &with[5..],
            ["--override-input", "project", "/workspace/x-1"]
        );
    }

    #[test]
    fn nix_stamp_tracks_what_the_build_reads() {
        let harness = tempfile::tempdir().unwrap();
        fs_err::write(harness.path().join("flake.nix"), "{ }").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let ws = workspace.path();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(ws)
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        fs_err::write(ws.join("flake.nix"), "{ a }").unwrap();
        fs_err::write(ws.join("notes.txt"), "x").unwrap();
        git(&["add", "flake.nix", "notes.txt"]);

        let stamp = || nix_stamp(harness.path(), ws, "pi").unwrap();
        let base = stamp();
        assert_eq!(stamp(), base, "deterministic");
        assert_ne!(nix_stamp(harness.path(), ws, "claude").unwrap(), base);

        // Non-nix files and untracked nix files don't matter.
        fs_err::write(ws.join("notes.txt"), "y").unwrap();
        fs_err::write(ws.join("scratch.nix"), "{ }").unwrap();
        assert_eq!(stamp(), base);

        // The working-tree contents of a tracked nix file do.
        fs_err::write(ws.join("flake.nix"), "{ b }").unwrap();
        let edited = stamp();
        assert_ne!(edited, base);

        // So does any file in the harness dir.
        fs_err::write(harness.path().join("config.kdl"), "toolchain \"nix\"").unwrap();
        assert_ne!(stamp(), edited);
    }

    #[test]
    fn nix_session_env_puts_the_linked_bash_first_and_opens_the_store_read_only() {
        let env = nix_session_env("/nix/var/ramekin/x-1");
        let path = env.iter().find(|v| v.name == "PATH").unwrap();
        assert!(
            path.value
                .as_deref()
                .unwrap()
                .starts_with("/nix/var/ramekin/x-1-bash/bin:")
        );
        let nix_config = env.iter().find(|v| v.name == "NIX_CONFIG").unwrap();
        assert!(
            nix_config
                .value
                .as_deref()
                .unwrap()
                .contains("store = local?read-only=true")
        );
    }

    #[test]
    fn agent_command_gives_claude_the_prompt_file_flag() {
        let command = agent_command(&config::Agent::claude(), &[], &[]);
        assert_eq!(command, ["--append-system-prompt-file", PROMPT_TARGET]);
    }

    #[test]
    fn discarded_writes_skips_mountpoint_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        // Mount point artifacts docker would leave behind.
        fs_err::write(dir.path().join("auth.json"), "").unwrap();
        fs_err::create_dir_all(dir.path().join("sessions")).unwrap();
        // Genuine agent writes.
        fs_err::write(dir.path().join("scratch.txt"), "x").unwrap();
        fs_err::create_dir_all(dir.path().join("cache")).unwrap();
        fs_err::write(dir.path().join("cache/blob"), "y").unwrap();

        let mountpoints: BTreeSet<PathBuf> =
            [PathBuf::from("auth.json"), PathBuf::from("sessions")]
                .into_iter()
                .collect();
        let found = discarded_writes(dir.path(), &mountpoints).unwrap();
        assert_eq!(
            found,
            vec![PathBuf::from("cache/blob"), PathBuf::from("scratch.txt")]
        );
    }

    #[test]
    fn discarded_writes_empty_dir_reports_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let found = discarded_writes(dir.path(), &BTreeSet::new()).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn claude_state_mounts_allowlist_persistence() {
        let state = AgentState::for_agent(&config::Agent::claude(), Path::new("/data"), "x-1");
        let mounts = state.mounts(Path::new("/cache/sessions/abc"));
        let target = |t: &str| mounts.iter().find(|m| m.target == t);

        let agent_dir = target("/root/.claude").expect("session config dir mount");
        assert_eq!(agent_dir.source, PathBuf::from("/cache/sessions/abc/agent"));
        assert!(agent_dir.writable);

        for name in [".credentials.json", "history.jsonl", "plugins"] {
            let m =
                target(&format!("/root/.claude/{name}")).unwrap_or_else(|| panic!("{name} mount"));
            assert_eq!(m.source, Path::new("/data/agents/claude").join(name));
            assert!(m.writable);
        }

        // The state file outside the config dir is per repo.
        let state_file = target("/root/.claude.json").expect("claude state file mount");
        assert_eq!(
            state_file.source,
            PathBuf::from("/data/repos/x-1/claude.json")
        );

        let projects = target("/root/.claude/projects").expect("projects mount");
        assert_eq!(projects.source, PathBuf::from("/data/repos/x-1/projects"));

        // Managed settings come from the session dir, read-only.
        let settings =
            target(config::CLAUDE_MANAGED_SETTINGS_TARGET).expect("claude managed settings mount");
        assert_eq!(
            settings.source,
            PathBuf::from("/cache/sessions/abc/files/0")
        );
        assert!(!settings.writable);
    }

    #[test]
    fn builtin_agents_share_the_dotslash_cache() {
        for agent in config::Agent::builtins() {
            let state = AgentState::for_agent(&agent, Path::new("/data"), "x-1");
            let mounts = state.mounts(Path::new("/cache/sessions/abc"));
            let cache = mounts
                .iter()
                .find(|m| m.target == "/root/.cache/dotslash")
                .unwrap_or_else(|| panic!("{} dotslash cache mount", agent.name));
            assert_eq!(cache.source, PathBuf::from("/data/agents/dotslash"));
            assert!(cache.writable);
        }
    }

    #[test]
    fn claude_managed_settings_turn_on_bypass_mode() {
        let settings = config::CLAUDE_MANAGED_SETTINGS;
        assert!(settings.contains(r#""defaultMode": "bypassPermissions""#));
        assert!(settings.contains(r#""skipDangerousModePermissionPrompt": true"#));
    }

    #[test]
    fn pi_state_mounts_allowlist_persistence() {
        let state = AgentState::for_agent(&config::Agent::pi(), Path::new("/data"), "x-1");
        let mounts = state.mounts(Path::new("/cache/sessions/abc"));
        let target = |t: &str| mounts.iter().find(|m| m.target == t);

        let agent_dir = target("/root/.pi/agent").expect("session agent dir mount");
        assert_eq!(agent_dir.source, PathBuf::from("/cache/sessions/abc/agent"));

        for name in ["auth.json", "models-store.json"] {
            let m = target(&format!("/root/.pi/agent/{name}"))
                .unwrap_or_else(|| panic!("{name} mount"));
            assert_eq!(m.source, PathBuf::from(format!("/data/agents/pi/{name}")));
            assert!(m.writable);
        }

        let sessions = target("/root/.pi/agent/sessions").expect("sessions mount");
        assert_eq!(sessions.source, PathBuf::from("/data/repos/x-1/sessions"));
        // Pi gets no Claude managed settings.
        assert!(target(config::CLAUDE_MANAGED_SETTINGS_TARGET).is_none());
    }

    #[test]
    fn per_repo_state_file_starts_from_the_global_copy() {
        let data = tempfile::tempdir().unwrap();
        let xdg = xdg::BaseDirectories::with_prefix("ramekin-test");
        fs_err::create_dir_all(data.path().join("agents")).unwrap();
        fs_err::write(data.path().join("agents/claude.json"), "{\"userID\":\"u\"}").unwrap();

        let claude = AgentState::for_agent(&config::Agent::claude(), data.path(), "x-1");
        claude.prepare(&xdg).unwrap();
        let per_repo = data.path().join("repos/x-1/claude.json");
        assert_eq!(
            fs_err::read_to_string(&per_repo).unwrap(),
            "{\"userID\":\"u\"}"
        );

        // An existing per-repo copy is left alone.
        fs_err::write(&per_repo, "{}").unwrap();
        claude.prepare(&xdg).unwrap();
        assert_eq!(fs_err::read_to_string(&per_repo).unwrap(), "{}");
    }

    #[test]
    fn prepare_materializes_state_for_each_policy() {
        let data = tempfile::tempdir().unwrap();
        let xdg = xdg::BaseDirectories::with_prefix("ramekin-test");
        let session = tempfile::tempdir().unwrap();

        let pi = AgentState::for_agent(&config::Agent::pi(), data.path(), "x-1");
        pi.prepare(&xdg).unwrap();
        pi.prepare_session(session.path()).unwrap();
        assert_eq!(
            fs_err::read_to_string(data.path().join("agents/pi/auth.json")).unwrap(),
            "{}\n"
        );
        assert!(data.path().join("repos/x-1/sessions").is_dir());
        assert!(session.path().join("agent").is_dir());

        let claude = AgentState::for_agent(&config::Agent::claude(), data.path(), "x-1");
        claude.prepare(&xdg).unwrap();
        claude.prepare_session(session.path()).unwrap();
        assert!(data.path().join("agents/claude/plugins").is_dir());
        assert!(data.path().join("agents/claude/history.jsonl").is_file());
        assert!(data.path().join("repos/x-1/claude.json").is_file());
        assert!(data.path().join("repos/x-1/projects").is_dir());
        assert_eq!(
            fs_err::read_to_string(session.path().join("files/0")).unwrap(),
            config::CLAUDE_MANAGED_SETTINGS
        );
    }

    fn row(source: &str, writable: bool, tag: &str) -> MountRow {
        MountRow {
            source: source.into(),
            writable,
            tag: tag.into(),
            hides: None,
        }
    }

    fn mask_row(hides: &str, tag: &str) -> MountRow {
        MountRow {
            source: String::new(),
            writable: false,
            tag: tag.into(),
            hides: Some(hides.into()),
        }
    }

    #[test]
    fn mount_tree_renders_stacked_mounts_with_glyphs_and_masks() {
        let rows = BTreeMap::from([
            (
                "/root/.config/git".to_string(),
                row("/home/me/.config/git", false, "[binary]"),
            ),
            (
                "/root/.config/jj".to_string(),
                row("/home/me/.config/jj", false, "[binary]"),
            ),
            (
                "/root/.pi/agent".to_string(),
                row("…/sessions/<s>/agent", true, "[session]"),
            ),
            (
                "/root/.pi/agent/AGENTS.md".to_string(),
                row("/home/me/.config/pi/AGENTS.md", false, "[binary]"),
            ),
            (
                "/root/.pi/agent/extensions".to_string(),
                mask_row(
                    "/home/me/.config/pi/extensions",
                    "[project .ramekin/config.kdl]",
                ),
            ),
            (
                "/workspace/repo-abc123".to_string(),
                row("/home/me/src/repo", true, "[session]"),
            ),
        ]);

        let expected = "\
/root/.config
├── git 🔒             ← /home/me/.config/git                  [binary]
└── jj 🔒              ← /home/me/.config/jj                   [binary]
/root/.pi/agent        ← …/sessions/<s>/agent                  [session]
├── AGENTS.md 🔒       ← /home/me/.config/pi/AGENTS.md         [binary]
└── extensions         ∅ hides /home/me/.config/pi/extensions  [project .ramekin/config.kdl]
/workspace/repo-abc123 ← /home/me/src/repo                     [session]
";
        assert_eq!(render_mount_tree(&rows), expected);
    }

    #[test]
    fn mount_tree_collapses_unmounted_single_child_chains() {
        let rows = BTreeMap::from([(
            "/root/.local/share/ranger".to_string(),
            row(
                "/home/me/.local/share/ranger",
                true,
                "[project .ramekin/config.kdl]",
            ),
        )]);

        let expected = "\
/root/.local/share/ranger ← /home/me/.local/share/ranger  [project .ramekin/config.kdl]
";
        assert_eq!(render_mount_tree(&rows), expected);
    }

    #[test]
    fn mount_tree_renders_bare_root_for_a_shared_prefix() {
        let rows = BTreeMap::from([
            (
                "/root/.cache/cargo".to_string(),
                row("…/repos/r/caches/cargo", true, "[cache user]"),
            ),
            (
                "/root/.cache/sccache".to_string(),
                row("…/repos/r/caches/sccache", true, "[cache user]"),
            ),
        ]);

        let expected = "\
/root/.cache
├── cargo   ← …/repos/r/caches/cargo    [cache user]
└── sccache ← …/repos/r/caches/sccache  [cache user]
";
        assert_eq!(render_mount_tree(&rows), expected);
    }

    #[test]
    fn mount_tree_collapses_chains_below_a_mounted_parent() {
        let rows = BTreeMap::from([
            (
                "/root/.pi/agent".to_string(),
                row("…/sessions/<s>/agent", true, "[session]"),
            ),
            (
                "/root/.pi/agent/sessions/xyz".to_string(),
                row("…/repos/r/sessions", false, "[binary]"),
            ),
        ]);

        let expected = "\
/root/.pi/agent     ← …/sessions/<s>/agent  [session]
└── sessions/xyz 🔒 ← …/repos/r/sessions    [binary]
";
        assert_eq!(render_mount_tree(&rows), expected);
    }
}
