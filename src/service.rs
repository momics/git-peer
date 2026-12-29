use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tempfile::NamedTempFile;
use tokio::time::{Instant, sleep, timeout};

use crate::{config, net};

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
                    session: config::data_dir().join(format!("{LABEL}.plist")),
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

    fn start(&self, enable: bool) -> Result<()> {
        match self {
            Self::Systemd { unit } => {
                if write_definition(unit, &systemd_unit)? {
                    checked(
                        Self::systemctl(&["daemon-reload"])?,
                        "reload systemd user units",
                    )?;
                }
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
                    .arg(config::data_dir().join("service.log"))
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

pub async fn run(action: &str) -> Result<()> {
    if matches!(action, "start" | "status")
        && let Ok((key, repos)) = readiness().await
    {
        print_ready(&key, repos);
        return Ok(());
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
            let started = Instant::now();
            loop {
                if let Ok((key, repos)) = readiness().await {
                    print_ready(&key, repos);
                    return Ok(());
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
        "stop" | "uninstall" => {
            manager.stop(action == "uninstall")?;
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

async fn readiness() -> Result<(String, usize)> {
    timeout(Duration::from_secs(2), net::readiness())
        .await
        .context("wait for git-peer readiness")?
}

fn print_ready(key: &str, repos: usize) {
    println!("ready {key} {repos}");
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

fn write_definition(path: &Path, generate: &dyn Fn() -> Result<String>) -> Result<bool> {
    if path.try_exists()? {
        return Ok(false);
    }
    let definition = generate()?;
    let dir = path.parent().context("service directory is missing")?;
    fs::create_dir_all(dir)?;
    let mut file = NamedTempFile::new_in(dir)?;
    file.write_all(definition.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .with_context(|| format!("create {}", path.display()))?;
    Ok(true)
}

fn as_utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("non-UTF-8 service path {}", path.display()))
}

fn service_settings() -> Result<(PathBuf, [(&'static str, PathBuf); 3])> {
    let executable = env::current_exe().context("resolve the git-peer executable")?;
    let executable_dir = executable
        .parent()
        .context("executable directory is missing")?;
    let cwd = env::current_dir()?;
    let path = env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin:/usr/sbin:/sbin".into());
    let mut entries = vec![executable_dir.to_path_buf()];
    for entry in env::split_paths(&path).filter(|entry| !entry.as_os_str().is_empty()) {
        let entry = cwd.join(entry);
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    let config_dir = config::config_dir();
    let data_dir = config::data_dir();
    ensure!(
        config_dir.is_absolute() && data_dir.is_absolute(),
        "git-peer config and data paths must be absolute"
    );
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
        ("PATH", env::join_paths(entries)?.into()),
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
