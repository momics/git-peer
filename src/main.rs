mod activity;
mod activity_view;
mod cli;
mod completions;
mod config;
mod diagnostics;
mod doctor;
mod net;
mod prompts;
mod push;
mod push_client;
mod service;
mod sharing;
mod ui;
mod upgrade;
#[cfg(feature = "web-ui")]
mod web;
#[cfg(feature = "web-ui")]
mod webgit;
#[cfg(feature = "web-ui")]
mod webops;

use std::env;
use std::ffi::OsStr;
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail, ensure};
use clap::{CommandFactory, Parser};
use cli::{Action, Cli, ConfigAction, RepoAction};
use config::{Config, Permission, Repo, canonical_key, validate_name};
use diagnostics::Diagnostic;
use ui::Output as Display;

pub struct Link {
    pub key: String,
    pub repo: Option<String>,
    pub name: Option<String>,
}

impl Link {
    pub fn parse(value: &str) -> Result<Self> {
        let target = value
            .strip_prefix("git+iroh://")
            .context("expected a git+iroh:// share link")?;
        let authority_and_path = target.split(['?', '#']).next().unwrap_or_default();
        let (key, path) = authority_and_path
            .split_once('/')
            .unwrap_or((authority_and_path, ""));
        let unwrapped_key = key.trim_end_matches([' ', '\t', '\r', '\n']);
        let wrapped = key != unwrapped_key
            && authority_and_path.contains('/')
            && key[unwrapped_key.len()..].contains(['\r', '\n'])
            && unwrapped_key.len() == 64
            && unwrapped_key.bytes().all(|byte| byte.is_ascii_hexdigit());
        let canonical = canonical_key(if wrapped { unwrapped_key } else { key })?;
        let value = if wrapped {
            format!("git+iroh://{unwrapped_key}{}", &target[key.len()..]).into()
        } else {
            std::borrow::Cow::Borrowed(value)
        };
        ensure!(
            !value.bytes().any(|byte| byte.is_ascii_whitespace()),
            "unexpected whitespace in share link"
        );
        let repo = if path.is_empty() {
            None
        } else {
            validate_name(path)?;
            Some(path.to_owned())
        };

        let url = url::Url::parse(&value).context("invalid git+iroh share link")?;
        ensure!(
            url.fragment().is_none(),
            "share links cannot contain fragments"
        );
        let mut name = None;
        for (field, suggestion) in url.query_pairs() {
            ensure!(
                field == "name" && name.is_none(),
                "expected at most one name parameter"
            );
            validate_name(&suggestion)?;
            name = Some(suggestion.into_owned());
        }

        Ok(Self {
            key: canonical,
            repo,
            name,
        })
    }
}

fn share_link(key: &str, repo: Option<&str>, name: Option<&str>) -> String {
    let mut link = format!("git+iroh://{key}");
    if let Some(repo) = repo {
        link.push('/');
        link.push_str(repo);
    }
    if let Some(name) = name {
        link.push_str("?name=");
        link.push_str(name);
    }
    link
}

fn read_peer<'a>(
    config: &'a Config,
    label: &str,
    command_for: impl FnOnce(&str) -> String,
) -> Result<&'a str> {
    config.peers.get(label).map(String::as_str).ok_or_else(|| {
        let diagnostic = Diagnostic::new(format!("unknown peer {label:?}"));
        let diagnostic = if let Some(match_name) = config::suggest_name(label, config.peers.keys().map(String::as_str)) {
            diagnostic.hint(format!("Did you mean {match_name:?}?\n  {}", command_for(&match_name)))
        } else if config.peers.is_empty() {
            diagnostic.hint("Ask the peer to run git peer id, then save their verified link.\n  git peer add '<link>' --as alice")
        } else {
            diagnostic.hint("List your saved peers.\n  git peer list")
        };
        diagnostic.into()
    })
}

fn local_repo_error(config: &Config, name: &str, command: &str) -> Diagnostic {
    let diagnostic = Diagnostic::new(format!("unknown local repository {name:?}"));
    if let Some(match_name) = config::suggest_name(name, config.repos.keys().map(String::as_str)) {
        diagnostic.hint(format!(
            "Did you mean {match_name:?}?\n  {command} {match_name}"
        ))
    } else {
        diagnostic.hint("List registered repositories.\n  git peer repo list")
    }
}

fn label_binding(config: &Config, label: &str, key: &str) -> Result<()> {
    validate_name(label)?;
    if let Some(existing_key) = config.peers.get(label)
        && existing_key != key
    {
        return Err(Diagnostic::new(format!(
            "peer label {label:?} already refers to {existing_key}"
        ))
        .hint(format!(
            "The new key is {key}. Verify it and choose a different label with --as."
        ))
        .into());
    }
    Ok(())
}

fn suggest_label(config: &Config, link: &Link) -> String {
    link.name
        .as_ref()
        .filter(|name| config.peers.get(*name) == Some(&link.key))
        .cloned()
        .or_else(|| {
            config
                .peers
                .iter()
                .find(|(_, key)| **key == link.key)
                .map(|(name, _)| name.clone())
        })
        .or_else(|| link.name.clone())
        .unwrap_or_else(|| format!("peer-{}", &link.key[..8]))
}

fn choose_label(config: &Config, link: &Link, label: Option<String>) -> Result<String> {
    let label = label.unwrap_or_else(|| suggest_label(config, link));
    label_binding(config, &label, &link.key)?;
    Ok(label)
}

fn verify_peer(config: &Config, link: &Link, label: &str, yes: bool) -> Result<()> {
    if !config.peers.values().any(|key| *key == link.key) {
        eprintln!("Peer {label}: {}", link.key);
        if !yes {
            ensure!(
                io::stdin().is_terminal() && io::stderr().is_terminal(),
                "verify the key and pass --yes to accept it"
            );
            eprint!("Save this verified key as {label}? [y/N] ");
            io::stderr().flush()?;
            let mut answer = String::new();
            io::stdin().read_line(&mut answer)?;
            ensure!(
                matches!(answer.trim(), "y" | "Y" | "yes" | "YES"),
                "peer was not saved"
            );
        }
    }
    Ok(())
}

fn prompt_link(verification_only: bool, label: Option<String>) -> Result<(String, Option<String>)> {
    let value = prompts::ask(if verification_only {
        "Paste the reader's identity link: "
    } else {
        "Paste an identity or repository link: "
    })?;
    let link = parse_share_link(&value)?;
    let label = if label.is_none() {
        let config = config::load()?;
        let suggested = suggest_label(&config, &link);
        let selected = prompts::ask(&format!("Local peer label [{suggested}]: "))?;
        Some(if selected.is_empty() {
            suggested
        } else {
            selected
        })
    } else {
        label
    };
    Ok((value, label))
}

fn complete_grant_arguments(
    peer: Option<String>,
    repository: Option<String>,
    label: Option<String>,
    permission: Option<Permission>,
) -> Result<(String, String, Option<String>)> {
    if let (Some(peer), Some(repository)) = (&peer, &repository) {
        return Ok((peer.clone(), repository.clone(), label));
    }
    ensure!(
        prompts::interactive(),
        "specify a saved peer or identity link and a local repository: git peer admit <peer> <repository>"
    );
    let config = config::load()?;
    ensure!(
        !config.repos.is_empty(),
        "register a local repository first: git peer repo add <path>"
    );
    let (peer, label) = if let Some(peer) = peer {
        (peer, label)
    } else {
        let mut choices: Vec<&str> = config.peers.keys().map(String::as_str).collect();
        choices.push("Add another peer");
        let selected = prompts::select("Who should have access?", &choices)?;
        if selected == "Add another peer" {
            prompt_link(true, label)?
        } else {
            (selected.to_owned(), label)
        }
    };
    let repository = match repository {
        Some(repository) => repository,
        None => prompts::select(
            "Which repository?",
            &config.repos.keys().map(String::as_str).collect::<Vec<_>>(),
        )?
        .to_owned(),
    };
    let recipient = label
        .as_deref()
        .or_else(|| {
            config
                .peers
                .get_key_value(&peer)
                .map(|(name, _)| name.as_str())
        })
        .unwrap_or("this peer");
    let access = match permission {
        Some(Permission::Write) => "direct write access",
        Some(Permission::Push) => "read and submission access",
        Some(Permission::Read) => "read-only access",
        None => "read access",
    };
    prompts::confirm(&format!(
        "Grant {} {access} to the whole {} repository?",
        ui::escaped(recipient),
        ui::escaped(&repository)
    ))?;
    Ok((peer, repository, label))
}

fn add(peer_or_repository: &str, label: Option<String>, yes: bool, display: Display) -> Result<()> {
    let config = config::load()?;
    let (link, label) = contact_target(&config, peer_or_repository, label)?;
    let attach = match link.repo.as_deref() {
        Some(repo) => {
            let url = share_link(&link.key, Some(repo), None);
            needs_remote(&config, None, &label, &url)?.then_some(url)
        }
        None => None,
    };
    verify_peer(&config, &link, &label, yes)?;

    let contact_saved = !config.peers.contains_key(&label);
    if contact_saved {
        config::update(|current| save_contact(current, &label, &link.key))?;
    }

    if let Some(url) = &attach {
        add_git_remote(None, &label, url).map_err(|error| {
            let message = if contact_saved {
                format!("saved contact {label:?}, but could not add its Git remote")
            } else {
                format!("could not add Git remote {label:?}")
            };
            Diagnostic::new(message)
                .detail(format!("{error:#}"))
                .hint(format!(
                    "Check existing remotes and retry.\n  git remote -v\n  git peer add {}",
                    ui::shell_quote(url)
                ))
        })?;
    }
    if display.quiet() {
        return Ok(());
    }
    if !display.pretty() {
        if let Some(repo) = link.repo {
            println!("{label}\t{}", share_link(&link.key, Some(&repo), None));
        } else {
            println!("{label}\t{}", link.key);
        }
    } else if link.repo.is_some() {
        if attach.is_some() {
            println!("Added {label:?} as a Git remote.");
        } else {
            println!("Git remote {label:?} is already configured.");
        }
        println!("\nFetch {label}'s branches.\n  git fetch {label}");
    } else if contact_saved {
        println!(
            "Saved contact {label:?}.\n\nDiscover shared repositories.\n  git peer repos {label}"
        );
    } else {
        println!("Contact {label:?} is already saved.");
    }
    Ok(())
}

fn contact_target(
    config: &Config,
    peer_or_repository: &str,
    label: Option<String>,
) -> Result<(Link, String)> {
    let (link, label) = if peer_or_repository.contains("://") {
        (parse_share_link(peer_or_repository)?, label)
    } else {
        let Some((peer, repository)) = peer_or_repository.split_once('/') else {
            return Err(if config.peers.contains_key(peer_or_repository) {
                Diagnostic::new(format!("{peer_or_repository:?} is a saved peer. Choose a repository to attach."))
                    .hint(format!("git peer repos {peer_or_repository}\n  git peer add {peer_or_repository}/<repository>"))
            } else {
                Diagnostic::new("expected a share link or <peer>/<repository>")
                    .hint("Copy the full link supplied by the other person.\n  git peer add '<link>' --as alice")
            }.into());
        };
        validate_name(repository)?;
        (
            Link {
                key: read_peer(config, peer, |name| {
                    format!("git peer add {name}/{repository}")
                })?
                .to_owned(),
                repo: Some(repository.to_owned()),
                name: Some(peer.to_owned()),
            },
            label.or_else(|| Some(peer.to_owned())),
        )
    };
    let label = choose_label(config, &link, label)?;
    Ok((link, label))
}

fn save_contact(config: &mut Config, label: &str, key: &str) -> Result<()> {
    label_binding(config, label, key)?;
    config.peers.insert(label.to_owned(), key.to_owned());
    Ok(())
}

fn parse_share_link(value: &str) -> Result<Link> {
    Link::parse(value).map_err(|error| {
        Diagnostic::new(error.to_string())
            .hint("Copy a fresh link on one line. Ask the peer to run git peer id for their identity link.")
            .detail(format!("{error:#}"))
            .into()
    })
}

pub fn checkout_root(path: Option<&Path>) -> Option<PathBuf> {
    let output = git_checked(git_in(path).ok()?.args(["rev-parse", "--show-toplevel"])).ok()?;
    let path = PathBuf::from(OsStr::from_bytes(output.stdout.strip_suffix(b"\n")?));
    path.is_absolute().then_some(path)
}

fn git_checked(command: &mut Command) -> Result<Output> {
    let output = command.output().context("run Git")?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        bail!("Git exited with {}: {}", output.status, message.trim());
    }
    Ok(output)
}

fn git_in(path: Option<&Path>) -> Result<Command> {
    #[cfg(feature = "web-ui")]
    if let Some(path) = path {
        let mut command = webgit::git_command_sync()?;
        command.arg("-C").arg(path);
        return Ok(command);
    }
    let mut command = Command::new("git");
    if let Some(path) = path {
        command.arg("-C").arg(path);
    }
    Ok(command)
}

fn add_git_remote(path: Option<&Path>, label: &str, url: &str) -> Result<Output> {
    git_checked(git_in(path)?.args(["remote", "add", "--no-tags", "--", label, url]))
}

fn needs_remote(config: &Config, path: Option<&Path>, label: &str, url: &str) -> Result<bool> {
    git_checked(git_in(path)?.args(["rev-parse", "--git-dir"])).map_err(|error| {
        Diagnostic::new("you're outside a Git checkout")
            .detail(format!("{error:#}"))
            .hint(format!(
                "Clone this repository or enter an existing checkout and retry.\n  git clone {}",
                ui::shell_quote(url)
            ))
    })?;
    if config
        .repos
        .values()
        .any(|repo| repo.inbox_prefixes().next().is_some())
    {
        let common = git_checked(git_in(path)?.args([
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ]))?;
        let path = OsStr::from_bytes(
            common
                .stdout
                .strip_suffix(b"\n")
                .context("missing Git common directory")?,
        );
        let path = Path::new(path)
            .canonicalize()
            .context("resolve Git common directory")?;
        if config.reserved_remote(&path, label) {
            return Err(Diagnostic::new(format!(
                "Git remote {label:?} conflicts with a reserved inbox"
            ))
            .hint("Use --as to choose another local remote name.")
            .into());
        }
    }
    let remotes = git_checked(git_in(path)?.arg("remote"))?;
    if !String::from_utf8_lossy(&remotes.stdout)
        .lines()
        .any(|name| name == label)
    {
        return Ok(true);
    }

    let expected_fetch = format!("+refs/heads/*:refs/remotes/{label}/*");
    for (field, expected) in [
        ("url", url),
        ("fetch", &expected_fetch),
        ("tagopt", "--no-tags"),
    ] {
        let key = format!("remote.{label}.{field}");
        let setting = git_in(path)?
            .args(["config", "--get-all", &key])
            .output()
            .context("read remote settings")?;
        if !setting.status.success()
            || String::from_utf8_lossy(&setting.stdout).strip_suffix('\n') != Some(expected)
        {
            let command = if field == "url" {
                format!("git remote get-url {label}")
            } else {
                format!("git config --get-all {key}")
            };
            return Err(Diagnostic::new(format!(
                "Git remote {label:?} has a different {field} setting"
            ))
            .hint(format!(
                "Inspect its setting or select a different label with --as.\n  {command}"
            ))
            .into());
        }
    }
    Ok(false)
}

#[derive(Clone, Copy)]
enum GrantChange<'a> {
    Admit {
        permission: Option<Permission>,
        event: Option<&'a activity_view::PeerAdmission>,
    },
    Revoke {
        push_only: bool,
    },
}

impl GrantChange<'_> {
    fn target(self, current: Option<Permission>) -> Option<Permission> {
        match self {
            Self::Admit { permission, .. } => permission.or(current).or(Some(Permission::Read)),
            Self::Revoke { push_only: true } => current.map(|_| Permission::Read),
            Self::Revoke { push_only: false } => None,
        }
    }

    fn is_admit(self) -> bool {
        matches!(self, Self::Admit { .. })
    }
}

struct GrantOutcome {
    effective: Option<Permission>,
    prefix: Option<String>,
    changed: bool,
}

struct GrantUpdate<'a> {
    change: GrantChange<'a>,
    repository: &'a str,
    key: &'a str,
    label: Option<&'a str>,
    previous: Option<Permission>,
    registration: Option<&'a str>,
}

impl GrantUpdate<'_> {
    fn apply(self, peer: &str, config: &Config, repo: &Repo) -> Result<GrantOutcome> {
        let allow = self.change.is_admit();
        let new_contact = allow
            && self
                .label
                .is_some_and(|label| !config.peers.contains_key(label));
        let outcome = GrantOutcome {
            effective: self.previous,
            prefix: repo.inbox_prefix(self.key).map(str::to_owned),
            changed: false,
        };
        if !new_contact && self.previous == self.change.target(self.previous) {
            return Ok(outcome);
        }
        config::update_with(|current| self.change_config(peer, current))
    }

    fn change_config(self, peer: &str, current: &mut Config) -> Result<GrantOutcome> {
        let allow = self.change.is_admit();
        if let GrantChange::Admit {
            event: Some(event), ..
        } = self.change
        {
            ensure_event_peer_ungranted(current, self.key)?;
            event.recheck()?;
        }
        if let Some(label) = self.label {
            if allow {
                save_contact(current, label, self.key)?;
            } else {
                label_binding(current, label, self.key)?;
            }
        }
        if !current.repos.contains_key(self.repository) {
            let verb = if allow { "admit" } else { "revoke" };
            let command = format!("git peer {verb} {}", ui::shell_quote(peer));
            return Err(local_repo_error(current, self.repository, &command).into());
        }
        let active = current
            .repos
            .get_mut(self.repository)
            .context("missing local repository")?;
        if let Some(registration) = self.registration {
            ensure!(
                active.registration_id() == Some(registration),
                "the repository registration changed during confirmation; inspect it and try again"
            );
            verify_registered_repo(active)?;
        }
        let permission = active.permission(self.key);
        let effective = self.change.target(permission);
        if permission != self.previous
            && (self.registration.is_some()
                || permission
                    .zip(effective)
                    .is_some_and(|(old, new)| old.changes_destination(new)))
        {
            bail!(
                "push permission changed while this command was running; check the current grant and try again"
            );
        }
        if effective != permission {
            let git = if matches!(effective, Some(Permission::Push | Permission::Write)) {
                Some(net::trusted_git()?)
            } else {
                None
            };
            active.set_permission(git.as_deref(), self.key, self.label, effective)?;
        }
        Ok(GrantOutcome {
            effective,
            prefix: active.inbox_prefix(self.key).map(str::to_owned),
            changed: effective != permission,
        })
    }
}

fn ensure_event_peer_ungranted(config: &Config, key: &str) -> Result<()> {
    ensure!(
        config
            .repos
            .values()
            .all(|repo| repo.permission(key).is_none()),
        "this peer already has a repository grant; use a saved peer or verified identity link to change access"
    );
    Ok(())
}

fn confirm_destination_change(
    peer: &str,
    repository: &str,
    current: Permission,
    target: Permission,
    yes: bool,
) -> Result<()> {
    if yes {
        return Ok(());
    }
    let from = current.label();
    let to = target.label();
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "changing {peer}'s destination for {repository} from {from} to {to} requires confirmation; use --yes after confirming with the peer"
    );
    eprint!("Change {peer}'s destination for {repository} from {from} to {to}? [y/N] ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    ensure!(
        matches!(answer.trim(), "y" | "Y" | "yes" | "YES"),
        "push destination was kept"
    );
    Ok(())
}

async fn grant(
    peer: &str,
    repository: &str,
    label: Option<String>,
    yes: bool,
    change: GrantChange<'_>,
    display: Display,
) -> Result<()> {
    let config = config::load()?;
    let allow = change.is_admit();
    let verb = if allow { "admit" } else { "revoke" };
    let Some(repo) = config.repos.get(repository) else {
        if config.repos.contains_key(peer) && config.peers.contains_key(repository) {
            return Err(
                Diagnostic::new("the peer and repository arguments appear to be reversed")
                    .hint(format!("git peer {verb} {repository} {peer}"))
                    .into(),
            );
        }
        let command = format!("git peer {verb} {}", ui::shell_quote(peer));
        return Err(local_repo_error(&config, repository, &command).into());
    };

    let event = match change {
        GrantChange::Admit { event, .. } => event,
        GrantChange::Revoke { .. } => None,
    };
    let confirmed_registration = if event.is_some() {
        let registration = repo.registration_id().context(
            "pin this repository before admitting a peer from an event; run git peer repo pin",
        )?;
        verify_registered_repo(repo)?;
        Some(registration.to_owned())
    } else {
        None
    };

    let (label, key) = if let Some(event) = event {
        ensure_event_peer_ungranted(&config, &event.key)?;
        let key = event.key.clone();
        ensure!(
            label.is_some() || config.peers.values().any(|known| known == &key),
            "give this peer a local label with --as"
        );
        let link = Link {
            key,
            repo: None,
            name: None,
        };
        let label = choose_label(&config, &link, label)?;
        (Some(label), link.key)
    } else if peer.starts_with("git+iroh://") {
        let link = parse_share_link(peer)?;
        let label = if allow {
            let label = choose_label(&config, &link, label)?;
            verify_peer(&config, &link, &label, yes)?;
            Some(label)
        } else {
            None
        };
        (label, link.key)
    } else {
        ensure!(label.is_none(), "--as requires a share link or an event");
        let key = read_peer(&config, peer, |name| {
            format!("git peer {verb} {name} {repository}")
        })?;
        (Some(peer.to_owned()), key.to_owned())
    };

    let old_permission = repo.permission(&key);
    let next_permission = change.target(old_permission);
    if event.is_some() {
        let permission = next_permission.context("missing requested permission")?;
        confirm_event_admission(
            &key,
            label.as_deref().context("missing peer label")?,
            repository,
            repo.inbox_prefix(&key),
            permission,
        )?;
    } else if let Some((old, new)) = old_permission.zip(next_permission)
        && old.changes_destination(new)
    {
        confirm_destination_change(label.as_deref().unwrap_or(&key), repository, old, new, yes)?;
    }
    let outcome = GrantUpdate {
        change,
        repository,
        key: &key,
        label: label.as_deref(),
        previous: old_permission,
        registration: confirmed_registration.as_deref(),
    }
    .apply(peer, &config, repo)?;

    if display.quiet() {
        return Ok(());
    }
    let peer = label.as_deref().unwrap_or(&key);
    let GrantOutcome {
        effective,
        prefix,
        changed,
    } = outcome;
    if !display.pretty() {
        match (change, effective) {
            (
                GrantChange::Admit { .. },
                Some(permission @ (Permission::Push | Permission::Write)),
            ) => {
                let destination = ui::permission_destination(permission, prefix.as_deref());
                println!(
                    "Granted {} access to {repository} for {peer} ({destination})",
                    permission.label()
                );
            }
            (GrantChange::Admit { .. }, _) => {
                println!("Granted read access to {repository} for {peer}")
            }
            (GrantChange::Revoke { push_only: true }, _) => {
                println!("Revoked push access to {repository} for {peer}")
            }
            (GrantChange::Revoke { push_only: false }, _) => {
                println!("Revoked read access to {repository} for {peer}")
            }
        }
    } else if let (GrantChange::Admit { .. }, Some(permission)) = (change, effective) {
        let level = permission.label();
        if changed {
            println!("Granted {peer} {level} access to {repository:?}.");
        } else {
            println!("{peer} already has {level} access to {repository:?}.");
        }
        if permission != Permission::Read {
            println!(
                "Destination  {}",
                ui::permission_destination(permission, prefix.as_deref())
            );
        }
        if let Err(error) = repo.verified_git_dir() {
            println!(
                "\nThe repository needs attention before anyone can fetch it.\n  {}\n  git peer repo list",
                ui::escaped(&error.to_string())
            );
        } else {
            match config::secret() {
                Ok(secret) => {
                    let owner = secret.public().to_string();
                    let url = share_link(&owner, Some(repository), config.identity.name.as_deref());
                    println!("\nSend {peer} this repository link.\n  {url}");
                }
                Err(error) => {
                    return Err(Diagnostic::new(
                        "the grant is saved, but the share link could not be generated",
                    )
                    .hint("Check the local identity.\n  git peer id")
                    .detail(format!("{error:#}"))
                    .into());
                }
            }
            let readiness =
                tokio::time::timeout(std::time::Duration::from_millis(500), net::readiness());
            if let Ok(Err(error)) = readiness.await
                && error.downcast_ref::<io::Error>().is_some_and(|cause| {
                    matches!(
                        cause.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    )
                })
            {
                println!("\nSharing is stopped.\n  git peer start");
            }
        }
    } else if matches!(change, GrantChange::Revoke { push_only: true }) {
        if changed {
            println!("Revoked {peer}'s push access to {repository:?}. Read access is unchanged.");
        } else {
            println!("{peer} had no push access to {repository:?}.");
        }
    } else if changed {
        println!("Revoked {peer}'s access to {repository:?}.");
    } else {
        println!("{peer} had no access to {repository:?}.");
    }
    Ok(())
}

fn confirm_event_admission(
    key: &str,
    label: &str,
    repository: &str,
    old_prefix: Option<&str>,
    permission: Permission,
) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "event admission requires interactive confirmation; use the verified identity link for automation"
    );
    eprintln!("Public key  {key}\nPeer        {label}\nProject     {repository}");
    if permission == Permission::Push {
        let prefix = old_prefix.unwrap_or(label);
        eprintln!("Grant       Read the project and submit branches to refs/remotes/{prefix}/*");
        if old_prefix.is_some() {
            eprintln!("            The existing inbox reservation will be retained.");
        }
    } else {
        eprintln!("Grant       {}", permission.label());
    }
    eprint!("Does the full key match, and should this peer have this access? [y/N] ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    ensure!(
        matches!(answer.trim(), "y" | "Y" | "yes" | "YES"),
        "no access was granted"
    );
    Ok(())
}

fn register_repo(path: PathBuf) -> Result<Repo> {
    let path = resolve_repo_path(&path)?;
    let dot_git = match path.join(".git").symlink_metadata() {
        Ok(_) => ".git",
        Err(error) if error.kind() == io::ErrorKind::NotFound => ".",
        Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
    };
    git_checked(
        Command::new(net::trusted_git()?)
            .arg("-C")
            .arg(&path)
            .args(["rev-parse", "--resolve-git-dir", dot_git]),
    )
    .map_err(|error| {
        let diagnostic =
            Diagnostic::new(format!("{} is not a Git repository root", path.display()))
                .detail(format!("{error:#}"));
        if let Some(root) = checkout_root(Some(&path)) {
            diagnostic.hint(format!(
                "Register the detected checkout root.\n  git peer repo add {}",
                ui::shell_quote(&root.to_string_lossy())
            ))
        } else {
            diagnostic.hint("Use the path to the root of a working tree or a bare Git repository.")
        }
    })?;
    Repo::register(path)
}

fn resolve_repo_path(path: &Path) -> Result<PathBuf> {
    path.canonicalize().map_err(|error| {
        Diagnostic::new(format!(
            "could not resolve repository path {}",
            path.display()
        ))
        .hint("Check that the path exists and points to a Git repository root.")
        .detail(error.to_string())
        .into()
    })
}

fn repo_name(path: &Path, name: Option<String>) -> Result<String> {
    let name = match name {
        Some(name) => name,
        None => path
            .file_name()
            .and_then(OsStr::to_str)
            .context("supply a name with --as")?
            .to_owned(),
    };
    validate_name(&name)?;
    Ok(name)
}

fn insert_repo(config: &mut Config, name: &str, repo: Repo) -> Result<()> {
    if let Some(existing) = config.repos.get(name) {
        if existing.path == repo.path && existing.verified_git_dir().is_ok() {
            return Ok(());
        }
        return Err(Diagnostic::new(format!("repository {name:?} is already registered at {}", existing.path.display()))
            .hint("Choose a different name with --as, or inspect the existing registration.\n  git peer repo list").into());
    }
    config.repos.insert(name.to_owned(), repo);
    Ok(())
}

fn pin_repo(config: &mut Config, name: &str) -> Result<()> {
    if !config.repos.contains_key(name) {
        return Err(local_repo_error(config, name, "git peer repo pin").into());
    }
    let repo = config
        .repos
        .get_mut(name)
        .context("missing local repository")?;
    if repo.is_pinned() {
        verify_registered_repo(repo)?;
        repo.ensure_registration()?;
    } else {
        repo.pin_legacy(register_repo(repo.path.clone())?)?;
    }
    Ok(())
}

fn remove_repo(config: &mut Config, name: &str) -> Result<()> {
    if config.repos.remove(name).is_none() {
        return Err(local_repo_error(config, name, "git peer repo remove").into());
    }
    Ok(())
}

fn repo(action: RepoAction, display: Display, json: bool) -> Result<()> {
    match action {
        RepoAction::Add { path, name } => {
            let path = resolve_repo_path(&path)?;
            let name = repo_name(&path, name)?;

            let config = config::load()?;
            if config.repos.get(&name).is_some_and(|existing| {
                existing.path == path && existing.verified_git_dir().is_ok()
            }) {
                if !display.quiet() {
                    if display.pretty() {
                        println!("Repository {name:?} is already registered.");
                    } else {
                        println!("Registered {name}");
                    }
                }
                return Ok(());
            }

            let repo = register_repo(path.clone())?;
            config::update(|current| insert_repo(current, &name, repo))?;
            if !display.quiet() {
                if display.pretty() {
                    println!(
                        "Registered {name:?}.\n\nLocation  {}\nReaders   None",
                        ui::escaped(&path.to_string_lossy())
                    );
                    println!("\nGrant someone read access.\n  git peer admit <peer> {name}");
                } else {
                    println!("Registered {name}");
                }
            }
        }
        RepoAction::Pin { name } => {
            let config = config::load()?;
            let repo = config
                .repos
                .get(&name)
                .ok_or_else(|| local_repo_error(&config, &name, "git peer repo pin"))?;
            let already_pinned = repo.is_pinned() && repo.registration_id().is_some();
            if already_pinned {
                verify_registered_repo(repo)?;
            } else {
                config::update(|current| pin_repo(current, &name))?;
            }
            if !display.quiet() {
                if display.pretty() && already_pinned {
                    println!("Repository {name:?} is already pinned.");
                } else {
                    println!("Pinned {name}");
                }
            }
        }
        RepoAction::List => {
            let config = config::load()?;
            let key = config::secret()?.public().to_string();
            if json {
                let repositories = config.repos.iter().map(|(name, repo)| {
                    let state = match ui::repo_state(repo) {
                        ui::RepoState::Available => "available",
                        ui::RepoState::Unpinned => "unpinned",
                        ui::RepoState::Unavailable => "unavailable",
                    };
                    let url = (state == "available").then(|| share_link(&key, Some(name), config.identity.name.as_deref()));
                    serde_json::json!({"name": name, "path": repo.path, "readers": repo.read, "state": state, "url": url})
                }).collect::<Vec<_>>();
                println!("{}", serde_json::json!({ "repositories": repositories }));
            } else if display.pretty() {
                ui::repo_list(&config, &key);
            } else {
                for (name, repo) in &config.repos {
                    let link = share_link(&key, Some(name), config.identity.name.as_deref());
                    if let Err(error) = repo.verified_git_dir() {
                        println!("{name}\t{}\tunavailable: {error:#}", repo.path.display());
                    } else {
                        println!("{name}\t{}\t{link}", repo.path.display());
                    }
                }
            }
        }
        RepoAction::Url { name, copy } => {
            let config = config::load()?;
            let repo = config
                .repos
                .get(&name)
                .ok_or_else(|| local_repo_error(&config, &name, "git peer repo url"))?;
            verify_registered_repo(repo)?;
            let key = config::secret()?.public().to_string();
            let url = share_link(&key, Some(&name), config.identity.name.as_deref());
            sharing::link_output(&url, copy)?;
        }
        RepoAction::Remove { name } => {
            config::update(|current| remove_repo(current, &name))?;
            if !display.quiet() {
                println!("Removed {name}");
            }
        }
    }
    Ok(())
}

fn verify_registered_repo(repo: &Repo) -> Result<()> {
    repo.verified_git_dir().map(|_| ()).map_err(|error| {
        Diagnostic::new(format!("the pinned repository at {} is unavailable", repo.path.display()))
            .hint("Inspect the registered path and its Git storage before making changes.\n  git peer repo list")
            .detail(format!("{error:#}"))
            .into()
    })
}

fn list(display: Display, json: bool) -> Result<()> {
    let config = config::load()?;
    if json {
        let peers = config
            .peers
            .iter()
            .map(|(label, key)| serde_json::json!({ "label": label, "key": key }))
            .collect::<Vec<_>>();
        let mut grants = Vec::new();
        for (name, repo) in &config.repos {
            for key in &repo.read {
                if let Some(permission) = repo.permission(key) {
                    grants.push(serde_json::json!({ "repository": name, "key": key,
                        "permission": permission.label(),
                        "destination": ui::permission_destination(permission, repo.inbox_prefix(key)) }));
                }
            }
        }
        println!(
            "{}",
            serde_json::json!({ "peers": peers, "grants": grants })
        );
        return Ok(());
    }
    if display.pretty() {
        ui::peer_list(&config);
        return Ok(());
    }
    for (label, key) in &config.peers {
        println!("peer\t{label}\t{key}");
    }
    for (name, repo) in &config.repos {
        for key in &repo.read {
            println!("read\t{name}\t{key}");
            if let Some(permission @ (Permission::Push | Permission::Write)) = repo.permission(key)
            {
                let destination = ui::permission_destination(permission, repo.inbox_prefix(key));
                println!("{}\t{name}\t{key}\t{destination}", permission.label());
            }
        }
    }
    Ok(())
}

fn edit_config() -> Result<()> {
    config::ensure_config_file()?;
    let mut editor = env::var_os("EDITOR")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "vi".into());
    editor.push(" \"$1\"");
    let status = Command::new("sh")
        .arg("-c")
        .arg(editor)
        .arg("git-peer-editor")
        .arg(config::config_path()?)
        .stdin(Stdio::inherit())
        .status()
        .context("open configuration editor")?;
    ensure!(
        status.success(),
        "configuration editor exited with {status}"
    );
    Ok(())
}

fn main() {
    let mut args = env::args_os();
    let program = args.next().unwrap_or_default();
    let program = Path::new(&program);
    if push::is_hook(program) {
        if push::run_hook(program, net::authorize_hook).is_err() {
            eprintln!("git peer: ref update rejected");
            std::process::exit(1);
        }
        return;
    }
    run_cli(program, args);
}

#[tokio::main]
async fn run_cli(program: &Path, mut args: env::ArgsOs) {
    let display = Display::new(false, false, false);
    let result = if program.file_name() == Some(OsStr::new("git-remote-git+iroh")) {
        dispatch_helper(args.next(), args.last()).await
    } else if args.len() == 0 && display.pretty() && io::stdin().is_terminal() {
        first_run().await
    } else {
        let cli = Cli::parse();
        let display = Display::new(cli.plain, cli.quiet, cli.verbose);
        if let Err(error) = run(cli, display).await {
            if display.verbose() || (display.pretty() && io::stderr().is_terminal()) {
                diagnostics::report(&error, display.verbose());
            } else {
                eprintln!("git peer: {}", diagnostics::escape(&format!("{error:#}")));
            }
            std::process::exit(1);
        }
        return;
    };
    if let Err(error) = result {
        diagnostics::report(&error, false);
        std::process::exit(1);
    }
}

async fn dispatch_helper(
    remote: Option<std::ffi::OsString>,
    url: Option<std::ffi::OsString>,
) -> Result<()> {
    let remote = remote.context("Git remote helper requires a name")?;
    let url = url.context("Git remote helper requires a share URL")?;
    net::helper(
        remote.to_str().context("remote name must be UTF-8")?,
        url.to_str().context("share URL must be UTF-8")?,
    )
    .await
}

async fn first_run() -> Result<()> {
    let config = config::load()?;
    if config.peers.is_empty()
        && config.repos.is_empty()
        && config.identity.name.is_none()
        && !config::data_dir()?.join("identity.key").is_file()
    {
        ui::welcome(checkout_root(None).is_some());
        Ok(())
    } else {
        service::status_interactive().await?;
        activity_view::print_status_summary();
        Ok(())
    }
}

async fn discover_peer(peer: &str) -> Result<(String, Vec<String>)> {
    let config = config::load()?;
    let key = read_peer(&config, peer, |name| format!("git peer repos {name}"))?;
    let repos = net::repos(key).await?;
    for repo in &repos {
        validate_name(repo)?;
    }
    Ok((key.to_owned(), repos))
}

async fn run(cli: Cli, display: Display) -> Result<()> {
    if cli.json {
        ensure!(
            matches!(
                &cli.command,
                Action::List
                    | Action::Repos { .. }
                    | Action::Repo {
                        command: RepoAction::List
                    }
                    | Action::Share { .. }
                    | Action::Status
                    | Action::Activity(_)
            ),
            "--json is available for listings, share, status and activity"
        );
    }
    match cli.command {
        Action::Id { copy } => {
            let config = config::load()?;
            let key = config::secret()?.public().to_string();
            sharing::link_output(
                &share_link(&key, None, config.identity.name.as_deref()),
                copy,
            )?;
        }
        Action::Add {
            peer_or_repository,
            label,
        } => {
            let (value, label) = match peer_or_repository {
                Some(value) => (value, label),
                None => {
                    ensure!(
                        prompts::interactive(),
                        "supply a share link or saved peer/repository: git peer add <link>"
                    );
                    prompt_link(false, label)?
                }
            };
            add(&value, label, cli.yes, display)?;
        }
        Action::Repos { peer } => {
            let (key, repos) = discover_peer(&peer).await?;
            if cli.json {
                let repositories = repos
                    .iter()
                    .map(|name| {
                        serde_json::json!({
                            "name": name, "url": share_link(&key, Some(name), Some(&peer)),
                        })
                    })
                    .collect::<Vec<_>>();
                println!(
                    "{}",
                    serde_json::json!({ "peer": peer, "key": key, "repositories": repositories })
                );
            } else if display.pretty() {
                ui::shared_repos(&peer, &key, &repos, checkout_root(None).is_some());
            } else {
                for repo in repos {
                    println!("{repo}\t{}", share_link(&key, Some(&repo), Some(&peer)));
                }
            }
        }
        Action::List => list(display, cli.json)?,
        Action::Activity(options) => activity_view::run(options, display, cli.json)?,
        Action::Admit {
            peer_or_repository,
            repository,
            event,
            label,
            read,
            push,
            write,
        } => {
            let mode = if push {
                Some(Permission::Push)
            } else if write {
                Some(Permission::Write)
            } else {
                read.then_some(Permission::Read)
            };
            if let Some(id) = event {
                ensure!(
                    repository.is_none(),
                    "use git peer admit --event <event> <repository>"
                );
                ensure!(
                    !write,
                    "confirm direct writes using a saved peer or explicit identity link"
                );
                let event = activity_view::admission_event(&id)?;
                let repository =
                    peer_or_repository.context("name the local repository for event admission")?;
                grant(
                    "",
                    &repository,
                    label,
                    false,
                    GrantChange::Admit {
                        permission: mode,
                        event: Some(&event),
                    },
                    display,
                )
                .await?;
            } else {
                let (peer, repository, label) =
                    complete_grant_arguments(peer_or_repository, repository, label, mode)?;
                grant(
                    &peer,
                    &repository,
                    label,
                    cli.yes,
                    GrantChange::Admit {
                        permission: mode,
                        event: None,
                    },
                    display,
                )
                .await?;
            }
        }
        Action::Revoke {
            peer,
            repository,
            push,
        } => {
            grant(
                &peer,
                &repository,
                None,
                cli.yes,
                GrantChange::Revoke { push_only: push },
                display,
            )
            .await?;
        }
        Action::PushMode {
            remote,
            push,
            write: _,
        } => {
            let mode = if push {
                push_client::ExpectedMode::Inbox
            } else {
                push_client::ExpectedMode::Direct
            };
            push_client::pin(&remote, mode, cli.yes)?;
        }
        Action::Repo { command } => repo(command, display, cli.json)?,
        Action::Share { copy } => {
            ensure!(!copy || !cli.json, "choose --copy or --json for share");
            sharing::summary(copy, cli.json).await?;
        }
        Action::Config {
            command: ConfigAction::Path,
        } => println!("{}", config::config_path()?.display()),
        Action::Config {
            command: ConfigAction::Edit,
        } => edit_config()?,
        Action::Serve => net::serve().await?,
        Action::Start => service::run("start", display.quiet()).await?,
        Action::Stop if display.pretty() => service::stop_interactive(display.quiet()).await?,
        Action::Stop => service::run("stop", display.quiet()).await?,
        Action::Status if cli.json => service::status_json().await?,
        Action::Status if display.pretty() => {
            service::status_interactive().await?;
            activity_view::print_status_summary();
        }
        Action::Status => service::run("status", display.quiet()).await?,
        Action::Install => service::run("install", display.quiet()).await?,
        Action::Uninstall => service::run("uninstall", display.quiet()).await?,
        Action::Doctor { peer } => doctor::run(peer.as_deref()).await?,
        Action::Completions { shell } => completions::run(shell, Cli::command())?,
        Action::Upgrade { check, verify } => upgrade::run(check, verify).await?,
        #[cfg(feature = "web-ui")]
        Action::Ui { no_open } => web::run(no_open).await?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_links_keep_one_literal_repository_name() {
        let key = iroh::SecretKey::generate().public().to_string();
        let link = Link::parse(&share_link(&key, Some("app"), Some("alice"))).unwrap();
        assert_eq!(link.key, key);
        assert_eq!(link.repo.as_deref(), Some("app"));
        assert_eq!(link.name.as_deref(), Some("alice"));
        assert!(Link::parse(&format!("git+iroh://{key}/tools/../app")).is_err());
        assert!(Link::parse(&format!("git+iroh://{key}/app?name=alice&name=bob")).is_err());
    }

    #[test]
    fn share_links_only_unwrap_a_complete_key_at_the_repository_boundary() {
        let key = iroh::SecretKey::generate().public().to_string();
        let link = Link::parse(&format!("git+iroh://{key}\n\n/test-repo")).unwrap();
        assert_eq!(link.key, key);
        assert_eq!(link.repo.as_deref(), Some("test-repo"));
        assert!(
            Link::parse(&format!(
                "git+iroh://{}\n{}/test-repo",
                &key[..32],
                &key[32..]
            ))
            .is_err()
        );
        assert!(Link::parse(&format!("git+iroh://{}\n/test-repo", &key[..63])).is_err());
        assert!(Link::parse(&format!("git+iroh://{key}/test-\nrepo")).is_err());
        assert!(Link::parse(&format!("git+iroh://{key}/test-repo?name=bo\nb")).is_err());
    }

    #[test]
    fn existing_contact_alias_cannot_be_rebound() {
        let mut config = Config::default();
        config
            .peers
            .insert("alice".to_owned(), "first key".to_owned());
        assert!(label_binding(&config, "alice", "second key").is_err());
        assert!(label_binding(&config, "alice", "first key").is_ok());
    }
}
