//! Container runtimes: how an image gets built and a session gets run.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

use miette::{Context, IntoDiagnostic, Result, bail, miette};
use serde::Serialize;
use tracing::error;

use crate::config;

/// The container runtime ramekin drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runtime {
    Docker,
    /// Apple's `container` CLI, which runs each container in its own VM.
    Apple,
}

impl fmt::Display for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name())
    }
}

impl std::str::FromStr for Runtime {
    type Err = miette::Report;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "docker" => Ok(Self::Docker),
            "apple" => Ok(Self::Apple),
            other => {
                bail!("unknown runtime `{other}` (expected `docker` or `apple`)");
            }
        }
    }
}

/// Where a session's tools come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toolchain {
    /// The base image's Dockerfile, plus an optional `.ramekin/Dockerfile`.
    Dockerfile,
    /// The default: a bootstrap image with a static nix, the host's harness
    /// flake, and the repo's own flake, built into a shared store volume.
    Nix,
}

impl fmt::Display for Toolchain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Dockerfile => "dockerfile",
                Self::Nix => "nix",
            }
        )
    }
}

impl std::str::FromStr for Toolchain {
    type Err = miette::Report;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "dockerfile" => Ok(Self::Dockerfile),
            "nix" => Ok(Self::Nix),
            other => {
                bail!("unknown toolchain `{other}` (expected `dockerfile` or `nix`)");
            }
        }
    }
}

/// An image to build.
pub struct Build<'a> {
    pub tag: &'a str,
    pub dockerfile: &'a Path,
    pub context: &'a Path,
    pub no_cache: bool,
    /// Pull a fresh base image. Never set for a project image: its base,
    /// `ramekin-agent`, exists only locally.
    pub pull: bool,
    /// Host token exposed to the build as the `github-token` secret.
    pub github_token: Option<&'a str>,
}

/// A target hidden from the agent. Kept apart from binds because runtimes
/// hide things differently, and Docker's way depends on whether a directory
/// or a file is being hidden.
pub struct Mask {
    pub target: String,
    pub over_dir: bool,
    pub writable: bool,
}

/// A named runtime volume mounted into a container, such as the nix store.
pub struct Volume {
    pub name: &'static str,
    pub target: &'static str,
    pub read_only: bool,
}

/// A short-lived, non-interactive container, such as the nix build phase.
/// Its output streams to the terminal.
pub struct Oneshot<'a> {
    pub name: &'a str,
    pub image: &'a str,
    pub entrypoint: &'a str,
    pub command: &'a [String],
    pub binds: &'a [config::ResolvedMount],
    pub volumes: &'a [Volume],
    pub env: &'a [config::EnvVar],
}

/// One agent session, ready to run.
pub struct Session<'a> {
    /// Unique per session, so concurrent runs don't collide.
    pub name: &'a str,
    /// Session-scoped scratch dir for files the runtime needs.
    pub dir: &'a Path,
    pub image: &'a str,
    pub working_dir: &'a str,
    /// The agent binary to run — the image carries both, with no ENTRYPOINT
    /// of its own.
    pub entrypoint: &'a str,
    pub command: &'a [String],
    /// Ordered lexicographically by target so parents precede children.
    pub binds: &'a [config::ResolvedMount],
    pub masks: &'a [Mask],
    pub volumes: &'a [Volume],
    pub env: &'a [config::ScopedValue<&'a config::EnvVar>],
}

impl Runtime {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Apple => "apple",
        }
    }

    pub fn build(&self, build: &Build) -> Result<()> {
        let mut cmd = Command::new(self.program());
        cmd.args(["build", "-t", build.tag, "-f"])
            .arg(build.dockerfile);
        if let Some(token) = build.github_token {
            cmd.env("RAMEKIN_GH_TOKEN", token)
                .args(["--secret", "id=github-token,env=RAMEKIN_GH_TOKEN"]);
        }
        if build.no_cache {
            cmd.arg("--no-cache");
        }
        if build.pull {
            cmd.arg("--pull");
        }
        cmd.arg(build.context);
        let status = cmd
            .status()
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to run `{} build`", self.program()))?;
        if !status.success() {
            bail!("building image {} failed ({status})", build.tag);
        }
        Ok(())
    }

    /// Run the session attached to the terminal and tear it down afterwards,
    /// returning the agent's exit status.
    pub fn run(&self, session: &Session) -> Result<ExitStatus> {
        match self {
            Self::Docker => docker_run(session),
            Self::Apple => apple_run(session),
        }
    }

    /// Run a one-shot container to completion.
    pub fn run_oneshot(&self, oneshot: &Oneshot) -> Result<()> {
        let args = match self {
            Self::Docker => docker_oneshot_args(oneshot)?,
            Self::Apple => apple_oneshot_args(oneshot)?,
        };
        let status = Command::new(self.program())
            .args(args)
            .stdin(Stdio::null())
            .status()
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to run `{} run`", self.program()))?;
        if !status.success() {
            bail!("{} failed ({status})", oneshot.name);
        }
        Ok(())
    }

    /// Names of the containers, running or stopped, that mount a named
    /// volume.
    pub fn volume_users(&self, volume: &str) -> Result<Vec<String>> {
        if let Self::Apple = self {
            let output = Command::new("container")
                .args(["list", "--all", "--format", "json"])
                .output()
                .into_diagnostic()
                .wrap_err("failed to run `container list`")?;
            if !output.status.success() {
                bail!(
                    "`container list` failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            return apple_volume_users(&String::from_utf8_lossy(&output.stdout), volume);
        }
        let output = Command::new("docker")
            .args(["ps", "--all", "--format", "{{.Names}}", "--filter"])
            .arg(format!("volume={volume}"))
            .output()
            .into_diagnostic()
            .wrap_err("failed to run `docker ps`")?;
        if !output.status.success() {
            bail!(
                "`docker ps` failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Whether a named volume exists.
    pub fn volume_exists(&self, volume: &str) -> Result<bool> {
        let status = Command::new(self.program())
            .args(["volume", "inspect", volume])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .into_diagnostic()
            .wrap_err_with(|| format!("failed to run `{} volume inspect`", self.program()))?;
        Ok(status.success())
    }

    /// Whether every VM or container mounting a named volume sees the same
    /// filesystem. Docker volumes are directories on one kernel; an Apple
    /// volume is an ext4 disk image attached to each container's own VM,
    /// so a writer must have it to itself.
    pub fn shares_volumes_live(&self) -> bool {
        matches!(self, Self::Docker)
    }

    fn program(&self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Apple => "container",
        }
    }
}

/// One foreground `container run`: Apple's CLI has no compose, and a single
/// attached `--rm` container covers compose's up, attach, and down.
fn apple_run(session: &Session) -> Result<ExitStatus> {
    Command::new("container")
        .args(apple_run_args(session)?)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .into_diagnostic()
        .wrap_err("failed to run `container run`")
}

fn apple_run_args(session: &Session) -> Result<Vec<String>> {
    let mut args: Vec<String> = ["run", "-it", "--rm", "--name", session.name]
        .into_iter()
        .chain(["--memory", APPLE_MEMORY])
        .chain(["--workdir", session.working_dir])
        .chain(["--entrypoint", session.entrypoint])
        .map(str::to_string)
        .collect();

    args.extend(apple_mount_args(session.binds, session.volumes)?);

    // Binding the host's /dev/null doesn't survive the VM boundary (reads
    // fail with ENXIO), so masks use the runtime's own: `--masked-path`
    // gives a file the guest's /dev/null and a directory an empty read-only
    // tmpfs. A writable directory mask needs a writable tmpfs instead.
    for mask in session.masks {
        let flag = if mask.over_dir && mask.writable {
            "--tmpfs"
        } else {
            "--masked-path"
        };
        args.push(flag.into());
        args.push(mask.target.clone());
    }

    // A bare name inherits the host's value, and stays unset when the host
    // doesn't have it either.
    for sv in session.env {
        args.push("-e".into());
        args.push(match &sv.value.value {
            Some(value) => format!("{}={value}", sv.value.name),
            None => sv.value.name.clone(),
        });
    }

    args.push(session.image.to_string());
    args.extend(session.command.iter().cloned());
    Ok(args)
}

/// `-v` flags for binds and named volumes. `--mount type=bind` rejects
/// single files, which ramekin mounts plenty of; `-v` takes both, at the
/// cost of the colon-delimited short form.
fn apple_mount_args(binds: &[config::ResolvedMount], volumes: &[Volume]) -> Result<Vec<String>> {
    let mut args = Vec::new();
    for bind in binds {
        let source = host_path(&bind.source)?;
        if source.contains(':') || bind.target.contains(':') {
            bail!(
                "can't mount {source} at {}: the apple runtime's -v syntax can't \
                 express a path containing a colon",
                bind.target
            );
        }
        let mode = if bind.writable { "" } else { ":ro" };
        args.push("-v".into());
        args.push(format!("{source}:{}{mode}", bind.target));
    }
    for volume in volumes {
        let mode = if volume.read_only { ":ro" } else { "" };
        args.push("-v".into());
        args.push(format!("{}:{}{mode}", volume.name, volume.target));
    }
    Ok(args)
}

/// Memory for every Apple VM. The machine's default (as low as 1 GiB) is
/// too small: patchelf OOMs rewriting claude-code's 385 MB ELF in a nix
/// build, and agent sessions thrash the page cache or get OOM-killed.
const APPLE_MEMORY: &str = "4G";

fn apple_oneshot_args(oneshot: &Oneshot) -> Result<Vec<String>> {
    let mut args: Vec<String> = ["run", "--rm", "--name", oneshot.name]
        .into_iter()
        .chain(["--entrypoint", oneshot.entrypoint])
        .chain(["--memory", APPLE_MEMORY])
        .map(str::to_string)
        .collect();
    args.extend(apple_mount_args(oneshot.binds, oneshot.volumes)?);
    for var in oneshot.env {
        args.push("-e".into());
        args.push(match &var.value {
            Some(value) => format!("{}={value}", var.name),
            None => var.name.clone(),
        });
    }
    args.push(oneshot.image.to_string());
    args.extend(oneshot.command.iter().cloned());
    Ok(args)
}

/// The containers in `container list --all --format json` output that
/// mount `volume`. The JSON schema isn't documented, so this looks for the
/// volume's name, or its backing image's path, anywhere in each entry.
fn apple_volume_users(json: &str, volume: &str) -> Result<Vec<String>> {
    // JSON is YAML, so serde_yaml reads it without another dependency.
    let containers: serde_yaml::Value = serde_yaml::from_str(json)
        .into_diagnostic()
        .wrap_err("failed to parse `container list` output")?;
    let image_path = format!("/volumes/{volume}/");
    fn mentions(value: &serde_yaml::Value, name: &str, image_path: &str) -> bool {
        match value {
            serde_yaml::Value::String(s) => s == name || s.contains(image_path),
            serde_yaml::Value::Sequence(items) => {
                items.iter().any(|v| mentions(v, name, image_path))
            }
            serde_yaml::Value::Mapping(map) => map.iter().any(|(k, v)| {
                // Skip the container's own name, which could equal the
                // volume's.
                k.as_str() != Some("id") && mentions(v, name, image_path)
            }),
            _ => false,
        }
    }
    let id = |entry: &serde_yaml::Value| {
        entry
            .get("configuration")
            .and_then(|c| c.get("id"))
            .or_else(|| entry.get("id"))
            .and_then(serde_yaml::Value::as_str)
            .unwrap_or("a container")
            .to_string()
    };
    Ok(containers
        .as_sequence()
        .map(|entries| {
            entries
                .iter()
                .filter(|entry| mentions(entry, volume, &image_path))
                .map(id)
                .collect()
        })
        .unwrap_or_default())
}

fn docker_oneshot_args(oneshot: &Oneshot) -> Result<Vec<String>> {
    let mut args: Vec<String> = ["run", "--rm", "--name", oneshot.name]
        .into_iter()
        .chain(["--entrypoint", oneshot.entrypoint])
        .map(str::to_string)
        .collect();
    // `--mount` is CSV, so a quoted field carries any path, commas and
    // colons included.
    let field = |key: &str, value: &str| format!("\"{key}={}\"", value.replace('"', "\"\""));
    for bind in oneshot.binds {
        let mut spec = format!(
            "type=bind,{},{}",
            field("source", host_path(&bind.source)?),
            field("target", &bind.target)
        );
        if !bind.writable {
            spec.push_str(",readonly");
        }
        args.extend(["--mount".into(), spec]);
    }
    for volume in oneshot.volumes {
        let mut spec = format!(
            "type=volume,source={},target={}",
            volume.name, volume.target
        );
        if volume.read_only {
            spec.push_str(",readonly");
        }
        args.extend(["--mount".into(), spec]);
    }
    for var in oneshot.env {
        args.push("-e".into());
        args.push(match &var.value {
            Some(value) => format!("{}={value}", var.name),
            None => var.name.clone(),
        });
    }
    args.push(oneshot.image.to_string());
    args.extend(oneshot.command.iter().cloned());
    Ok(args)
}

fn docker_run(session: &Session) -> Result<ExitStatus> {
    let empty_dir = session.dir.join("empty");
    fs_err::create_dir_all(&empty_dir).into_diagnostic()?;
    let compose_file = session.dir.join("compose.yml");
    fs_err::write(&compose_file, generate_compose(session, &empty_dir)?).into_diagnostic()?;

    let compose = |args: &[&str]| {
        let mut cmd = Command::new("docker");
        cmd.args(["compose", "-f"])
            .arg(&compose_file)
            .args(["--project-name", session.name])
            .args(args);
        cmd
    };

    let status = compose(&["up", "-d"])
        .status()
        .into_diagnostic()
        .wrap_err("failed to run docker compose up")?;
    if !status.success() {
        bail!("docker compose up failed ({})", status);
    }

    let status = compose(&["attach", "agent"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .into_diagnostic()
        .wrap_err("failed to attach to agent")?;

    // Always tear down, regardless of attach exit status.
    let down_status = compose(&["down"])
        .status()
        .into_diagnostic()
        .wrap_err("failed to run docker compose down")?;
    if !down_status.success() {
        error!("docker compose down failed ({})", down_status);
    }

    Ok(status)
}

#[derive(Serialize)]
struct ComposeConfig {
    services: Services,
    /// Named volumes the session mounts. They're external: the nix build
    /// phase creates them, and they outlive every compose project.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    volumes: BTreeMap<&'static str, ExternalVolume>,
}

#[derive(Serialize)]
struct ExternalVolume {
    external: bool,
}

#[derive(Serialize)]
struct Services {
    agent: AgentService,
}

#[derive(Serialize)]
struct AgentService {
    image: String,
    stdin_open: bool,
    tty: bool,
    working_dir: String,
    entrypoint: Vec<String>,
    environment: Vec<String>,
    volumes: Vec<VolumeBind>,
    command: Vec<String>,
}

/// Long-form compose bind mount. Avoids the `source:target[:ro]` short form,
/// which can't represent paths containing colons.
#[derive(Serialize)]
struct VolumeBind {
    #[serde(rename = "type")]
    kind: &'static str,
    source: String,
    target: String,
    read_only: bool,
}

/// Generate a Docker Compose config for the session.
///
/// A mask binds `/dev/null` over a file, but over a directory Docker refuses
/// that mount and the run dies at startup, so a directory mask binds
/// `empty_dir` instead: listing the target succeeds and comes back empty.
fn generate_compose(session: &Session, empty_dir: &Path) -> Result<String> {
    let binds = session.binds.iter().map(|m| {
        Ok(VolumeBind {
            kind: "bind",
            source: host_path(&m.source)?.to_string(),
            target: m.target.clone(),
            read_only: !m.writable,
        })
    });
    let masks = session.masks.iter().map(|m| {
        Ok(VolumeBind {
            kind: "bind",
            source: if m.over_dir {
                host_path(empty_dir)?.to_string()
            } else {
                config::MASK_SOURCE.to_string()
            },
            target: m.target.clone(),
            read_only: !m.writable,
        })
    });
    let named = session.volumes.iter().map(|v| {
        Ok(VolumeBind {
            kind: "volume",
            source: v.name.to_string(),
            target: v.target.to_string(),
            read_only: v.read_only,
        })
    });
    // Docker processes mounts in order, so a parent declared after its child
    // would shadow it; sorting by target puts parents first.
    let mut volumes: Vec<VolumeBind> = binds.chain(masks).chain(named).collect::<Result<_>>()?;
    volumes.sort_by(|a, b| a.target.cmp(&b.target));

    // A bare name (no value) is compose's passthrough form: the variable is
    // forwarded from the environment ramekin runs in, and stays unset in the
    // container when the host doesn't have it either.
    let environment = session
        .env
        .iter()
        .map(|sv| match &sv.value.value {
            Some(value) => format!("{}={value}", sv.value.name),
            None => sv.value.name.clone(),
        })
        .collect();

    let config = ComposeConfig {
        services: Services {
            agent: AgentService {
                image: session.image.to_string(),
                stdin_open: true,
                tty: true,
                working_dir: session.working_dir.to_string(),
                entrypoint: vec![session.entrypoint.to_string()],
                environment,
                volumes,
                command: session.command.to_vec(),
            },
        },
        volumes: session
            .volumes
            .iter()
            .map(|v| (v.name, ExternalVolume { external: true }))
            .collect(),
    };

    serde_yaml::to_string(&config)
        .into_diagnostic()
        .wrap_err("failed to serialize compose config")
}

/// A host path as the text a runtime CLI or compose file takes. A
/// non-UTF-8 path is an error rather than a lossy rendering, which would
/// silently bind some other path.
fn host_path(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| miette!("can't mount {}: the path isn't valid UTF-8", path.display()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn session<'a>(
        binds: &'a [config::ResolvedMount],
        masks: &'a [Mask],
        env: &'a [config::ScopedValue<&'a config::EnvVar>],
    ) -> Session<'a> {
        Session {
            name: "ramekin-test",
            dir: Path::new("/session"),
            image: "ramekin-agent",
            working_dir: "/workspace/x-1",
            entrypoint: "pi",
            command: &[],
            binds,
            masks,
            volumes: &[],
            env,
        }
    }

    fn compose(session: &Session) -> String {
        generate_compose(session, Path::new("/session/empty")).unwrap()
    }

    fn non_utf8_bind() -> [config::ResolvedMount; 1] {
        use std::os::unix::ffi::OsStrExt;
        [config::ResolvedMount {
            source: PathBuf::from(std::ffi::OsStr::from_bytes(b"/host/caf\xe9")),
            target: "/a".into(),
            writable: false,
        }]
    }

    #[test]
    fn generate_compose_rejects_a_non_utf8_source() {
        let binds = non_utf8_bind();
        let err = generate_compose(&session(&binds, &[], &[]), Path::new("/e")).unwrap_err();
        assert!(err.to_string().contains("isn't valid UTF-8"), "{err}");
    }

    #[test]
    fn apple_run_rejects_a_non_utf8_source() {
        let binds = non_utf8_bind();
        let err = apple_run_args(&session(&binds, &[], &[])).unwrap_err();
        assert!(err.to_string().contains("isn't valid UTF-8"), "{err}");
    }

    #[test]
    fn generate_compose_long_form_binds() {
        let mount = config::ResolvedMount {
            source: PathBuf::from("/host/.config/git"),
            target: "/root/.config/git".into(),
            writable: false,
        };
        let yaml = compose(&session(&[mount], &[], &[]));
        assert!(yaml.contains("type: bind"), "{yaml}");
        assert!(yaml.contains("source: /host/.config/git"), "{yaml}");
        assert!(yaml.contains("target: /root/.config/git"), "{yaml}");
        assert!(yaml.contains("read_only: true"), "{yaml}");
        assert!(yaml.contains("working_dir: /workspace/x-1"), "{yaml}");
    }

    #[test]
    fn generate_compose_env_passthrough_is_a_bare_name() {
        let with_value = config::EnvVar {
            name: "FOO".into(),
            value: Some("bar".into()),
        };
        let passthrough = config::EnvVar {
            name: "GITHUB_TOKEN".into(),
            value: None,
        };
        let env = [
            config::ScopedValue {
                scope: config::Scope::User,
                value: &with_value,
            },
            config::ScopedValue {
                scope: config::Scope::Profile,
                value: &passthrough,
            },
        ];
        let yaml = compose(&session(&[], &[], &env));
        assert!(yaml.contains("- FOO=bar"), "{yaml}");
        assert!(yaml.contains("- GITHUB_TOKEN\n"), "{yaml}");
        assert!(!yaml.contains("GITHUB_TOKEN="), "{yaml}");
    }

    #[test]
    fn generate_compose_sets_the_agent_entrypoint() {
        let mut session = session(&[], &[], &[]);
        session.entrypoint = "claude";
        let yaml = compose(&session);
        assert!(yaml.contains("entrypoint:\n    - claude"), "{yaml}");
    }

    #[test]
    fn directory_mask_binds_an_empty_dir() {
        let mask = Mask {
            target: "/workspace/slug/node_modules".into(),
            over_dir: true,
            writable: false,
        };
        let yaml = compose(&session(&[], &[mask], &[]));
        assert!(yaml.contains("source: /session/empty"), "{yaml}");
        assert!(!yaml.contains("/dev/null"), "{yaml}");
    }

    #[test]
    fn file_mask_binds_dev_null() {
        let mask = Mask {
            target: "/workspace/slug/.envrc".into(),
            over_dir: false,
            writable: false,
        };
        let yaml = compose(&session(&[], &[mask], &[]));
        assert!(yaml.contains("source: /dev/null"), "{yaml}");
    }

    #[test]
    fn masks_sort_after_the_binds_they_sit_inside() {
        let workspace = config::ResolvedMount {
            source: PathBuf::from("/host/repo"),
            target: "/workspace/slug".into(),
            writable: true,
        };
        let mask = Mask {
            target: "/workspace/slug/.envrc".into(),
            over_dir: false,
            writable: false,
        };
        let yaml = compose(&session(&[workspace], &[mask], &[]));
        let parent = yaml.find("target: /workspace/slug\n").expect("{yaml}");
        let child = yaml.find("target: /workspace/slug/.envrc").expect("{yaml}");
        assert!(parent < child, "{yaml}");
    }

    #[test]
    fn generate_compose_mounts_named_volumes_as_external() {
        let volumes = [Volume {
            name: "ramekin-nix",
            target: "/nix",
            read_only: true,
        }];
        let session = Session {
            volumes: &volumes,
            ..session(&[], &[], &[])
        };
        let yaml = compose(&session);
        assert!(
            yaml.contains(
                "type: volume\n      source: ramekin-nix\n      target: /nix\n      read_only: true"
            ),
            "{yaml}"
        );
        assert!(
            yaml.contains("volumes:\n  ramekin-nix:\n    external: true"),
            "{yaml}"
        );
    }

    #[test]
    fn compose_without_named_volumes_has_no_top_level_volumes() {
        let yaml = compose(&session(&[], &[], &[]));
        assert!(!yaml.contains("external"), "{yaml}");
    }

    #[test]
    fn apple_mounts_named_volumes_with_v() {
        let volumes = [Volume {
            name: "ramekin-nix",
            target: "/nix",
            read_only: true,
        }];
        let session = Session {
            volumes: &volumes,
            ..session(&[], &[], &[])
        };
        let args = apple_run_args(&session).unwrap();
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-v" && w[1] == "ramekin-nix:/nix:ro"),
            "{args:?}"
        );
    }

    #[test]
    fn apple_oneshot_renders_a_detached_build() {
        let binds = [config::ResolvedMount {
            source: PathBuf::from("/host/repo"),
            target: "/workspace/x-1".into(),
            writable: false,
        }];
        let volumes = [Volume {
            name: "ramekin-nix",
            target: "/nix",
            read_only: false,
        }];
        let env = [config::EnvVar {
            name: "RAMEKIN_AGENT".into(),
            value: Some("pi".into()),
        }];
        let command = ["-c".to_string(), "true".to_string()];
        let args = apple_oneshot_args(&Oneshot {
            name: "ramekin-test-build",
            image: "ramekin-nix",
            entrypoint: "sh",
            command: &command,
            binds: &binds,
            volumes: &volumes,
            env: &env,
        })
        .unwrap();
        assert_eq!(
            args,
            [
                "run",
                "--rm",
                "--name",
                "ramekin-test-build",
                "--entrypoint",
                "sh",
                "--memory",
                "4G",
                "-v",
                "/host/repo:/workspace/x-1:ro",
                "-v",
                "ramekin-nix:/nix",
                "-e",
                "RAMEKIN_AGENT=pi",
                "ramekin-nix",
                "-c",
                "true",
            ]
        );
    }

    #[test]
    fn apple_volume_users_finds_containers_by_volume_name_or_image() {
        let json = r#"[
          {"configuration": {"id": "ramekin-a", "mounts": [
            {"type": {"volume": {"name": "ramekin-nix"}}, "destination": "/nix"}]}},
          {"configuration": {"id": "ramekin-b", "mounts": [
            {"source": "/Users/x/Library/Application Support/com.apple.container/volumes/ramekin-nix/volume.img"}]}},
          {"configuration": {"id": "ramekin-nix", "mounts": []}},
          {"configuration": {"id": "other", "mounts": [{"source": "/Users/x/src"}]}}
        ]"#;
        assert_eq!(
            apple_volume_users(json, "ramekin-nix").unwrap(),
            ["ramekin-a", "ramekin-b"]
        );
        assert!(apple_volume_users("[]", "ramekin-nix").unwrap().is_empty());
    }

    #[test]
    fn docker_oneshot_quotes_bind_paths_and_mounts_volumes() {
        let binds = [config::ResolvedMount {
            source: PathBuf::from("/host/a,b \"c\""),
            target: "/workspace/x-1".into(),
            writable: false,
        }];
        let volumes = [Volume {
            name: "ramekin-nix",
            target: "/nix",
            read_only: false,
        }];
        let env = [config::EnvVar {
            name: "RAMEKIN_AGENT".into(),
            value: Some("pi".into()),
        }];
        let command = ["-c".to_string(), "true".to_string()];
        let args = docker_oneshot_args(&Oneshot {
            name: "ramekin-test-build",
            image: "ramekin-nix",
            entrypoint: "sh",
            command: &command,
            binds: &binds,
            volumes: &volumes,
            env: &env,
        })
        .unwrap();
        assert_eq!(
            args,
            [
                "run",
                "--rm",
                "--name",
                "ramekin-test-build",
                "--entrypoint",
                "sh",
                "--mount",
                r#"type=bind,"source=/host/a,b ""c""","target=/workspace/x-1",readonly"#,
                "--mount",
                "type=volume,source=ramekin-nix,target=/nix",
                "-e",
                "RAMEKIN_AGENT=pi",
                "ramekin-nix",
                "-c",
                "true",
            ]
        );
    }

    #[test]
    fn toolchain_names_round_trip() {
        for toolchain in [Toolchain::Dockerfile, Toolchain::Nix] {
            assert_eq!(
                toolchain.to_string().parse::<Toolchain>().unwrap(),
                toolchain
            );
        }
        assert!("apt".parse::<Toolchain>().is_err());
    }

    #[test]
    fn runtime_names_round_trip() {
        for runtime in [Runtime::Docker, Runtime::Apple] {
            assert_eq!(runtime.name().parse::<Runtime>().unwrap(), runtime);
        }
        let err = "podman".parse::<Runtime>().unwrap_err();
        assert!(err.to_string().contains("podman"), "{err}");
    }

    #[test]
    fn apple_run_renders_a_foreground_session() {
        let binds = [
            config::ResolvedMount {
                source: PathBuf::from("/host/repo"),
                target: "/workspace/slug".into(),
                writable: true,
            },
            config::ResolvedMount {
                source: PathBuf::from("/host/state.json"),
                target: "/root/.claude.json".into(),
                writable: false,
            },
        ];
        let foo = config::EnvVar {
            name: "FOO".into(),
            value: Some("bar".into()),
        };
        let token = config::EnvVar {
            name: "GITHUB_TOKEN".into(),
            value: None,
        };
        let env = [
            config::ScopedValue {
                scope: config::Scope::User,
                value: &foo,
            },
            config::ScopedValue {
                scope: config::Scope::User,
                value: &token,
            },
        ];
        let command = ["--append-system-prompt".to_string(), "/p.md".to_string()];
        let mut session = session(&binds, &[], &env);
        session.command = &command;

        let args = apple_run_args(&session).unwrap();
        assert_eq!(
            args,
            [
                "run",
                "-it",
                "--rm",
                "--name",
                "ramekin-test",
                "--memory",
                "4G",
                "--workdir",
                "/workspace/x-1",
                "--entrypoint",
                "pi",
                "-v",
                "/host/repo:/workspace/slug",
                "-v",
                "/host/state.json:/root/.claude.json:ro",
                "-e",
                "FOO=bar",
                "-e",
                "GITHUB_TOKEN",
                "ramekin-agent",
                "--append-system-prompt",
                "/p.md",
            ]
        );
    }

    #[test]
    fn apple_masks_use_the_runtimes_own_flags() {
        let masks = [
            Mask {
                target: "/workspace/slug/.envrc".into(),
                over_dir: false,
                writable: false,
            },
            Mask {
                target: "/workspace/slug/secrets".into(),
                over_dir: true,
                writable: false,
            },
            Mask {
                target: "/workspace/slug/node_modules".into(),
                over_dir: true,
                writable: true,
            },
        ];
        let args = apple_run_args(&session(&[], &masks, &[]))
            .unwrap()
            .join(" ");
        assert!(
            args.contains("--masked-path /workspace/slug/.envrc"),
            "{args}"
        );
        assert!(
            args.contains("--masked-path /workspace/slug/secrets"),
            "{args}"
        );
        assert!(
            args.contains("--tmpfs /workspace/slug/node_modules"),
            "{args}"
        );
        assert!(!args.contains("/dev/null"), "{args}");
    }

    #[test]
    fn apple_run_rejects_a_colon_in_a_mount_path() {
        let binds = [config::ResolvedMount {
            source: PathBuf::from("/host/a:b"),
            target: "/a".into(),
            writable: false,
        }];
        let err = apple_run_args(&session(&binds, &[], &[])).unwrap_err();
        assert!(err.to_string().contains("/host/a:b"), "{err}");
    }
}
