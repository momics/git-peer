mod config;
mod net;
mod service;
mod upgrade;

use std::env;
use std::ffi::OsStr;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use config::{Config, Repo, canonical_key, validate_name};

#[derive(Parser)]
#[command(name = "git peer", version, about)]
struct Cli {
    /// Accept a new peer after verifying its displayed key out of band
    #[arg(long, global = true)]
    yes: bool,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Print this machine's identity link
    Id,
    /// Save a peer or attach a peer repository as a Git remote
    Add {
        peer_or_repository: String,
        #[arg(long = "as")]
        label: Option<String>,
    },
    /// List shared repositories that a saved peer grants this identity
    Repos { peer: String },
    /// List saved peers and local read grants
    List,
    /// Grant a peer read access to a local repository
    Admit {
        peer: String,
        repository: String,
        #[arg(long = "as")]
        label: Option<String>,
    },
    /// Remove a peer's read access to a local repository
    Revoke { peer: String, repository: String },
    /// Manage local repositories
    Repo {
        #[command(subcommand)]
        command: RepoAction,
    },
    /// Locate or edit the configuration file
    Config {
        #[command(subcommand)]
        command: ConfigAction,
    },
    /// Serve shared repositories in the foreground
    Serve,
    /// Start serving shared repositories in the background
    Start,
    /// Stop the background service
    Stop,
    /// Show service state and readiness
    Status,
    /// Register the per-user service, enable login startup and start it
    Install,
    /// Stop and unregister the per-user service
    Uninstall,
    /// Check for or install the latest release
    Upgrade {
        /// Report whether a newer release exists
        #[arg(long)]
        check: bool,
        /// Require a GitHub build attestation for the release archive
        #[arg(long, conflicts_with = "check")]
        verify: bool,
    },
}

#[derive(Subcommand)]
enum RepoAction {
    /// Register a working tree or bare Git repository
    Add {
        path: PathBuf,
        #[arg(long = "as")]
        name: Option<String>,
    },
    /// Pin an existing registration after verifying its repository path
    Pin { name: String },
    /// List repository registrations and share links
    List,
    /// Remove a repository registration and all its grants
    Remove { name: String },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print the resolved configuration path
    Path,
    /// Open the configuration in the configured editor
    Edit,
}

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

fn read_peer<'a>(config: &'a Config, label: &str) -> Result<&'a str> {
    config
        .peers
        .get(label)
        .map(String::as_str)
        .with_context(|| format!("unknown peer {label:?}"))
}

fn label_binding(config: &Config, label: &str, key: &str) -> Result<()> {
    validate_name(label)?;
    if let Some(existing_key) = config.peers.get(label) {
        ensure!(
            existing_key == key,
            "peer label {label:?} already refers to {existing_key}"
        );
    }
    Ok(())
}

fn choose_label(config: &Config, link: &Link, label: Option<String>, yes: bool) -> Result<String> {
    let label = label
        .or_else(|| {
            link.name
                .as_ref()
                .filter(|name| config.peers.get(*name) == Some(&link.key))
                .cloned()
        })
        .or_else(|| {
            config
                .peers
                .iter()
                .find(|(_, key)| **key == link.key)
                .map(|(name, _)| name.clone())
        })
        .or_else(|| link.name.clone())
        .unwrap_or_else(|| format!("peer-{}", &link.key[..8]));

    label_binding(config, &label, &link.key)?;
    if !config.peers.values().any(|key| *key == link.key) {
        eprintln!("Peer {label}: {}", link.key);
        if !yes {
            ensure!(
                io::stdin().is_terminal(),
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
    Ok(label)
}

fn add(peer_or_repository: &str, label: Option<String>, yes: bool) -> Result<()> {
    let config = config::load()?;
    let (link, label) = if peer_or_repository.starts_with("git+iroh://") {
        (Link::parse(peer_or_repository)?, label)
    } else {
        let (peer, repository) = peer_or_repository
            .split_once('/')
            .context("expected a share link or <peer>/<repository>")?;
        validate_name(repository)?;
        (
            Link {
                key: read_peer(&config, peer)?.to_owned(),
                repo: Some(repository.to_owned()),
                name: Some(peer.to_owned()),
            },
            label.or_else(|| Some(peer.to_owned())),
        )
    };
    let label = choose_label(&config, &link, label, yes)?;
    let attach = match link.repo.as_deref() {
        Some(repo) => {
            let url = share_link(&link.key, Some(repo), None);
            needs_remote(&label, &url)?.then_some(url)
        }
        None => None,
    };

    if !config.peers.contains_key(&label) {
        config::update(|current| {
            label_binding(current, &label, &link.key)?;
            current.peers.insert(label.clone(), link.key.clone());
            Ok(())
        })?;
    }

    if let Some(url) = attach {
        git_checked(Command::new("git").args(["remote", "add", "--no-tags", "--", &label, &url]))
            .context("add Git remote")?;
    }
    if let Some(repo) = link.repo {
        println!("{label}\t{}", share_link(&link.key, Some(&repo), None));
    } else {
        println!("{label}\t{}", link.key);
    }
    Ok(())
}

fn git_checked(command: &mut Command) -> Result<Output> {
    let output = command.output().context("run Git")?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        bail!("Git exited with {}: {}", output.status, message.trim());
    }
    Ok(output)
}

fn needs_remote(label: &str, url: &str) -> Result<bool> {
    git_checked(Command::new("git").args(["rev-parse", "--git-dir"]))
        .context("open the checkout where you want the remote")?;
    let remotes = git_checked(Command::new("git").arg("remote"))?;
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
        let setting = Command::new("git")
            .args(["config", "--get-all", &key])
            .output()
            .context("read remote settings")?;
        ensure!(
            setting.status.success()
                && String::from_utf8_lossy(&setting.stdout).strip_suffix('\n') == Some(expected),
            "Git remote {label:?} already exists with different settings"
        );
    }
    Ok(false)
}

fn grant(
    peer: &str,
    repository: &str,
    label: Option<String>,
    yes: bool,
    allow: bool,
) -> Result<()> {
    let config = config::load()?;
    ensure!(
        config.repos.contains_key(repository),
        "unknown local repository {repository:?}"
    );
    let (label, key) = if peer.starts_with("git+iroh://") {
        let link = Link::parse(peer)?;
        let label = if allow {
            Some(choose_label(&config, &link, label, yes)?)
        } else {
            None
        };
        (label, link.key)
    } else {
        ensure!(label.is_none(), "--as requires a share link");
        (Some(peer.to_owned()), read_peer(&config, peer)?.to_owned())
    };

    config::update(|current| {
        if let Some(label) = &label {
            label_binding(current, label, &key)?;
            if allow {
                current.peers.insert(label.clone(), key.clone());
            }
        }
        let repo = current
            .repos
            .get_mut(repository)
            .with_context(|| format!("unknown local repository {repository:?}"))?;
        if allow {
            repo.read.push(key.clone());
        } else {
            repo.read.retain(|granted| granted != &key);
        }
        Ok(())
    })?;
    let action = if allow { "Granted" } else { "Revoked" };
    println!(
        "{action} read access to {repository} for {}",
        label.as_deref().unwrap_or(&key)
    );
    Ok(())
}

fn register_repo(path: PathBuf) -> Result<Repo> {
    let path = path
        .canonicalize()
        .with_context(|| format!("resolve {}", path.display()))?;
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
    .with_context(|| format!("{} is not a Git repository root", path.display()))?;
    Repo::register(path)
}

fn repo(action: RepoAction) -> Result<()> {
    match action {
        RepoAction::Add { path, name } => {
            let path = path
                .canonicalize()
                .with_context(|| format!("resolve {}", path.display()))?;
            let name = match name {
                Some(name) => name,
                None => path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .context("supply a name with --as")?
                    .to_owned(),
            };
            validate_name(&name)?;

            let repo = register_repo(path)?;
            config::update(|current| {
                ensure!(
                    !current.repos.contains_key(&name),
                    "repository {name:?} is already registered"
                );
                current.repos.insert(name.clone(), repo);
                Ok(())
            })?;
            println!("Registered {name}");
        }
        RepoAction::Pin { name } => {
            config::update(|current| {
                let repo = current
                    .repos
                    .get_mut(&name)
                    .with_context(|| format!("unknown local repository {name:?}"))?;
                if repo.is_pinned() {
                    repo.verified_git_dir()?;
                } else {
                    repo.pin_legacy(register_repo(repo.path.clone())?)?;
                }
                Ok(())
            })?;
            println!("Pinned {name}");
        }
        RepoAction::List => {
            let config = config::load()?;
            let key = config::secret()?.public().to_string();
            for (name, repo) in &config.repos {
                let link = share_link(&key, Some(name), config.identity.name.as_deref());
                if let Err(error) = repo.verified_git_dir() {
                    println!("{name}\t{}\tunavailable: {error:#}", repo.path.display());
                } else {
                    println!("{name}\t{}\t{link}", repo.path.display());
                }
            }
        }
        RepoAction::Remove { name } => {
            config::update(|current| {
                ensure!(
                    current.repos.remove(&name).is_some(),
                    "unknown local repository {name:?}"
                );
                Ok(())
            })?;
            println!("Removed {name}");
        }
    }
    Ok(())
}

fn list() -> Result<()> {
    let config = config::load()?;
    for (label, key) in &config.peers {
        println!("peer\t{label}\t{key}");
    }
    for (name, repo) in &config.repos {
        for key in &repo.read {
            println!("read\t{name}\t{key}");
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

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("git peer: {error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let mut args = env::args_os();
    let program = args.next().context("missing program name")?;
    if Path::new(&program).file_name() == Some(OsStr::new("git-remote-git+iroh")) {
        let url = args
            .last()
            .context("Git remote helper requires a share URL")?;
        return net::helper(url.to_str().context("share URL must be UTF-8")?).await;
    }

    let cli = Cli::parse();
    match cli.command {
        Action::Id => {
            let config = config::load()?;
            let key = config::secret()?.public().to_string();
            println!(
                "{}",
                share_link(&key, None, config.identity.name.as_deref())
            );
        }
        Action::Add {
            peer_or_repository,
            label,
        } => add(&peer_or_repository, label, cli.yes)?,
        Action::Repos { peer } => {
            let config = config::load()?;
            let key = read_peer(&config, &peer)?;
            for repo in net::repos(key).await? {
                validate_name(&repo)?;
                println!("{repo}\t{}", share_link(key, Some(&repo), Some(&peer)));
            }
        }
        Action::List => list()?,
        Action::Admit {
            peer,
            repository,
            label,
        } => grant(&peer, &repository, label, cli.yes, true)?,
        Action::Revoke { peer, repository } => grant(&peer, &repository, None, cli.yes, false)?,
        Action::Repo { command } => repo(command)?,
        Action::Config {
            command: ConfigAction::Path,
        } => println!("{}", config::config_path()?.display()),
        Action::Config {
            command: ConfigAction::Edit,
        } => edit_config()?,
        Action::Serve => net::serve().await?,
        Action::Start => service::run("start").await?,
        Action::Stop => service::run("stop").await?,
        Action::Status => service::run("status").await?,
        Action::Install => service::run("install").await?,
        Action::Uninstall => service::run("uninstall").await?,
        Action::Upgrade { check, verify } => upgrade::run(check, verify).await?,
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
