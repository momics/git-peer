use std::collections::hash_map::DefaultHasher;
use std::env;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::{CommandFactory, ValueEnum};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::{
    Config, GrantChange, GrantUpdate, Link, Permission, Repo, activity, activity_view,
    add_git_remote, canonical_key, checkout_root, choose_label, cli::Cli, completions, config,
    contact_target, discover_peer, doctor, git_checked, insert_repo, needs_remote, net, pin_repo,
    register_repo, remove_repo, repo_name, resolve_repo_path, save_contact, service, share_link,
    ui, upgrade, validate_name, verify_registered_repo,
};

const STALE: &str = "the local configuration changed; refresh and confirm the current state";
const STALE_TARGET: &str = "the reviewed repository path changed; review its current target";

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    revision: Option<String>,
    #[serde(flatten)]
    operation: Operation,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
enum Operation {
    Snapshot,
    IdentityCreate,
    IdentityName {
        name: Option<String>,
    },
    RegisterPreview {
        path: PathBuf,
    },
    Register {
        path: PathBuf,
        name: Option<String>,
        target_revision: String,
    },
    Pin {
        name: String,
    },
    Remove {
        name: String,
    },
    SavePeer {
        identity: String,
        label: Option<String>,
        confirmed_key: String,
    },
    Grant {
        repo: String,
        identity: String,
        label: Option<String>,
        mode: Mode,
        confirmed_key: String,
    },
    Revoke {
        repo: String,
        key: String,
        #[serde(default)]
        mode_only: bool,
        confirmed_key: String,
    },
    AdmitEvent {
        event: String,
        repo: String,
        label: Option<String>,
        mode: Mode,
        confirmed_key: String,
    },
    Discover {
        peer: String,
    },
    Activity,
    ActivityShow {
        event: String,
    },
    ActivityClear,
    Service {
        action: ServiceAction,
        #[serde(default)]
        confirmed: bool,
    },
    Doctor {
        peer: Option<String>,
    },
    Completion {
        shell: String,
    },
    UpdateCheck,
    ConnectPreview {
        path: PathBuf,
        identity: String,
        label: Option<String>,
    },
    Connect {
        path: PathBuf,
        identity: String,
        label: Option<String>,
        confirmed_key: String,
        target_revision: String,
    },
    Init {
        path: PathBuf,
        name: Option<String>,
    },
    Clone {
        path: PathBuf,
        identity: String,
    },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Read,
    Push,
    Write,
}

impl From<Mode> for Permission {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Read => Self::Read,
            Mode::Push => Self::Push,
            Mode::Write => Self::Write,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ServiceAction {
    Start,
    Stop,
    Install,
    Uninstall,
}

fn public_key() -> Result<Option<String>> {
    Ok(config::existing_secret()?.map(|secret| secret.public().to_string()))
}

fn revision(config: &Config, public_key: Option<&str>) -> Result<String> {
    let mut hasher = DefaultHasher::new();
    public_key.hash(&mut hasher);
    toml::to_string(config)?.hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

fn check_revision(config: &Config, expected: Option<&str>) -> Result<()> {
    let key = public_key()?;
    ensure!(
        expected
            .is_some_and(|expected| revision(config, key.as_deref()).is_ok_and(|r| r == expected)),
        STALE
    );
    Ok(())
}

fn inspect<T>(expected: Option<&str>, operation: impl FnOnce(&Config) -> Result<T>) -> Result<T> {
    config::inspect_locked(|config| {
        check_revision(&config, expected)?;
        operation(&config)
    })
}

fn checked_config(expected: Option<&str>) -> Result<Config> {
    config::inspect_locked(|config| {
        check_revision(&config, expected)?;
        Ok(config)
    })
}

fn mutate<T>(
    expected: Option<&str>,
    operation: impl FnOnce(&mut Config) -> Result<T>,
) -> Result<T> {
    config::update_with(|config| {
        check_revision(config, expected)?;
        operation(config)
    })
}

fn identity(config: &Config, key: Option<&str>) -> Value {
    key.map_or(Value::Null, |key| {
        let label = config.identity.name.as_deref();
        json!({"key": key, "label": label, "url": share_link(key, None, label)})
    })
}

fn bare(repo: &Repo) -> Option<bool> {
    let git_dir = repo.verified_git_dir().ok()?;
    let output = Command::new(net::trusted_git().ok()?)
        .arg("--git-dir")
        .arg(git_dir)
        .args(["rev-parse", "--is-bare-repository"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    match output.stdout.as_slice() {
        b"true\n" => Some(true),
        b"false\n" => Some(false),
        _ => None,
    }
}

async fn snapshot() -> Result<Value> {
    let cwd = env::current_dir()?;
    let config_path = config::config_path()?;
    let service = service::local_status().await;
    let mut view = json!({
        "revision": null,
        "identity": null,
        "repositories": [],
        "peers": [],
        "grants": [],
        "service": service,
        "config_path": config_path,
        "version": env!("CARGO_PKG_VERSION"),
        "cwd": cwd,
        "checkout_root": checkout_root(Some(&cwd)),
        "checkout_selector": crate::webgit::startup_selector(),
        "config_error": null,
    });
    let config = match config::load() {
        Ok(config) => config,
        Err(_) => {
            view["config_error"] =
                json!("Configuration needs attention. Check the resolved configuration file.");
            return Ok(view);
        }
    };
    let key = match public_key() {
        Ok(key) => key,
        Err(_) => {
            view["config_error"] =
                json!("The local identity needs attention. Run git peer doctor.");
            None
        }
    };
    if view["config_error"].is_null() {
        view["revision"] = json!(revision(&config, key.as_deref())?);
    }
    view["identity"] = identity(&config, key.as_deref());
    view["peers"] = json!(
        config
            .peers
            .iter()
            .map(|(label, key)| { json!({"label": label, "key": key}) })
            .collect::<Vec<_>>()
    );

    let git = net::trusted_git().ok();
    let mut repositories = Vec::new();
    let mut grants = Vec::new();
    for (name, repo) in &config.repos {
        let state = match ui::repo_state(repo) {
            ui::RepoState::Available => "available",
            ui::RepoState::Unpinned => "unpinned",
            ui::RepoState::Unavailable => "unavailable",
        };
        let url = key
            .as_deref()
            .filter(|_| state == "available")
            .map(|key| share_link(key, Some(name), config.identity.name.as_deref()));
        repositories.push(json!({
            "name": name, "path": repo.path, "state": state, "url": url,
            "bare": git.as_ref().and_then(|_| bare(repo)),
        }));
        for key in &repo.read {
            if let Some(permission) = repo.permission(key) {
                grants.push(json!({
                    "repo": name, "key": key, "mode": permission.label(),
                    "destination": ui::permission_destination(permission, repo.inbox_prefix(key)),
                    "prefix": repo.inbox_prefix(key),
                }));
            }
        }
    }
    view["repositories"] = json!(repositories);
    view["grants"] = json!(grants);
    Ok(view)
}

fn parse_identity(config: &Config, value: &str) -> Result<Link> {
    if value.starts_with("git+iroh://") {
        return Link::parse(value);
    }
    if let Some(key) = config.peers.get(value) {
        return Ok(Link {
            key: key.to_owned(),
            repo: None,
            name: Some(value.to_owned()),
        });
    }
    Ok(Link {
        key: canonical_key(value)
            .context("enter a peer identity link, full key, or saved label")?,
        repo: None,
        name: None,
    })
}

fn confirm_key(key: &str, confirmed: &str) -> Result<()> {
    ensure!(key == confirmed, "confirm the displayed full public key");
    Ok(())
}

fn apply_grant(
    config: &mut Config,
    repo: &str,
    key: &str,
    label: Option<&str>,
    change: GrantChange<'_>,
) -> Result<Value> {
    let active = config
        .repos
        .get(repo)
        .context("no such registered repository")?;
    let registration = if change.is_admit() {
        verify_registered_repo(active)?;
        Some(
            active
                .registration_id()
                .context("pin the repository before granting access")?
                .to_owned(),
        )
    } else {
        None
    };
    let previous = active.permission(key);
    let result = GrantUpdate {
        change,
        repository: repo,
        key,
        label,
        previous,
        registration: registration.as_deref(),
    }
    .change_config(label.unwrap_or(key), config)?;
    Ok(json!({
        "repo": repo, "key": key,
        "mode": result.effective.map(Permission::label), "prefix": result.prefix,
        "changed": result.changed,
    }))
}

struct Connection {
    target: Repo,
    label: String,
    key: String,
    url: String,
    attach: bool,
}

impl Connection {
    fn preview(config: &Config, path: &Path, value: &str, label: Option<String>) -> Result<Self> {
        let path = checkout_root(Some(path)).context("choose an existing Git checkout")?;
        let target = Repo::register(resolve_repo_path(&path)?)?;
        let (link, label) = contact_target(config, value, label)?;
        let repo = link
            .repo
            .context("use a share link for a peer repository")?;
        let url = share_link(&link.key, Some(&repo), None);
        let attach = needs_remote(config, Some(&target.path), &label, &url)?;
        Ok(Self {
            target,
            label,
            key: link.key,
            url,
            attach,
        })
    }

    fn view(&self) -> Result<Value> {
        Ok(json!({
            "path": self.target.path, "label": self.label, "key": self.key,
            "url": self.url, "attach": self.attach,
            "target_revision": self.target.target_revision()?,
            "fetch_refspec": format!("+refs/heads/*:refs/remotes/{}/*", self.label),
        }))
    }
}

fn future_path(path: &Path) -> Result<PathBuf> {
    ensure!(!path.as_os_str().is_empty(), "enter a destination path");
    let name = path
        .file_name()
        .context("enter a destination directory name")?;
    let parent = path.parent().context("enter a destination directory")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    Ok(resolve_repo_path(parent)?.join(name))
}

fn init(config: &mut Config, path: &Path, name: Option<String>) -> Result<Value> {
    let path = future_path(path)?;
    match path.symlink_metadata() {
        Ok(metadata) => ensure!(
            metadata.is_dir() && path.read_dir()?.next().is_none(),
            "choose a new or empty directory"
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("inspect the destination directory"),
    }
    let name = repo_name(&path, name)?;
    ensure!(
        !config.repos.contains_key(&name),
        "a repository with that name is already registered"
    );
    git_checked(
        crate::webgit::git_command_sync()?
            .args(["init", "--"])
            .arg(&path),
    )
    .map_err(|_| anyhow::anyhow!("Git could not initialize the destination directory"))?;
    insert_repo(config, &name, register_repo(path.clone())?)?;
    Ok(json!({"name": name, "path": path}))
}

async fn clone_repo(config: &Config, path: PathBuf, value: &str) -> Result<Value> {
    let (link, _) = contact_target(config, value, None)?;
    let repository = link
        .repo
        .context("use a share link for a peer repository")?;
    let path = future_path(&path)?;
    ensure!(
        path.symlink_metadata()
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound),
        "choose a destination directory that does not exist"
    );
    let url = share_link(&link.key, Some(&repository), None);
    let mut command = crate::webgit::git_command()?;
    let _helper = crate::webgit::network_helper(&mut command, &url)?;
    let status = timeout(
        Duration::from_secs(120),
        command
            .args(["clone", "--no-recurse-submodules", "--", &url])
            .arg(&path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .context("cloning the peer repository timed out")??;
    ensure!(status.success(), "Git could not clone the peer repository");
    let selector = crate::webgit::remember_clone(path.clone())?;
    Ok(json!({"path": path, "selector": selector}))
}

async fn discover(peer: &str) -> Result<Value> {
    let (key, repositories) = timeout(Duration::from_secs(12), discover_peer(peer))
        .await
        .context("the peer did not respond in time")??;
    let repositories = repositories
        .into_iter()
        .map(|name| json!({"name": name, "url": share_link(&key, Some(&name), Some(peer))}))
        .collect::<Vec<_>>();
    Ok(json!({"peer": peer, "key": key, "repositories": repositories}))
}

pub async fn dispatch(input: Value) -> Result<Value> {
    let op = input
        .get("op")
        .and_then(Value::as_str)
        .context("choose a UI operation")?;
    if matches!(op, "git-detail" | "git-diff" | "git-commit-detail") {
        return crate::webgit::dispatch(input, config::load()?).await;
    }
    if matches!(
        op,
        "git-stage"
            | "git-commit"
            | "git-switch"
            | "git-fetch"
            | "git-pull"
            | "git-push"
            | "git-mode"
            | "git-own-tip"
    ) {
        let config = checked_config(input.get("revision").and_then(Value::as_str))?;
        return crate::webgit::dispatch(input, config).await;
    }

    let Request {
        revision,
        operation,
    } = serde_json::from_value(input)
        .map_err(|_| anyhow::anyhow!("invalid UI operation or arguments"))?;
    let expected = revision.as_deref();
    match operation {
        Operation::Snapshot => snapshot().await,
        Operation::IdentityCreate => inspect(expected, |config| {
            let key = config::secret()?.public().to_string();
            Ok(identity(config, Some(&key)))
        }),
        Operation::IdentityName { name } => mutate(expected, |config| {
            if let Some(name) = &name {
                validate_name(name)?;
            }
            config.identity.name = name;
            Ok(identity(config, public_key()?.as_deref()))
        }),
        Operation::RegisterPreview { path } => {
            let path = checkout_root(Some(&path)).unwrap_or(path);
            let repo = register_repo(path)?;
            let name = repo_name(&repo.path, None).ok();
            Ok(json!({
                "name": name, "path": repo.path, "bare": bare(&repo),
                "target_revision": repo.target_revision()?,
            }))
        }
        Operation::Register {
            path,
            name,
            target_revision,
        } => mutate(expected, |config| {
            let repo = register_repo(path).context(STALE_TARGET)?;
            ensure!(repo.target_revision()? == target_revision, STALE_TARGET);
            repo.verified_git_dir().context(STALE_TARGET)?;
            let path = repo.path.clone();
            let name = repo_name(&path, name)?;
            insert_repo(config, &name, repo)?;
            Ok(json!({"name": name, "path": path}))
        }),
        Operation::Pin { name } => mutate(expected, |config| {
            pin_repo(config, &name)?;
            Ok(json!({"name": name}))
        }),
        Operation::Remove { name } => mutate(expected, |config| {
            remove_repo(config, &name)?;
            Ok(json!({"name": name}))
        }),
        Operation::SavePeer {
            identity,
            label,
            confirmed_key,
        } => mutate(expected, |config| {
            let link = parse_identity(config, &identity)?;
            confirm_key(&link.key, &confirmed_key)?;
            let label = choose_label(config, &link, label)?;
            save_contact(config, &label, &link.key)?;
            Ok(json!({"label": label, "key": link.key}))
        }),
        Operation::Grant {
            repo,
            identity,
            label,
            mode,
            confirmed_key,
        } => mutate(expected, |config| {
            let link = parse_identity(config, &identity)?;
            confirm_key(&link.key, &confirmed_key)?;
            let label = choose_label(config, &link, label)?;
            apply_grant(
                config,
                &repo,
                &link.key,
                Some(&label),
                GrantChange::Admit {
                    permission: Some(mode.into()),
                    event: None,
                },
            )
        }),
        Operation::Revoke {
            repo,
            key,
            mode_only,
            confirmed_key,
        } => mutate(expected, |config| {
            let key = canonical_key(&key)?;
            confirm_key(&key, &confirmed_key)?;
            apply_grant(
                config,
                &repo,
                &key,
                None,
                GrantChange::Revoke {
                    push_only: mode_only,
                },
            )
        }),
        Operation::AdmitEvent {
            event,
            repo,
            label,
            mode,
            confirmed_key,
        } => mutate(expected, |config| {
            ensure!(
                !matches!(mode, Mode::Write),
                "confirm direct writes using a saved peer or explicit identity link"
            );
            let event = activity_view::admission_event(&event)?;
            confirm_key(&event.key, &confirmed_key)?;
            ensure!(
                label.is_some() || config.peers.values().any(|key| key == &event.key),
                "give the peer a local label"
            );
            let link = parse_identity(config, &event.key)?;
            let label = choose_label(config, &link, label)?;
            apply_grant(
                config,
                &repo,
                &event.key,
                Some(&label),
                GrantChange::Admit {
                    permission: Some(mode.into()),
                    event: Some(&event),
                },
            )
        }),
        Operation::Discover { peer } => discover(&peer).await,
        Operation::Activity => activity_view::timeline(),
        Operation::ActivityShow { event } => activity_view::event_details(&event),
        Operation::ActivityClear => inspect(expected, |_| {
            activity::clear()?;
            Ok(json!({"cleared": true}))
        }),
        Operation::Service { action, confirmed } => {
            let action = match action {
                ServiceAction::Start => "start",
                ServiceAction::Stop => "stop",
                ServiceAction::Install => "install",
                ServiceAction::Uninstall => "uninstall",
            };
            if matches!(action, "install" | "uninstall") {
                ensure!(confirmed, "confirm the login startup change");
            }
            inspect(expected, |_| Ok(()))?;
            service::run(action, true).await.map_err(|_| {
                anyhow::anyhow!("the service did not complete the requested operation; check git peer status or doctor")
            })?;
            let status = service::local_status().await;
            if action == "stop" && status.ready {
                bail!("a foreground listener is still running; stop it in its terminal");
            }
            Ok(serde_json::to_value(status)?)
        }
        Operation::Doctor { peer } => {
            if let Some(peer) = peer {
                let count = doctor::check_peer(&peer).await?;
                Ok(json!({"checks": [{
                    "section": "Peer",
                    "message": format!("{peer} responded. {count} repositories are accessible to this identity."),
                }]}))
            } else {
                Ok(json!({"checks": doctor::check_local().await}))
            }
        }
        Operation::Completion { shell } => {
            let shell = completions::Shell::from_str(&shell, false)
                .map_err(|_| anyhow::anyhow!("choose bash, zsh or fish"))?;
            let mut out = Vec::new();
            completions::write(shell, Cli::command(), &mut out)?;
            Ok(json!({"script": String::from_utf8(out)?}))
        }
        Operation::UpdateCheck => {
            let check = tokio::task::spawn_blocking(upgrade::check_latest).await??;
            Ok(serde_json::to_value(check)?)
        }
        Operation::ConnectPreview {
            path,
            identity,
            label,
        } => Connection::preview(&config::load()?, &path, &identity, label)?.view(),
        Operation::Connect {
            path,
            identity,
            label,
            confirmed_key,
            target_revision,
        } => mutate(expected, |config| {
            let connection = Connection::preview(config, &path, &identity, label)?;
            confirm_key(&connection.key, &confirmed_key)?;
            ensure!(
                connection.target.target_revision()? == target_revision,
                STALE_TARGET
            );
            save_contact(config, &connection.label, &connection.key)?;
            connection.target.verified_git_dir().context(STALE_TARGET)?;
            if connection.attach {
                add_git_remote(
                    Some(&connection.target.path),
                    &connection.label,
                    &connection.url,
                )
                .map_err(|_| {
                    anyhow::anyhow!("Git could not add the remote; check its current configuration")
                })?;
            }
            connection.view()
        }),
        Operation::Init { path, name } => mutate(expected, |config| init(config, &path, name)),
        Operation::Clone { path, identity } => {
            let config = checked_config(expected)?;
            clone_repo(&config, path, &identity).await
        }
    }
}
