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

/// Claude's managed settings: bypass-permissions mode, without the
/// once-per-machine acceptance dialog. Managed settings is the highest tier,
/// so this overrides whatever's in the mounted host `~/.claude`. The
/// container is the sandbox, so prompting is redundant.
const CLAUDE_MANAGED_SETTINGS: &str = include_str!("../assets/claude-managed-settings.json");

/// Where Claude Code reads managed settings on Linux.
const CLAUDE_MANAGED_SETTINGS_TARGET: &str = "/etc/claude-code/managed-settings.json";

const VERSION: &str = env!("RAMEKIN_VERSION");

/// Tag of the base image. One image carries both agents — the generated
/// compose config picks the entrypoint per session — so concurrent sessions
/// of different agents build the same idempotent tag.
const BASE_IMAGE: &str = "ramekin-agent";

/// Container path of the rendered per-session system prompt.
const PROMPT_TARGET: &str = "/root/.ramekin/ramekin-prompt.md";

/// The `~/.claude` subdirectories that are caches and scratch, bound to
/// fresh session-scoped dirs so they don't accumulate in the persistent
/// claude state. A best-current-guess denylist; everything else persists
/// (worst case: rot) rather than vanishing (worst case: lost auth).
const CLAUDE_EPHEMERAL: &[&str] = &["statsig", "todos", "shell-snapshots", "debug"];

/// The files in pi's agent dir that are runtime state rather than config,
/// bound individually from `$XDG_DATA_HOME/ramekin/agents/pi/` so they
/// survive the otherwise-ephemeral agent dir: credentials and the model
/// catalog cache. Kept to files pi is known to write — anything else it
/// writes shows up in the teardown report as a candidate for this list.
const PI_PERSISTENT_FILES: &[&str] = &["auth.json", "models-store.json"];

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
        /// Force a full image rebuild (ignores Docker layer cache)
        #[arg(long)]
        rebuild: bool,
    },
    /// Show resolved paths and mount configuration
    Config,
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
    miette::set_hook(Box::new(|_| {
        Box::new(miette::MietteHandlerOpts::new().build())
    }))?;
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

fn agent_label(report: &outbox::Report) -> &'static str {
    report.agent.map_or("unknown agent", |a| a.name())
}

// ---------------------------------------------------------------------------
// AgentState
// ---------------------------------------------------------------------------

/// Host-side persistent state for the active agent, and how it mounts.
///
/// The two agents get opposite persistence policies, chosen by failure mode:
/// pi is ephemeral by default with an allowlist of what persists (its
/// persistent surface is small and stable); claude persists by default with
/// a denylist of known junk (an unclassified new state file should rot, not
/// vanish along with auth or onboarding state).
enum AgentState {
    Pi {
        /// `$XDG_DATA_HOME/ramekin/agents/pi/`; holds the global state that
        /// survives across sessions — `PI_PERSISTENT_FILES`.
        state_dir: PathBuf,
        /// `$XDG_DATA_HOME/ramekin/repos/<slug>/sessions/`.
        repo_sessions_dir: PathBuf,
    },
    Claude {
        /// `$XDG_DATA_HOME/ramekin/agents/claude/` → `/root/.claude`.
        /// Global across repos so OAuth tokens, account identity, and
        /// onboarding state survive switching workspaces.
        data_dir: PathBuf,
        /// `$XDG_DATA_HOME/ramekin/agents/claude.json` → `/root/.claude.json`
        /// (sibling to `~/.claude/`, not inside it). Its cwd-keyed `projects`
        /// map partitions per repo via the `/workspace/<slug>` mount, so the
        /// file itself stays global.
        state_file: PathBuf,
    },
}

impl AgentState {
    fn for_agent(agent: config::Agent, data_home: &Path, repo_slug: &str) -> Self {
        match agent {
            config::Agent::Pi => Self::Pi {
                state_dir: data_home.join("agents/pi"),
                repo_sessions_dir: data_home.join(format!("repos/{repo_slug}/sessions")),
            },
            config::Agent::Claude => Self::Claude {
                data_dir: data_home.join("agents/claude"),
                state_file: data_home.join("agents/claude.json"),
            },
        }
    }

    /// Materialize persistent host-side state. Idempotent.
    fn prepare(&self, xdg: &xdg::BaseDirectories) -> Result<()> {
        match self {
            Self::Pi {
                state_dir,
                repo_sessions_dir,
            } => {
                fs_err::create_dir_all(state_dir).into_diagnostic()?;
                fs_err::create_dir_all(repo_sessions_dir).into_diagnostic()?;

                // Migrate auth from the pre-redesign location
                // (~/.config/ramekin/agent/auth.json) before the init below
                // would claim the path with an empty file.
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

                // These bind-mount as files, so they have to exist before the
                // container starts.
                for name in PI_PERSISTENT_FILES {
                    init_json_file(&state_dir.join(name))?;
                }
            }
            Self::Claude {
                data_dir,
                state_file,
            } => {
                fs_err::create_dir_all(data_dir).into_diagnostic()?;
                init_json_file(state_file)?;
            }
        }
        Ok(())
    }

    /// Create the session-scoped directories this agent's mounts need.
    fn prepare_session(&self, session_dir: &Path) -> Result<()> {
        match self {
            Self::Pi { .. } => {
                fs_err::create_dir_all(session_dir.join("agent")).into_diagnostic()?;
            }
            Self::Claude { .. } => {
                for name in CLAUDE_EPHEMERAL {
                    fs_err::create_dir_all(session_dir.join("claude").join(name))
                        .into_diagnostic()?;
                }
                fs_err::write(
                    session_dir.join("claude-managed-settings.json"),
                    CLAUDE_MANAGED_SETTINGS,
                )
                .into_diagnostic()?;
            }
        }
        Ok(())
    }

    /// Agent-state mounts for one session. Read-only host-config mounts
    /// from the binary layer sit above these.
    fn mounts(&self, session_dir: &Path) -> Vec<config::ResolvedMount> {
        let rw = |source: PathBuf, target: String| config::ResolvedMount {
            source,
            target,
            writable: true,
        };
        match self {
            // Fresh empty writable dir per session, with the allowlisted
            // persistent pieces bound on top.
            Self::Pi {
                state_dir,
                repo_sessions_dir,
            } => {
                let mut mounts = vec![rw(session_dir.join("agent"), config::PI_AGENT_DIR.into())];
                mounts.extend(PI_PERSISTENT_FILES.iter().map(|name| {
                    rw(
                        state_dir.join(name),
                        format!("{}/{name}", config::PI_AGENT_DIR),
                    )
                }));
                mounts.push(rw(
                    repo_sessions_dir.clone(),
                    format!("{}/sessions", config::PI_AGENT_DIR),
                ));
                mounts
            }
            // Persistent state dir and state file, with fresh session-scoped
            // dirs bound over the known ephemeral subdirs.
            Self::Claude {
                data_dir,
                state_file,
            } => {
                let mut mounts = vec![
                    rw(data_dir.clone(), "/root/.claude".into()),
                    rw(state_file.clone(), "/root/.claude.json".into()),
                ];
                mounts.extend(CLAUDE_EPHEMERAL.iter().map(|name| {
                    rw(
                        session_dir.join("claude").join(name),
                        format!("/root/.claude/{name}"),
                    )
                }));
                // Session-mounted rather than baked into the image, so the
                // image carries nothing agent-specific.
                mounts.push(config::ResolvedMount {
                    source: session_dir.join("claude-managed-settings.json"),
                    target: CLAUDE_MANAGED_SETTINGS_TARGET.into(),
                    writable: false,
                });
                mounts
            }
        }
    }

    /// The session-scoped dir whose discarded writes the teardown report
    /// inspects. Only pi has one: its whole agent dir is ephemeral, so a
    /// novel write there is a candidate for the persistent allowlist.
    /// Claude's session-scoped dirs are the ephemeral denylist — already
    /// classified junk, not worth reporting every run.
    fn report_dir(&self, session_dir: &Path) -> Option<PathBuf> {
        match self {
            Self::Pi { .. } => Some(session_dir.join("agent")),
            Self::Claude { .. } => None,
        }
    }

    /// Labelled host paths for `ramekin config` output.
    fn state_labels(&self) -> Vec<(&'static str, &Path)> {
        match self {
            Self::Pi {
                state_dir,
                repo_sessions_dir,
            } => vec![("pi state", state_dir), ("sessions", repo_sessions_dir)],
            Self::Claude {
                data_dir,
                state_file,
            } => vec![("claude  ", data_dir), ("state   ", state_file)],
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
        println!("Runtime");
        println!(
            "  {} (selected by {})",
            self.config.runtime.value, self.config.runtime.scope
        );

        println!();
        println!("Ramekin directories");
        for (label, path) in self.agent_state.state_labels() {
            println!("  {label} {}", path.display());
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

        // Write the embedded Dockerfile to the cache directory
        let base_dockerfile = self.cache_dir.join("Dockerfile");
        fs_err::write(&base_dockerfile, DOCKERFILE).into_diagnostic()?;

        // The base image fetches release metadata from the GitHub API at
        // build time. Pass a host token so the build doesn't get rate-limited.
        let gh_token = host_github_token();
        if gh_token.is_some() {
            info!("authenticated GitHub API for image build");
        }

        let runtime = self.config.runtime.value;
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

        // Session-scoped: runtime files, rendered prompt, and fresh agent
        // dirs, all under a random session id so concurrent runs don't
        // interfere.
        let session_id = session_id();
        let session_dir = self
            .xdg
            .create_cache_directory(format!("sessions/{session_id}"))
            .into_diagnostic()
            .wrap_err("failed to create session directory")?;
        self.agent_state.prepare_session(&session_dir)?;

        let prompt = RAMEKIN_PROMPT.replace("{{WORKSPACE_PATH}}", &self.workspace_target);
        fs_err::write(session_dir.join("ramekin-prompt.md"), prompt).into_diagnostic()?;

        let outbox_dir =
            outbox::create_session(&self.data_home, &self.repo_slug, &session_id, agent)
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
        let agent_dir_mountpoints: BTreeSet<PathBuf> = mounts
            .iter()
            .filter_map(|m| {
                m.target
                    .strip_prefix(&format!("{}/", config::PI_AGENT_DIR))
                    .map(PathBuf::from)
            })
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
        let command = agent_command(agent, &self.config.profile.args, agent_args);
        let status = runtime.run(&runtime::Session {
            name: &format!("ramekin-{session_id}"),
            dir: &session_dir,
            image: &image,
            working_dir: &self.workspace_target,
            entrypoint: agent.name(),
            command: &command,
            binds: &binds,
            masks: &masks,
            env: &self.config.merged_env(),
        })?;

        // Anything the agent wrote to its session-scoped dir is about to be
        // discarded; log it so a path that deserves persistence gets noticed
        // instead of silently vanishing.
        if let Some(report_dir) = self.agent_state.report_dir(&session_dir) {
            match discarded_writes(&report_dir, &agent_dir_mountpoints) {
                Ok(paths) => {
                    for path in paths {
                        warn!(path = %path.display(), "discarding session-scoped agent write");
                    }
                }
                Err(e) => error!("failed to inspect session agent dir: {e}"),
            }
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

/// Arguments for the agent binary: the ramekin prompt, then the profile's
/// pinned args, then the per-run trailing args, so a `ramekin -- ...` flag
/// still wins.
fn agent_command(
    agent: config::Agent,
    profile_args: &[String],
    agent_args: &[String],
) -> Vec<String> {
    // Pi's --append-system-prompt accepts a file path; Claude's takes a
    // literal string, so it needs the -file variant to read the file rather
    // than append the literal path.
    let prompt_flag = match agent {
        config::Agent::Pi => "--append-system-prompt",
        config::Agent::Claude => "--append-system-prompt-file",
    };
    [prompt_flag.to_string(), PROMPT_TARGET.to_string()]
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
        let command = agent_command(config::Agent::Pi, &profile_args, &cli_args);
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
    fn agent_command_gives_claude_the_prompt_file_flag() {
        let command = agent_command(config::Agent::Claude, &[], &[]);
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
    fn claude_state_mounts_partition_persistent_and_ephemeral() {
        let state = AgentState::Claude {
            data_dir: PathBuf::from("/data/agents/claude"),
            state_file: PathBuf::from("/data/agents/claude.json"),
        };
        let mounts = state.mounts(Path::new("/cache/sessions/abc"));
        let target = |t: &str| mounts.iter().find(|m| m.target == t);

        let data = target("/root/.claude").expect("claude data dir mount");
        assert_eq!(data.source, PathBuf::from("/data/agents/claude"));
        assert!(data.writable);

        let state_file = target("/root/.claude.json").expect("claude state file mount");
        assert_eq!(state_file.source, PathBuf::from("/data/agents/claude.json"));

        // Ephemeral denylist dirs bind session-scoped dirs over the junk.
        for name in CLAUDE_EPHEMERAL {
            let m = target(&format!("/root/.claude/{name}"))
                .unwrap_or_else(|| panic!("missing ephemeral mount for {name}"));
            assert_eq!(m.source, Path::new("/cache/sessions/abc/claude").join(name));
            assert!(m.writable);
        }

        // Managed settings come from the session dir, read-only.
        let settings =
            target(CLAUDE_MANAGED_SETTINGS_TARGET).expect("claude managed settings mount");
        assert_eq!(
            settings.source,
            PathBuf::from("/cache/sessions/abc/claude-managed-settings.json")
        );
        assert!(!settings.writable);
    }

    #[test]
    fn claude_managed_settings_turn_on_bypass_mode() {
        assert!(CLAUDE_MANAGED_SETTINGS.contains(r#""defaultMode": "bypassPermissions""#));
        assert!(CLAUDE_MANAGED_SETTINGS.contains(r#""skipDangerousModePermissionPrompt": true"#));
    }

    #[test]
    fn pi_state_mounts_allowlist_persistence() {
        let state = AgentState::Pi {
            state_dir: PathBuf::from("/data/agents/pi"),
            repo_sessions_dir: PathBuf::from("/data/repos/x-1/sessions"),
        };
        let mounts = state.mounts(Path::new("/cache/sessions/abc"));
        let target = |t: &str| mounts.iter().find(|m| m.target == t);

        let agent_dir = target("/root/.pi/agent").expect("session agent dir mount");
        assert_eq!(agent_dir.source, PathBuf::from("/cache/sessions/abc/agent"));

        for name in PI_PERSISTENT_FILES {
            let m = target(&format!("/root/.pi/agent/{name}"))
                .unwrap_or_else(|| panic!("{name} mount"));
            assert_eq!(m.source, PathBuf::from(format!("/data/agents/pi/{name}")));
            assert!(m.writable);
        }

        let sessions = target("/root/.pi/agent/sessions").expect("sessions mount");
        assert_eq!(sessions.source, PathBuf::from("/data/repos/x-1/sessions"));
        // Pi gets no Claude managed settings.
        assert!(target(CLAUDE_MANAGED_SETTINGS_TARGET).is_none());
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
