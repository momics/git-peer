use std::env;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

const LATEST_URL: &str = "https://api.github.com/repos/momics/git-peer/releases/latest";
const DOWNLOADER: &str = include_str!("../scripts/download.sh");

#[derive(Deserialize)]
struct Release {
    tag_name: String,
}

fn version_parts(value: &str) -> Option<[u64; 3]> {
    let mut parts = value.split('.');
    let mut version = [0; 3];
    for number in &mut version {
        let part = parts.next()?;
        if !part.bytes().all(|byte| byte.is_ascii_digit())
            || (part.starts_with('0') && part.len() > 1)
        {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some(version)
}

fn latest_release() -> Result<Release> {
    let response = Command::new("curl")
        .args([
            "-q",
            "--proto",
            "=https",
            "--connect-timeout",
            "15",
            "--max-time",
            "60",
            "-fsS",
            LATEST_URL,
        ])
        .output()
        .context("run curl to look up the latest release")?;
    ensure!(
        response.status.success(),
        "release lookup failed with {}",
        response.status
    );
    serde_json::from_slice(&response.stdout).context("read latest release metadata")
}

fn binary_version(executable: &Path) -> Result<[u64; 3]> {
    let output = Command::new(executable)
        .arg("--version")
        .output()
        .context("run git peer --version")?;
    ensure!(output.status.success(), "git peer --version failed");
    std::str::from_utf8(&output.stdout)?
        .trim_end()
        .strip_prefix("git peer ")
        .and_then(version_parts)
        .context("unexpected git peer version output")
}

#[derive(serde::Serialize)]
pub struct UpgradeCheck {
    pub current: &'static str,
    pub latest: String,
    pub available: bool,
}

pub fn check_latest() -> Result<UpgradeCheck> {
    let release = latest_release()?;
    let latest = release
        .tag_name
        .strip_prefix('v')
        .and_then(version_parts)
        .context("latest release must have a stable vX.Y.Z tag")?;
    let current = env!("CARGO_PKG_VERSION");
    let version = version_parts(current).context("current version must be X.Y.Z")?;
    Ok(UpgradeCheck {
        current,
        latest: release.tag_name,
        available: latest > version,
    })
}

pub async fn run(check: bool, verify: bool) -> Result<()> {
    let running = (!check).then(env::current_exe);
    let status = check_latest()?;
    let current_text = status.current;
    if !status.available {
        println!(
            "No upgrade available. Installed version is {current_text}. Latest release is {}.",
            status.latest
        );
        return Ok(());
    }
    if check {
        println!("Upgrade available: {current_text} → {}", status.latest);
        return Ok(());
    }
    let release = Release {
        tag_name: status.latest,
    };
    let latest = version_parts(&release.tag_name[1..]).context("invalid latest version")?;

    let executable = running
        .context("missing installation path")??
        .canonicalize()?;
    let dir = executable
        .parent()
        .context("missing installation directory")?;
    let helper = dir.join("git-remote-git+iroh");
    ensure!(
        executable.file_name() == Some("git-peer".as_ref())
            && fs::read_link(helper).is_ok_and(|link| link == Path::new("git-peer")),
        "upgrading requires git-peer and its adjacent Git remote helper symlink"
    );
    // SAFETY: geteuid has no arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    let metadata = executable.metadata()?;
    ensure!(
        uid != 0 && metadata.uid() == uid && dir.metadata()?.uid() == uid,
        "upgrading requires a user-owned installation and a non-root account"
    );
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(".git-peer-upgrade.lock"))
        .context("open upgrade lock")?;
    ensure!(lock.metadata()?.is_file(), "invalid upgrade lock");
    fs2::FileExt::lock_exclusive(&lock).context("lock installation for upgrade")?;
    if binary_version(&executable)? >= latest {
        println!("No upgrade available. This installation is up to date.");
        return Ok(());
    }

    let stage = tempfile::NamedTempFile::new_in(dir).context("stage git-peer upgrade")?;
    let mut downloader = Command::new("sh");
    downloader.args(["-c", DOWNLOADER, "git-peer-download", "--stage"]);
    downloader.arg(stage.path());
    if verify {
        downloader.arg("--verify");
    }
    let status = downloader
        .arg(&release.tag_name)
        .status()
        .context("run the embedded release downloader")?;
    ensure!(status.success(), "release download failed");
    stage
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    stage.as_file().sync_all()?;
    let stage = stage.into_temp_path();
    ensure!(
        binary_version(&stage)? == latest,
        "downloaded binary version does not match the release tag"
    );
    if cfg!(feature = "web-ui") {
        ensure!(
            Command::new(&stage)
                .args(["ui", "--help"])
                .output()
                .context("check local UI support in the downloaded binary")?
                .status
                .success(),
            "downloaded binary lacks local UI support"
        );
    }
    stage
        .persist(&executable)
        .context("replace installed git-peer")?;
    println!("Upgraded git peer to {}.", release.tag_name);
    crate::service::restart_after_upgrade(&executable)
        .await
        .context("git peer was upgraded, but service restart could not be completed")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_versions_compare_numerically() {
        assert!(version_parts("1.10.0") > version_parts("1.2.9"));
        assert_eq!(version_parts("0.0.0"), Some([0, 0, 0]));
        for invalid in [
            "v1.2.3", "01.2.3", "1.2", "1.2.3.4", "1.2.3-rc", "1.2.+3", "1.2.3\n",
        ] {
            assert_eq!(version_parts(invalid), None);
        }
    }
}
