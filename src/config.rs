use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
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
    xdg_dir("XDG_CONFIG_HOME", ".config")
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
    let key: PublicKey = key.parse().context("invalid iroh public key")?;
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

pub fn load() -> Result<Config> {
    let path = config_path()?;
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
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
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    FileExt::lock_exclusive(&file).with_context(|| format!("lock {}", path.display()))?;
    Ok(file)
}

pub fn update(change: impl FnOnce(&mut Config) -> Result<()>) -> Result<()> {
    let dir = config_dir()?;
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
    let dir = config_dir()?;
    let _lock = lock(&dir, "config.lock")?;
    let path = config_path()?;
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
