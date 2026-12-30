use std::env;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::time::timeout;

use crate::{config, diagnostics::Diagnostic, net, service, ui};

pub async fn check_peer(peer: &str) -> Result<usize> {
    let config = config::load()?;
    let key = config
        .peers
        .get(peer)
        .context(Diagnostic::new(format!("unknown peer {peer:?}")).hint("git peer list"))?;
    config::existing_secret()?.context(
        Diagnostic::new("there is no local identity to use for a peer check")
            .hint("Run git peer id to create an identity and share the link with the host."),
    )?;
    let repos = timeout(Duration::from_secs(12), net::repos(key))
        .await
        .context(
            Diagnostic::new("the peer check did not finish in time")
                .hint("Ask the host to check git peer status and confirm serving is active."),
        )??;
    Ok(repos.len())
}

#[derive(serde::Serialize)]
pub struct Check {
    pub section: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
}

impl Check {
    fn new(section: &'static str, message: impl Into<String>) -> Self {
        Self {
            section,
            message: message.into(),
            commands: Vec::new(),
        }
    }

    fn command(mut self, command: impl Into<String>) -> Self {
        self.commands.push(command.into());
        self
    }
}

pub async fn check_local() -> Vec<Check> {
    let mut checks = vec![
        if net::trusted_git().is_ok() {
            Check::new("Installation", "Git available")
        } else {
            Check::new(
                "Installation",
                "Git unavailable or its executable is not trusted",
            )
            .command("git --version")
        },
        if helper_on_path() {
            Check::new("Installation", "Git remote helper found")
        } else {
            Check::new("Installation", "Git remote helper missing from PATH")
                .command("command -v git-remote-git+iroh")
        },
    ];
    let config = config::load().ok();
    checks.push(if config.is_some() {
        Check::new("Installation", "Configuration readable")
    } else {
        Check::new("Installation", "Configuration needs attention")
            .command("git peer config path")
            .command("git peer config edit")
    });
    checks.push(match config::existing_secret() {
        Ok(Some(key)) => Check::new(
            "Installation",
            format!(
                "Identity available ({})",
                ui::short_key(&key.public().to_string())
            ),
        ),
        Ok(None) => Check::new("Installation", "No identity exists yet").command("git peer id"),
        Err(_) => Check::new(
            "Installation",
            "Identity needs attention. Check ownership and permissions (0600).",
        ),
    });
    let listener = match timeout(Duration::from_secs(2), net::readiness()).await {
        Ok(Ok(net::Readiness::Ready { .. })) => "Local listener responding",
        Ok(Ok(net::Readiness::ConfigurationError(_))) => "Listener configuration needs attention",
        Ok(Err(err))
            if err.downcast_ref::<io::Error>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                )
            }) =>
        {
            "Local listener stopped"
        }
        _ => "Local listener readiness unavailable",
    };
    checks.push(Check::new("Service", listener));
    checks.push(Check::new(
        "Service",
        format!("Login startup {}", service::autostart_state()),
    ));
    if let Some(config) = config {
        if config.repos.is_empty() {
            checks.push(
                Check::new("Repositories", "No checkouts are registered")
                    .command(ui::repo_add_command()),
            );
        }
        for (name, repo) in config.repos {
            let state = match ui::repo_state(&repo) {
                ui::RepoState::Unpinned => "needs confirmation",
                ui::RepoState::Unavailable => "unavailable",
                ui::RepoState::Available if repo.read.is_empty() => "available, no readers",
                ui::RepoState::Available => "available",
            };
            let mut check = Check::new("Repositories", format!("{}  {state}", ui::escaped(&name)));
            if !matches!(state, "available" | "available, no readers") {
                check = check.command("git peer repo list");
            }
            checks.push(check);
        }
    }
    checks
}

pub async fn run(peer: Option<&str>) -> Result<()> {
    if let Some(peer) = peer {
        let count = check_peer(peer).await?;
        println!(
            "{} responded. {count} repositories are accessible to this identity.",
            ui::escaped(peer),
        );
        return Ok(());
    }

    let mut section = None;
    for check in check_local().await {
        if section != Some(check.section) {
            if section.is_some() {
                println!();
            }
            println!("{}", ui::heading(check.section));
            section = Some(check.section);
        }
        println!("  {}", check.message);
        for command in check.commands {
            ui::command(&command);
        }
    }
    Ok(())
}

fn helper_on_path() -> bool {
    env::var_os("PATH").is_some_and(|path| {
        env::split_paths(&path).any(|dir| {
            let helper = Path::new(&dir).join("git-remote-git+iroh");
            helper
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
    })
}
