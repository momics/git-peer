use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};

use crate::{config, diagnostics::Diagnostic, net, ui};

pub fn link_output(url: &str, copy: bool) -> Result<()> {
    println!("{url}");
    if !copy {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    let commands = [("pbcopy", &[] as &[&str])];
    #[cfg(not(target_os = "macos"))]
    let commands = [
        ("wl-copy", &[] as &[&str]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (program, args) in commands {
        let Ok(mut child) = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let copied = child
            .stdin
            .take()
            .is_some_and(|mut input| input.write_all(url.as_bytes()).is_ok());
        if child.wait().is_ok_and(|status| status.success()) && copied {
            return Ok(());
        }
    }

    Err(Diagnostic::new("could not copy the link to the clipboard")
        .hint("Copy the complete link printed above.")
        .into())
}

pub async fn summary(copy: bool, json: bool) -> Result<()> {
    let cwd = std::env::current_dir()?.canonicalize()?;
    let path = crate::checkout_root(None).map_or(Ok(cwd), |root| root.canonicalize())?;
    let config = config::load()?;
    let mut matching = config.repos.iter().filter(|(_, repo)| repo.path == path);
    let Some((name, repo)) = matching.next() else {
        return Err(
            Diagnostic::new("this checkout does not have a repository registration")
                .hint("Check registered projects.\n  git peer repo list")
                .into(),
        );
    };
    ensure!(
        matching.next().is_none(),
        "several registrations use this checkout; choose one with git peer repo url <name>"
    );
    crate::verify_registered_repo(repo)?;
    let owner = config::existing_secret()?
        .context("this machine has no identity; run git peer id to create one")?
        .public()
        .to_string();
    let url = crate::share_link(&owner, Some(name), config.identity.name.as_deref());
    let state = match tokio::time::timeout(Duration::from_millis(500), net::readiness()).await {
        Ok(Ok(net::Readiness::Ready { .. })) => "running",
        Ok(Ok(net::Readiness::ConfigurationError(_))) => "configuration needs attention",
        Ok(Err(error))
            if error.downcast_ref::<std::io::Error>().is_some_and(|cause| {
                matches!(
                    cause.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                )
            }) =>
        {
            "stopped"
        }
        _ => "unknown",
    };

    if copy {
        return link_output(&url, true);
    }
    if json {
        println!(
            "{}",
            serde_json::json!({
                "name": name, "path": repo.path, "readers": repo.read, "state": state, "url": url,
            })
        );
        return Ok(());
    }
    println!(
        "{}\nLocation   {}\nReaders    {}\nListener   {state}\n\n{url}",
        ui::heading(name),
        ui::display_path(&repo.path),
        ui::readers(&config, repo)
    );
    Ok(())
}
