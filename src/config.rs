use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use iroh::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub identity: Identity,
    pub peers: BTreeMap<String, String>,
    pub repos: BTreeMap<String, Repo>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Identity {
    pub name: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    pub path: PathBuf,
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pin: Option<RepositoryPin>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DirectoryPin {
    path: PathBuf,
    file_id: String,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct RepositoryPin {
    root: DirectoryPin,
    git_dir: DirectoryPin,
    common_dir: DirectoryPin,
}

impl DirectoryPin {
    fn capture(path: &Path) -> Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("resolve {}", path.display()))?;
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(metadata.is_dir(), "{} must be a directory", path.display());
        let file_id = format!("{}:{}", metadata.dev(), metadata.ino());
        Ok(Self { path, file_id })
    }
}

/// Read a Git directory pointer without following symlinks or opening special files.
fn read_pointer(path: &Path) -> Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "{} must be a regular file",
        path.display()
    );
    let mut contents = String::new();
    file.take(8193).read_to_string(&mut contents)?;
    ensure!(contents.len() <= 8192, "Git directory pointer is too long");
    let value = contents.trim_end_matches(['\r', '\n']);
    ensure!(
        !value.is_empty() && !value.contains(['\r', '\n', '\0']),
        "invalid Git directory pointer"
    );
    Ok(value.to_owned())
}

impl RepositoryPin {
    fn capture(path: &Path) -> Result<Self> {
        let root = DirectoryPin::capture(path)?;
        ensure!(root.path == path, "registered repository path has changed");
        let dot_git = path.join(".git");
        let git_dir = match fs::symlink_metadata(&dot_git) {
            Ok(metadata) if metadata.is_file() => {
                let gitfile = read_pointer(&dot_git)?;
                let target = gitfile
                    .strip_prefix("gitdir: ")
                    .context("invalid Git worktree pointer")?;
                DirectoryPin::capture(&path.join(target))?
            }
            Ok(_) => DirectoryPin::capture(&dot_git)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => DirectoryPin::capture(path)?,
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", dot_git.display()));
            }
        };
        let common_file = git_dir.path.join("commondir");
        let common_dir = match fs::symlink_metadata(&common_file) {
            Ok(_) => DirectoryPin::capture(&git_dir.path.join(read_pointer(&common_file)?))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                DirectoryPin::capture(&git_dir.path)?
            }
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", common_file.display()));
            }
        };
        Ok(Self {
            root,
            git_dir,
            common_dir,
        })
    }
}

impl Repo {
    pub fn register(path: PathBuf) -> Result<Self> {
        let pin = Some(RepositoryPin::capture(&path)?);
        Ok(Self {
            path,
            read: Vec::new(),
            pin,
        })
    }

    pub fn is_pinned(&self) -> bool {
        self.pin.is_some()
    }

    pub fn pin_legacy(&mut self, registered: Self) -> Result<()> {
        ensure!(
            !self.is_pinned(),
            "repository already pinned; remove and add it to approve a replacement"
        );
        self.path = registered.path;
        self.pin = registered.pin;
        Ok(())
    }

    pub fn verified_git_dir(&self) -> Result<PathBuf> {
        let pin = self
            .pin
            .as_ref()
            .context("repository is unpinned; run git peer repo pin <name>")?;
        let current = RepositoryPin::capture(&self.path)?;
        ensure!(pin == &current, "registered repository storage has changed");
        Ok(current.git_dir.path)
    }
}

fn xdg_dir(variable: &str, fallback: &str) -> Result<PathBuf> {
    let root = env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let root = match root {
        Some(root) => root,
        None => env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .with_context(|| {
                format!("HOME must be an absolute path when {variable} is unset or relative")
            })?
            .join(fallback),
    };
    Ok(root.join("git-peer"))
}

pub fn config_dir() -> Result<PathBuf> {
    let dir = xdg_dir("XDG_CONFIG_HOME", ".config")?;
    #[cfg(target_os = "macos")]
    if env::var_os("XDG_CONFIG_HOME").is_none() {
        return macos_config_dir(dir);
    }
    Ok(dir)
}

#[cfg(target_os = "macos")]
fn macos_config_dir(default: PathBuf) -> Result<PathBuf> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    // A symlink or an inaccessible path may represent an existing policy.
    if !matches!(fs::symlink_metadata(&default), Err(error) if error.kind() == io::ErrorKind::NotFound)
    {
        return Ok(default);
    }

    let root = default
        .parent()
        .context("missing default configuration root")?;
    let home = root.parent().context("missing home directory")?;
    let fallback = home.join("Library/Application Support/git-peer");
    if !matches!(fs::symlink_metadata(&fallback), Err(error) if error.kind() == io::ErrorKind::NotFound)
    {
        return Ok(fallback);
    }

    if fs::metadata(root).is_ok_and(|metadata| metadata.is_dir()) {
        let path = CString::new(root.as_os_str().as_bytes())?;
        // SAFETY: path is a NUL-terminated string valid for the duration of the call.
        let result = unsafe {
            libc::faccessat(
                libc::AT_FDCWD,
                path.as_ptr(),
                libc::W_OK | libc::X_OK,
                libc::AT_EACCESS,
            )
        };
        if result == -1
            && matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::EACCES | libc::EROFS)
            )
        {
            return Ok(fallback);
        }
    }

    Ok(default)
}

pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

pub fn data_dir() -> Result<PathBuf> {
    xdg_dir("XDG_DATA_HOME", ".local/share")
}

pub fn ensure_data_dir() -> Result<PathBuf> {
    let dir = data_dir()?;
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)
        .with_context(|| format!("create {}", dir.display()))?;
    let metadata =
        fs::symlink_metadata(&dir).with_context(|| format!("inspect {}", dir.display()))?;
    ensure!(
        metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
        "{} must be a directory accessible only to its owner",
        dir.display()
    );
    Ok(dir)
}

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 100
            && name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            && !name.contains("..")
            && !name.ends_with('.')
            && !name.ends_with(".lock"),
        "invalid name {name:?}; use letters, numbers, hyphens, underscores or single periods"
    );
    Ok(())
}

pub fn canonical_key(key: &str) -> Result<String> {
    let key: PublicKey = key
        .parse()
        .context("invalid iroh public key (expected 64 hexadecimal or 52 base32 characters)")?;
    Ok(key.to_string())
}

impl Config {
    fn validate(&mut self) -> Result<()> {
        if let Some(name) = &self.identity.name {
            validate_name(name)?;
        }

        for (name, key) in &mut self.peers {
            validate_name(name)?;
            *key = canonical_key(key).with_context(|| format!("peer {name}"))?;
        }

        for (name, repo) in &mut self.repos {
            validate_name(name)?;
            ensure!(
                repo.path.is_absolute(),
                "repository {name} needs an absolute path"
            );
            for key in &mut repo.read {
                *key = canonical_key(key).with_context(|| format!("read grant for {name}"))?;
            }
            repo.read.sort();
            repo.read.dedup();
        }
        Ok(())
    }
}

fn owned(metadata: &fs::Metadata) -> bool {
    // SAFETY: geteuid takes no arguments and has no memory preconditions.
    metadata.uid() == unsafe { libc::geteuid() }
}

fn verify_config_dir(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    ensure!(
        metadata.is_dir() && owned(metadata) && metadata.mode() & 0o022 == 0,
        "{} must be a directory owned by the current user without group or other write access",
        path.display()
    );
    Ok(())
}

fn ensure_config_dir() -> Result<PathBuf> {
    let dir = config_dir()?;
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)
        .with_context(|| format!("create {}", dir.display()))?;
    verify_config_dir(&dir, &fs::symlink_metadata(&dir)?)?;
    Ok(dir)
}

fn open_config(path: &Path) -> Result<Option<File>> {
    let dir = path.parent().context("configuration path has no parent")?;
    match fs::symlink_metadata(dir) {
        Ok(metadata) => verify_config_dir(dir, &metadata)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("inspect {}", dir.display())),
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("open {} (must not be a symlink)", path.display()));
        }
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && owned(&metadata) && metadata.mode() & 0o022 == 0,
        "{} must be a regular file owned by the current user without group or other write access",
        path.display()
    );
    Ok(Some(file))
}

pub fn load() -> Result<Config> {
    let path = config_path()?;
    let Some(mut file) = open_config(&path)? else {
        return Ok(Config::default());
    };
    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .with_context(|| format!("read {}", path.display()))?;
    let mut config: Config =
        toml::from_str(&contents).with_context(|| format!("parse {}", path.display()))?;
    config
        .validate()
        .with_context(|| format!("validate {}", path.display()))?;
    Ok(config)
}

fn lock(dir: &Path, name: &str) -> Result<File> {
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(name);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && owned(&metadata) && metadata.mode() & 0o022 == 0,
        "{} must be a regular file owned by the current user without group or other write access",
        path.display()
    );
    FileExt::lock_exclusive(&file).with_context(|| format!("lock {}", path.display()))?;
    Ok(file)
}

pub fn update(change: impl FnOnce(&mut Config) -> Result<()>) -> Result<()> {
    let dir = ensure_config_dir()?;
    let _lock = lock(&dir, "config.lock")?;
    let mut config = load()?;
    change(&mut config)?;
    config.validate()?;
    let path = config_path()?;
    let mut file = NamedTempFile::new_in(&dir)?;
    file.write_all(toml::to_string_pretty(&config)?.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(&path)
        .with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

pub fn ensure_config_file() -> Result<()> {
    let dir = ensure_config_dir()?;
    let _lock = lock(&dir, "config.lock")?;
    let path = config_path()?;
    if open_config(&path)?.is_some() {
        return Ok(());
    }
    let mut file = NamedTempFile::new_in(&dir)?;
    file.write_all(toml::to_string_pretty(&Config::default())?.as_bytes())?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(&path) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error).with_context(|| format!("create {}", path.display())),
    }
}

pub fn secret() -> Result<SecretKey> {
    let dir = ensure_data_dir()?;
    let _lock = lock(&dir, "identity.lock")?;
    let path = dir.join("identity.key");
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file() && metadata.permissions().mode() & 0o777 == 0o600,
                "{} must be a regular file with permissions 0600",
                path.display()
            );
            let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
            let Ok(bytes) = bytes.as_slice().try_into() else {
                bail!("invalid identity key at {}", path.display());
            };
            Ok(SecretKey::from_bytes(bytes))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let key = SecretKey::generate();
            let mut file = NamedTempFile::new_in(&dir)?;
            file.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(&key.to_bytes())?;
            file.as_file().sync_all()?;
            file.persist_noclobber(&path)
                .with_context(|| format!("create {}", path.display()))?;
            Ok(key)
        }
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn macos_keeps_the_default_when_available_and_reuses_an_existing_fallback() -> Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path().join(".config");
        let default = root.join("git-peer");
        let fallback = home.path().join("Library/Application Support/git-peer");
        assert_eq!(macos_config_dir(default.clone())?, default);
        fs::create_dir(&root)?;
        assert_eq!(macos_config_dir(default.clone())?, default);
        fs::create_dir_all(&fallback)?;
        assert_eq!(macos_config_dir(default.clone())?, fallback);
        fs::create_dir(&default)?;
        assert_eq!(macos_config_dir(default.clone())?, default);
        fs::remove_dir(&default)?;
        symlink(root.join("missing"), &default)?;
        assert_eq!(macos_config_dir(default.clone())?, default);
        Ok(())
    }

    #[test]
    fn macos_falls_back_when_default_parent_cannot_be_written() -> Result<()> {
        // Root may write to a directory regardless of the owner-write bit.
        if owned(&fs::metadata("/")?) {
            return Ok(());
        }
        let home = tempfile::tempdir()?;
        let root = home.path().join(".config");
        fs::DirBuilder::new().mode(0o555).create(&root)?;
        let result = macos_config_dir(root.join("git-peer"));
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        assert_eq!(
            result?,
            home.path().join("Library/Application Support/git-peer")
        );
        Ok(())
    }
}
