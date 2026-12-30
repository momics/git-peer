use std::ffi::OsStr;
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::{Link, config, diagnostics::Diagnostic, ui};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ExpectedMode {
    Inbox,
    Direct,
}

impl ExpectedMode {
    fn option(self) -> &'static str {
        match self {
            Self::Inbox => "--push",
            Self::Direct => "--write",
        }
    }

    fn destination(self) -> &'static str {
        match self {
            Self::Inbox => "the inbox on the host",
            Self::Direct => "the host’s bare repository",
        }
    }
}

fn setting(remote: &str) -> Result<String> {
    config::validate_name(remote).context("use a named Git remote for peer push")?;
    Ok(format!("remote.{remote}.git-peer-push"))
}

fn identity(link: &Link) -> Result<String> {
    let repo = link
        .repo
        .as_deref()
        .context("push URL must name a repository")?;
    Ok(format!("{}/{repo}", link.key))
}

fn git(directory: Option<&Path>) -> Command {
    let mut command = Command::new("git");
    if let Some(directory) = directory {
        command.current_dir(directory);
        for (name, _) in std::env::vars_os() {
            if name.as_encoded_bytes().starts_with(b"GIT_") {
                command.env_remove(name);
            }
        }
        command.env("GIT_OPTIONAL_LOCKS", "0");
    }
    command
}

fn read_setting(directory: Option<&Path>, setting: &str) -> Result<Option<String>> {
    let response = git(directory)
        .args(["config", "--local", "--get-all", setting])
        .output()
        .context("read the local Git push destination")?;
    if response.status.code() == Some(1) && response.stdout.is_empty() && response.stderr.is_empty()
    {
        return Ok(None);
    }
    ensure!(
        response.status.success(),
        "could not read the local Git configuration"
    );
    let value = String::from_utf8(response.stdout)?;
    let value = value
        .strip_suffix('\n')
        .context("invalid stored push destination")?;
    ensure!(
        !value.contains('\n'),
        "multiple push destinations are configured"
    );
    Ok(Some(value.to_owned()))
}

fn push_url(directory: Option<&Path>, remote: &str) -> Result<String> {
    let response = git(directory)
        .args(["remote", "get-url", "--push", "--all", remote])
        .output()
        .context("read the Git remote push URL")?;
    ensure!(
        response.status.success(),
        "could not find the named Git remote in this checkout"
    );
    let value = String::from_utf8(response.stdout)?;
    let mut urls = value.lines();
    let url = urls.next().context("remote has no push URL")?;
    ensure!(
        urls.next().is_none(),
        "configure exactly one push URL for this remote"
    );
    Ok(url.to_owned())
}

fn with_pin_lock<T>(directory: Option<&Path>, update: impl FnOnce() -> Result<T>) -> Result<T> {
    let response = git(directory)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .context("locate the shared Git configuration")?;
    ensure!(
        response.status.success(),
        "could not locate the shared Git configuration"
    );
    let directory = response
        .stdout
        .strip_suffix(b"\n")
        .context("invalid path to the shared Git directory")?;
    let directory = Path::new(OsStr::from_bytes(directory));
    ensure!(
        directory.is_absolute(),
        "invalid path to the shared Git directory"
    );
    let _lock = config::lock(directory, "git-peer-push.lock")?;
    update()
}

fn write_setting(directory: Option<&Path>, name: &str, value: &str) -> Result<()> {
    let status = git(directory)
        .args(["config", "--local", "--replace-all", name, value])
        .status()
        .context("save the local Git push destination")?;
    ensure!(
        status.success(),
        "could not save the local Git push destination"
    );
    Ok(())
}

pub fn pin(remote: &str, mode: ExpectedMode, yes: bool) -> Result<()> {
    let directory = None;
    let name = setting(remote)?;
    let link = Link::parse(&push_url(directory, remote)?)?;
    let target = identity(&link)?;
    let value = format!("{} {target}", mode.option());
    let previous = read_setting(directory, &name)?;
    if previous.as_deref() == Some(&value) {
        println!(
            "{} already pushes to {}.",
            ui::escaped(remote),
            mode.destination()
        );
        return Ok(());
    }
    if previous.is_some() && !yes {
        ensure!(
            io::stdin().is_terminal() && io::stderr().is_terminal(),
            "to change the confirmed push destination, rerun with --yes"
        );
        eprint!(
            "Change {} to push to {}? [y/N] ",
            ui::escaped(remote),
            mode.destination()
        );
        io::stderr().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes" | "YES") {
            bail!("push destination was kept");
        }
    }
    with_pin_lock(directory, || {
        ensure!(
            identity(&Link::parse(&push_url(directory, remote)?)?)? == target
                && read_setting(directory, &name)? == previous,
            "the remote or its confirmed push destination changed; rerun git peer push-mode"
        );
        write_setting(directory, &name, &value)
    })?;
    println!(
        "{} is configured to push to {}.",
        ui::escaped(remote),
        mode.destination()
    );
    Ok(())
}

pub fn expected(remote: &str, link: &Link) -> Result<Option<ExpectedMode>> {
    expected_at(None, remote, link)
}

fn expected_at(
    directory: Option<&Path>,
    remote: &str,
    link: &Link,
) -> Result<Option<ExpectedMode>> {
    let hint = format!(
        "Confirm with the host, then run git peer push-mode {} --push or --write.",
        ui::shell_quote(remote)
    );
    let name = setting(remote).map_err(|_| {
        Diagnostic::new("native push requires a named Git remote")
            .hint("Configure a Git remote with git peer add before enabling push.")
    })?;
    let actual = identity(link)?;
    if identity(&Link::parse(&push_url(directory, remote)?)?)? != actual {
        return Err(Diagnostic::new("the remote push URL changed")
            .hint(hint)
            .into());
    }
    let value = read_setting(directory, &name)?;
    if value.is_none() {
        return Ok(None);
    }
    let Some((mode, target)) = value.as_deref().and_then(|value| value.split_once(' ')) else {
        return Err(Diagnostic::new("the stored push destination is invalid")
            .hint(hint)
            .into());
    };
    if target != actual {
        return Err(
            Diagnostic::new("the remote push URL changed after confirmation")
                .hint(hint)
                .into(),
        );
    }
    match mode {
        "--push" => Ok(Some(ExpectedMode::Inbox)),
        "--write" => Ok(Some(ExpectedMode::Direct)),
        _ => Err(Diagnostic::new("the stored push destination is invalid")
            .hint(hint)
            .into()),
    }
}

#[cfg(feature = "web-ui")]
pub fn web_expected(directory: &Path, remote: &str, link: &Link) -> Result<Option<ExpectedMode>> {
    expected_at(Some(directory), remote, link)
}

#[cfg(feature = "web-ui")]
pub fn web_pin(directory: &Path, remote: &str, url: &str, mode: ExpectedMode) -> Result<()> {
    let directory = Some(directory);
    let name = setting(remote)?;
    let target = identity(&Link::parse(url)?)?;
    with_pin_lock(directory, || {
        ensure!(
            push_url(directory, remote)? == url,
            "the remote push URL changed; refresh the repository before confirming"
        );
        let value = format!("{} {target}", mode.option());
        write_setting(directory, &name, &value)
    })
}

pub fn confirm(remote: &str, link: &Link, mode: ExpectedMode) -> Result<()> {
    let directory = None;
    with_pin_lock(directory, || {
        match expected(remote, link)? {
        Some(previous) if previous == mode => Ok(()),
        Some(_) => Err(Diagnostic::new("the host granted a different push destination")
            .hint(format!(
                "Confirm the intended destination with the host, then run git peer push-mode {} {}.",
                ui::shell_quote(remote),
                mode.option(),
            ))
            .into()),
        None => write_setting(
                directory,
            &setting(remote)?,
            &format!("{} {}", mode.option(), identity(link)?),
        ),
    }
    })
}
