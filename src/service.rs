use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tempfile::NamedTempFile;
use tokio::time::{Instant, sleep, timeout};

use crate::diagnostics::Diagnostic;
use crate::{config, net, ui};

const UNIT: &str = "git-peer.service";
const LABEL: &str = "org.git-peer.service";
const READY_TIMEOUT: Duration = Duration::from_secs(30);

enum Manager {
    Systemd {
        unit: PathBuf,
    },
    Launchd {
        permanent: PathBuf,
        session: PathBuf,
        domain: String,
    },
}

impl Manager {
    fn new() -> Result<Self> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is unset")?;
        ensure!(home.is_absolute(), "HOME must be an absolute path");
        match env::consts::OS {
            "linux" => {
                let output = Self::systemctl(&["show-environment"])?;
                let manager_env = checked(output, "read the systemd user environment")?;
                let config_root = manager_env
                    .lines()
                    .find_map(|line| line.strip_prefix("XDG_CONFIG_HOME="))
                    .map(PathBuf::from)
                    .filter(|root| root.is_absolute())
                    .unwrap_or_else(|| home.join(".config"));
                Ok(Self::Systemd {
                    unit: config_root.join("systemd/user").join(UNIT),
                })
            }
            "macos" => {
                let user = checked(Command::new("id").arg("-u").output()?, "resolve user ID")?;
                Ok(Self::Launchd {
                    permanent: home
                        .join("Library/LaunchAgents")
                        .join(format!("{LABEL}.plist")),
                    session: config::data_dir()?.join(format!("{LABEL}.plist")),
                    domain: format!("gui/{}", user.trim()),
                })
            }
            os => bail!("background services are unsupported on {os}; use git peer serve"),
        }
    }

    fn systemctl(args: &[&str]) -> Result<Output> {
        Command::new("systemctl")
            .arg("--user")
            .args(args)
            .output()
            .context("run systemctl --user")
    }

    fn launchctl(args: &[&str]) -> Result<Output> {
        Command::new("launchctl")
            .args(args)
            .output()
            .context("run launchctl")
    }

    fn lock(&self) -> Result<File> {
        let definition = match self {
            Self::Systemd { unit } => unit,
            Self::Launchd { permanent, .. } => permanent,
        };
        let dir = definition
            .parent()
            .context("service directory is missing")?;
        fs::create_dir_all(dir)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(".git-peer.lock"))?;
        fs2::FileExt::lock_exclusive(&file).context("lock git-peer service management")?;
        Ok(file)
    }

    fn state(&self) -> Result<String> {
        match self {
            Self::Systemd { .. } => {
                let output = Self::systemctl(&["show", UNIT, "--property=ActiveState", "--value"])?;
                let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if !state.is_empty() {
                    return Ok(state);
                }
                checked(output, "read git-peer systemd status")
            }
            Self::Launchd { domain, .. } => {
                let output = Self::launchctl(&["print", &format!("{domain}/{LABEL}")])?;
                if !output.status.success() {
                    return Ok("inactive".into());
                }
                let description = String::from_utf8_lossy(&output.stdout);
                let state = description
                    .lines()
                    .find_map(|line| line.trim().strip_prefix("state = "));
                if state == Some("running") {
                    return Ok("active".into());
                }
                if matches!(state, Some("spawn scheduled" | "starting")) {
                    return Ok("activating".into());
                }
                let failure = description.lines().any(|line| {
                    line.trim()
                        .strip_prefix("last exit code = ")
                        .and_then(|code| code.parse::<i32>().ok())
                        .is_some_and(|code| code != 0)
                });
                Ok(if failure { "failed" } else { "inactive" }.into())
            }
        }
    }

    fn autostart(&self) -> &'static str {
        match self {
            Self::Systemd { .. } => {
                let Ok(output) = Self::systemctl(&["is-enabled", UNIT]) else {
                    return "unknown";
                };
                match String::from_utf8_lossy(&output.stdout).trim() {
                    "enabled" => "enabled",
                    "enabled-runtime" | "disabled" | "static" | "masked" | "not-found" => {
                        "disabled"
                    }
                    _ => "unknown",
                }
            }
            Self::Launchd {
                domain, permanent, ..
            } => {
                let Ok(output) = Self::launchctl(&["print-disabled", domain]) else {
                    return "unknown";
                };
                if !output.status.success() {
                    return "unknown";
                }
                match permanent.try_exists() {
                    Ok(false) => "disabled",
                    Ok(true) => {
                        let disabled =
                            String::from_utf8_lossy(&output.stdout).lines().any(|line| {
                                line.trim()
                                    .strip_prefix(&format!("\"{LABEL}\" => "))
                                    .is_some_and(|value| matches!(value, "disabled" | "true"))
                            });
                        if disabled { "disabled" } else { "enabled" }
                    }
                    Err(_) => "unknown",
                }
            }
        }
    }

    fn log_hint(&self) -> String {
        match self {
            Self::Systemd { .. } => format!("journalctl --user -u {UNIT}"),
            Self::Launchd { .. } => config::data_dir()
                .ok()
                .map(|dir| {
                    format!(
                        "tail -n 40 {}",
                        ui::shell_quote(&dir.join("service.log").to_string_lossy())
                    )
                })
                .unwrap_or_else(|| "git peer config path".into()),
        }
    }

    fn managed_executable(&self, listener: u32) -> Result<Option<PathBuf>> {
        let program = match self {
            Self::Systemd { .. } => {
                let output = Self::systemctl(&["show", UNIT, "--property=MainPID", "--value"])?;
                let pid = checked(output, "read the git-peer service PID")?;
                if pid.trim().parse::<u32>().ok() != Some(listener) {
                    return Ok(None);
                }
                // argv retains the installed path after the running executable is replaced.
                let args = fs::read(format!("/proc/{listener}/cmdline"))?;
                let mut args = args.split(|byte| *byte == 0);
                let program = args.next().unwrap_or_default();
                if args.next() != Some(b"serve".as_slice()) {
                    return Ok(None);
                }
                PathBuf::from(std::ffi::OsStr::from_bytes(program))
            }
            Self::Launchd { domain, .. } => {
                let output = Self::launchctl(&["print", &format!("{domain}/{LABEL}")])?;
                if !output.status.success() {
                    return Ok(None);
                }
                let description = checked(output, "read the git-peer launch agent")?;
                let property = |name| {
                    description
                        .lines()
                        .find_map(|line| line.trim().strip_prefix(name))
                };
                if property("state = ") != Some("running")
                    || property("pid = ").and_then(|pid| pid.parse().ok()) != Some(listener)
                {
                    return Ok(None);
                }
                let Some(program) = property("program = ").or_else(|| {
                    // launchd may expose only the argument list when Program is omitted.
                    let mut lines = description.lines().map(str::trim);
                    lines.find(|line| *line == "arguments = {")?;
                    lines.next()
                }) else {
                    return Ok(None);
                };
                PathBuf::from(program)
            }
        };
        Ok(Some(program))
    }

    fn restart(&self) -> Result<()> {
        let output = match self {
            Self::Systemd { .. } => Self::systemctl(&["try-restart", UNIT])?,
            Self::Launchd { domain, .. } => {
                Self::launchctl(&["kickstart", "-k", &format!("{domain}/{LABEL}")])?
            }
        };
        checked(output, "restart git-peer")?;
        Ok(())
    }

    fn start(&self, enable: bool) -> Result<()> {
        match self {
            Self::Systemd { unit } => {
                write_definition(unit, &systemd_unit)?;
                checked(
                    Self::systemctl(&["daemon-reload"])?,
                    "reload systemd user units",
                )?;
                if enable {
                    checked(
                        Self::systemctl(&["enable", UNIT])?,
                        "enable git-peer at login",
                    )?;
                }
                checked(Self::systemctl(&["start", UNIT])?, "start git-peer")?;
            }
            Self::Launchd {
                permanent,
                session,
                domain,
            } => {
                let target = format!("{domain}/{LABEL}");
                let existing_job = Self::launchctl(&["print", &target])?.status.success();
                let promote = enable && !permanent.exists() && existing_job;
                let definition = if enable || permanent.exists() {
                    permanent
                } else {
                    session
                };
                write_definition(definition, &launchd_plist)?;
                if promote {
                    checked(
                        Self::launchctl(&["bootout", &target])?,
                        "stop the on-demand git-peer job",
                    )?;
                }
                if enable {
                    checked(
                        Self::launchctl(&["enable", &target])?,
                        "enable git-peer at login",
                    )?;
                }
                if !existing_job || promote {
                    checked(
                        Self::launchctl(&["bootstrap", domain, as_utf8(definition)?])?,
                        "register the git-peer launch agent",
                    )?;
                }
                if self.state()? != "active" {
                    checked(Self::launchctl(&["kickstart", &target])?, "start git-peer")?;
                }
                if enable {
                    remove_if_present(session)?;
                }
            }
        }
        Ok(())
    }

    fn stop(&self, unregister: bool) -> Result<()> {
        match self {
            Self::Systemd { unit } => {
                if self.state()? != "inactive" {
                    checked(Self::systemctl(&["stop", UNIT])?, "stop git-peer")?;
                }
                if unregister && unit.exists() {
                    checked(
                        Self::systemctl(&["disable", UNIT])?,
                        "disable git-peer at login",
                    )?;
                    remove_if_present(unit)?;
                    checked(
                        Self::systemctl(&["daemon-reload"])?,
                        "unregister the git-peer user unit",
                    )?;
                    let _ = Self::systemctl(&["reset-failed", UNIT]);
                }
            }
            Self::Launchd {
                permanent,
                session,
                domain,
            } => {
                let target = format!("{domain}/{LABEL}");
                if Self::launchctl(&["print", &target])?.status.success() {
                    checked(Self::launchctl(&["bootout", &target])?, "stop git-peer")?;
                }
                if unregister {
                    remove_if_present(permanent)?;
                    remove_if_present(session)?;
                }
            }
        }
        Ok(())
    }

    fn diagnostics(&self) -> Result<String> {
        match self {
            Self::Systemd { .. } => {
                let output = Command::new("journalctl")
                    .args(["--user", "--unit", UNIT, "--lines", "12", "--no-pager"])
                    .output()
                    .context("read the git-peer user journal")?;
                checked(output, "read the git-peer user journal")
            }
            Self::Launchd { .. } => {
                let output = Command::new("tail")
                    .args(["-n", "12"])
                    .arg(config::data_dir()?.join("service.log"))
                    .output()
                    .context("read the git-peer launch agent log")?;
                checked(output, "read the git-peer launch agent log")
            }
        }
    }

    fn wait_error(&self, summary: &str) -> anyhow::Error {
        match self.diagnostics() {
            Ok(log) if !log.trim().is_empty() => anyhow::anyhow!("{summary}\n{}", log.trim()),
            _ => anyhow::anyhow!("{summary}"),
        }
    }
}

pub fn autostart_state() -> &'static str {
    Manager::new().map_or("unknown", |manager| manager.autostart())
}

#[derive(serde::Serialize)]
pub struct Status {
    pub state: &'static str,
    pub ready: bool,
    pub managed: Option<bool>,
    pub autostart: &'static str,
    pub public_key: Option<String>,
}

pub async fn local_status() -> Status {
    let manager = Manager::new().ok();
    let manager_state = manager.as_ref().and_then(|manager| manager.state().ok());
    let listener = listener_status().await.ok();
    let ready = matches!(listener, Some((_, net::Readiness::Ready { .. })));
    let managed = listener
        .as_ref()
        .and_then(|(pid, _)| *pid)
        .zip(manager.as_ref())
        .and_then(|(pid, manager)| manager.managed_executable(pid).ok())
        .map(|program| program.is_some());
    let state = match (&listener, manager_state.as_deref()) {
        (Some((_, net::Readiness::ConfigurationError(_))), _) => "configuration_error",
        (_, _) if ready => "running",
        (_, Some("failed")) => "failed",
        (_, Some("activating")) => "starting",
        (_, Some("active")) => "not_ready",
        (_, Some("inactive")) => "stopped",
        (_, _) => "unknown",
    };
    Status {
        state,
        ready,
        managed,
        autostart: manager.as_ref().map_or("unknown", Manager::autostart),
        public_key: match listener {
            Some((_, net::Readiness::Ready { key, .. })) => Some(key),
            _ => None,
        },
    }
}

pub async fn status_json() -> Result<()> {
    let Status {
        state,
        ready,
        managed,
        autostart,
        public_key,
    } = local_status().await;
    let config = config::load()?;
    let key = match public_key {
        Some(key) => Some(key),
        None => config::existing_secret()?.map(|key| key.public().to_string()),
    };
    let repositories = config
        .repos
        .iter()
        .map(|(name, repo)| {
            let state = match ui::repo_state(repo) {
                ui::RepoState::Available => "available",
                ui::RepoState::Unpinned => "unpinned",
                ui::RepoState::Unavailable => "unavailable",
            };
            serde_json::json!({"name": name, "state": state, "readers": repo.read.len()})
        })
        .collect::<Vec<_>>();
    println!(
        "{}",
        serde_json::json!({
            "state": state,
            "ready": ready,
            "managed": managed,
            "autostart": autostart,
            "identity": config.identity.name,
            "public_key": key,
            "repositories": repositories,
            "peers": config.peers.len(),
        })
    );
    Ok(())
}

pub async fn status_interactive() -> Result<()> {
    let manager = Manager::new().ok();
    let state = manager.as_ref().and_then(|manager| manager.state().ok());
    let listener = listener_status().await.ok();
    let ready = matches!(listener, Some((_, net::Readiness::Ready { .. })));
    let foreground = ready && state.as_deref() == Some("inactive");
    let managed = listener
        .as_ref()
        .and_then(|(pid, _)| *pid)
        .zip(manager.as_ref())
        .is_some_and(|(pid, manager)| {
            manager
                .managed_executable(pid)
                .is_ok_and(|program| program.is_some())
        });
    let label = match (&listener, state.as_deref()) {
        (Some((_, net::Readiness::ConfigurationError(_))), _) => {
            "Running · configuration needs attention"
        }
        (_, _) if managed && ready => "Running · managed service",
        (_, _) if foreground => "Running · foreground listener",
        (_, _) if ready => "Running · local listener",
        (_, Some("failed")) => "Service failed",
        (_, Some("activating")) => "Service starting",
        (_, Some("active")) => "Service running · listener unavailable",
        (_, Some("inactive")) => "Stopped",
        (_, _) => "Service state unavailable",
    };
    ui::status_heading(label, ready);
    let config = config::load()?;
    if matches!(listener, Some((_, net::Readiness::ConfigurationError(_)))) {
        let path = config::config_path()?;
        return Err(Diagnostic::new(format!(
            "The listener could not load {}.",
            ui::display_path(&path)
        ))
        .hint("git peer config edit")
        .into());
    }
    println!();
    if config.repos.is_empty() {
        println!("You're not sharing any repositories yet.\n");
    }
    if let Some(name) = config.identity.name.as_deref() {
        println!("  Identity       {}", ui::escaped(name));
    }
    if let Some((_, net::Readiness::Ready { key, .. })) = listener {
        println!("  Public key     {}", ui::short_key(&key));
    }
    println!(
        "  Autostart      {}",
        manager.as_ref().map_or("unknown", Manager::autostart),
    );
    println!("  Peers          {} saved", config.peers.len());

    let mut available = 0;
    let mut sharing = 0;
    let mut attention = None;
    let mut rows = Vec::new();
    for (name, repo) in &config.repos {
        let repos_state = ui::repo_state(repo);
        let label = match repos_state {
            ui::RepoState::Unpinned => {
                attention.get_or_insert((name, repo, true));
                "needs confirmation"
            }
            ui::RepoState::Unavailable => {
                attention.get_or_insert((name, repo, false));
                "unavailable"
            }
            ui::RepoState::Available => {
                available += 1;
                if repo.read.is_empty() {
                    "no readers"
                } else if ready {
                    sharing += 1;
                    "sharing"
                } else {
                    "listener unavailable"
                }
            }
        };
        rows.push([ui::escaped(name), ui::readers(&config, repo), label.into()]);
    }
    println!(
        "  Repositories   {available} available, {} needs attention",
        config.repos.len() - available
    );
    if !rows.is_empty() {
        println!();
        ui::table(["REPOSITORY", "READERS", "STATE"], &rows);
    }
    println!();
    match (state.as_deref(), ready, manager.as_ref()) {
        (Some("failed" | "active" | "activating"), false, Some(manager)) => {
            println!("Check the local service log.");
            ui::command(&manager.log_hint());
        }
        (Some("inactive"), false, _) => {
            println!("Start the background listener or serve in the foreground.");
            ui::command("git peer start");
            ui::command("git peer serve");
        }
        (_, false, _) => {
            println!("The service manager is unavailable. You can serve in the foreground.");
            ui::command("git peer serve");
        }
        (_, true, _) if rows.is_empty() => {
            println!("Register a checkout to get started.");
            ui::command(&ui::repo_add_command());
        }
        (_, true, _) if attention.is_some() => {
            if let Some((name, repo, true)) = attention {
                println!(
                    "Verify the checkout at {} before confirming {}.",
                    ui::display_path(&repo.path),
                    ui::escaped(name)
                );
                ui::command("git peer repo list");
                ui::command(&format!("git peer repo pin {}", ui::shell_quote(name)));
            } else if let Some((name, repo, false)) = attention {
                println!(
                    "Inspect the registered checkout for {} at {}.",
                    ui::escaped(name),
                    ui::display_path(&repo.path)
                );
                ui::command("git peer repo list");
            }
        }
        (_, true, _) if sharing == 0 => {
            println!(
                "Nobody has read access. Ask a teammate for their git peer id link, then grant access."
            );
            if let Some(name) = config.repos.keys().next() {
                ui::command(&format!(
                    "git peer admit '<peer-link>' {}",
                    ui::shell_quote(name)
                ));
            }
        }
        _ => println!("The listener is ready for authorized readers on this machine."),
    }
    Ok(())
}

pub async fn stop_interactive(quiet: bool) -> Result<()> {
    let manager = Manager::new()?;
    let _lock = manager.lock()?;
    manager.stop(false)?;
    if listener_status().await.is_ok() {
        println!(
            "The foreground listener is still running. Press Ctrl-C in its terminal to stop it."
        );
    } else if !quiet {
        println!("Background service stopped.");
    }
    Ok(())
}

pub async fn run(action: &str, quiet: bool) -> Result<()> {
    if matches!(action, "start" | "status")
        && let Ok(state) = readiness().await
    {
        return print_ready(state, quiet && action != "status");
    }

    let manager = Manager::new()?;
    if action == "status" {
        return match manager.state()?.as_str() {
            "inactive" => {
                println!("stopped");
                Ok(())
            }
            "failed" => Err(manager.wait_error("git-peer service failed")),
            _ => Err(manager.wait_error("git-peer service is running but not ready")),
        };
    }

    let _lock = manager.lock()?;
    match action {
        "start" | "install" => {
            if readiness().await.is_ok() && manager.state()? != "active" {
                ensure!(
                    action == "start",
                    "a foreground listener is running; stop it before installing the service"
                );
            } else {
                manager.start(action == "install")?;
            }
            return print_ready(wait_ready(&manager, None).await?, quiet);
        }
        "stop" | "uninstall" => {
            manager.stop(action == "uninstall")?;
            if quiet {
                return Ok(());
            }
            if action == "uninstall" {
                println!("unregistered");
            } else {
                println!("stopped");
            }
        }
        _ => bail!("unknown service operation {action}"),
    }
    Ok(())
}

pub async fn restart_after_upgrade(executable: &Path) -> Result<()> {
    restart_installed_service(executable).await.context(
        "the upgrade is installed. Check `git peer status`, then use `git peer stop` and `git peer start` to recover the managed service",
    )
}

async fn restart_installed_service(executable: &Path) -> Result<()> {
    let listener = match listener_status().await {
        Ok((Some(pid), _)) => pid,
        Ok((None, _)) => {
            eprintln!(
                "The listener is still running. Restart it manually to use the upgraded version."
            );
            return Ok(());
        }
        Err(error)
            if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                )
            }) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let manager = match Manager::new() {
        Ok(manager) => manager,
        Err(_) => {
            eprintln!(
                "The listener is still running. Restart it manually to use the upgraded version."
            );
            return Ok(());
        }
    };
    let Some(managed) = manager.managed_executable(listener)? else {
        eprintln!(
            "The listener is still running. Restart it manually to use the upgraded version."
        );
        return Ok(());
    };
    if managed.canonicalize().ok().as_ref() != Some(&executable.canonicalize()?) {
        eprintln!("The listener uses another executable. Restart it manually if needed.");
        return Ok(());
    }
    let _lock = manager.lock()?;
    if !matches!(listener_status().await, Ok((Some(pid), _)) if pid == listener)
        || manager.managed_executable(listener)?.as_ref() != Some(&managed)
    {
        return Ok(());
    }
    manager.restart()?;
    print_ready(wait_ready(&manager, Some(listener)).await?, false)
}

async fn listener_status() -> Result<(Option<u32>, net::Readiness)> {
    timeout(Duration::from_secs(2), net::listener_status())
        .await
        .context("wait for git-peer readiness")?
}

async fn wait_ready(manager: &Manager, previous_pid: Option<u32>) -> Result<net::Readiness> {
    let started = Instant::now();
    loop {
        if let Ok((pid, state)) = listener_status().await {
            if let Some(previous_pid) = previous_pid {
                if let Some(pid) = pid
                    && pid != previous_pid
                    && manager.managed_executable(pid)?.is_some()
                {
                    return Ok(state);
                }
            } else {
                return Ok(state);
            }
        }
        let state = manager.state()?;
        let elapsed = started.elapsed();
        if state == "failed"
            || (state == "inactive" && elapsed >= Duration::from_secs(1))
            || elapsed >= READY_TIMEOUT
        {
            return Err(manager.wait_error("git-peer service did not become ready"));
        }
        sleep(Duration::from_millis(250)).await;
    }
}

async fn readiness() -> Result<net::Readiness> {
    timeout(Duration::from_secs(2), net::readiness())
        .await
        .context("wait for git-peer readiness")?
}

fn print_ready(readiness: net::Readiness, quiet: bool) -> Result<()> {
    match readiness {
        net::Readiness::Ready { key, repositories } if !quiet => {
            println!("ready {key} {repositories}")
        }
        net::Readiness::Ready { .. } => {}
        net::Readiness::ConfigurationError(message) => bail!("{message}"),
    }
    Ok(())
}

fn checked(output: Output, action: &str) -> Result<String> {
    if !output.status.success() {
        let lines = String::from_utf8_lossy(&output.stderr);
        bail!("{action}: {} {}", output.status, lines.trim());
    }
    String::from_utf8(output.stdout).with_context(|| format!("{action}: output was not UTF-8"))
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

fn write_definition(path: &Path, generate: &dyn Fn() -> Result<String>) -> Result<()> {
    if path.try_exists()? {
        return Ok(());
    }
    let definition = generate()?;
    let dir = path.parent().context("service directory is missing")?;
    fs::create_dir_all(dir)?;
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(definition.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .with_context(|| format!("create {}", path.display()))?;
    Ok(())
}

fn as_utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("non-UTF-8 service path {}", path.display()))
}

fn service_settings() -> Result<(PathBuf, [(&'static str, PathBuf); 4])> {
    let executable = env::current_exe().context("resolve the git-peer executable")?;
    let config_dir = config::config_dir()?;
    let data_dir = config::data_dir()?;
    let settings = [
        (
            "XDG_CONFIG_HOME",
            config_dir
                .parent()
                .context("XDG config root is missing")?
                .into(),
        ),
        (
            "XDG_DATA_HOME",
            data_dir
                .parent()
                .context("XDG data root is missing")?
                .into(),
        ),
        ("PATH", net::SYSTEM_PATH.into()),
        (net::GIT_EXECUTABLE_ENV, net::trusted_git()?),
    ];
    Ok((executable, settings))
}

fn systemd_unit() -> Result<String> {
    let (executable, settings) = service_settings()?;
    let program = systemd_quote(as_utf8(&executable)?);
    let mut unit = format!(
        "[Unit]\nDescription=Git peer listener\n\n[Service]\nType=exec\nExecStart=:{program} serve\n"
    );
    for (name, value) in settings {
        unit.push_str(&format!(
            "Environment={}\n",
            systemd_quote(&format!("{name}={}", as_utf8(&value)?))
        ));
    }
    unit.push_str("\n[Install]\nWantedBy=default.target\n");
    Ok(unit)
}

fn systemd_quote(value: &str) -> String {
    let value = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("\"{value}\"")
}

fn launchd_plist() -> Result<String> {
    let (executable, settings) = service_settings()?;
    let log_file = config::ensure_data_dir()?.join("service.log");
    let program = xml(as_utf8(&executable)?)?;
    let log = xml(as_utf8(&log_file)?)?;
    let mut plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
        <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
        <plist version=\"1.0\"><dict>\n\
        <key>Label</key><string>{LABEL}</string>\n\
        <key>ProgramArguments</key><array><string>{program}</string><string>serve</string></array>\n\
        <key>RunAtLoad</key><true/>\n\
        <key>StandardOutPath</key><string>{log}</string>\n\
        <key>StandardErrorPath</key><string>{log}</string>\n\
        <key>EnvironmentVariables</key><dict>\n"
    );
    for (key, value) in settings {
        plist.push_str(&format!(
            "<key>{key}</key><string>{}</string>\n",
            xml(as_utf8(&value)?)?
        ));
    }
    plist.push_str("</dict>\n</dict></plist>\n");
    Ok(plist)
}

fn xml(value: &str) -> Result<String> {
    ensure!(
        value.chars().all(|c| matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')),
        "service path contains characters unsupported by launchd XML"
    );
    Ok(value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\r', "&#13;"))
}
