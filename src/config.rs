use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Permission {
    Read,
    Push,
    Write,
}

impl Permission {
    pub fn label(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Push => "push",
            Self::Write => "write",
        }
    }

    pub fn changes_destination(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Push, Self::Write) | (Self::Write, Self::Push)
        )
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    pub path: PathBuf,
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    push: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    write: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    inboxes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pin: Option<RepositoryPin>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
struct DirectoryPin {
    path: PathBuf,
    file_id: String,
}

#[derive(Deserialize, Serialize, PartialEq, Eq, Hash)]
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
            push: Vec::new(),
            write: Vec::new(),
            inboxes: BTreeMap::new(),
            registration: Some(new_registration_id()),
            pin,
        })
    }

    #[cfg(feature = "web-ui")]
    pub fn target_revision(&self) -> Result<String> {
        use std::hash::{DefaultHasher, Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        self.pin
            .as_ref()
            .context("missing repository pin")?
            .hash(&mut hasher);
        Ok(format!("{:016x}", hasher.finish()))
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
        self.registration = registered.registration;
        Ok(())
    }

    pub fn ensure_registration(&mut self) -> Result<()> {
        self.verified_git_dir()?;
        if self.registration.is_none() {
            self.registration = Some(new_registration_id());
        }
        Ok(())
    }

    pub fn registration_id(&self) -> Option<&str> {
        self.registration.as_deref()
    }

    pub fn permission(&self, key: &str) -> Option<Permission> {
        if self.write.iter().any(|entry| entry == key) {
            Some(Permission::Write)
        } else if self.push.iter().any(|entry| entry == key) {
            Some(Permission::Push)
        } else if self.read.iter().any(|entry| entry == key) {
            Some(Permission::Read)
        } else {
            None
        }
    }

    pub fn inbox_prefix(&self, key: &str) -> Option<&str> {
        self.inboxes.get(key).map(String::as_str)
    }

    pub fn inbox_prefixes(&self) -> impl Iterator<Item = &str> {
        self.inboxes.values().map(String::as_str)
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

fn new_registration_id() -> String {
    iroh::SecretKey::generate().public().to_string()[..32].to_owned()
}

fn repository_git(git: &Path, git_dir: &Path) -> Command {
    let mut command = Command::new(git);
    for (name, _) in env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(name);
        }
    }
    command.arg("--git-dir").arg(git_dir);
    command
}

impl Repo {
    pub fn verified_write_git_dir(&self, git: &Path) -> Result<PathBuf> {
        let git_dir = self.verified_git_dir()?;
        let pin = self.pin.as_ref().context("missing repository pin")?;
        ensure!(
            pin.root == pin.git_dir && pin.git_dir == pin.common_dir,
            "direct writes require a bare repository"
        );
        let output = repository_git(git, &git_dir)
            .args(["rev-parse", "--is-bare-repository"])
            .output()
            .context("check whether the repository is bare")?;
        ensure!(
            output.status.success() && output.stdout == b"true\n",
            "direct writes require a bare repository"
        );
        let worktrees = git_dir.join("worktrees");
        match fs::read_dir(&worktrees) {
            Ok(mut entries) => ensure!(
                entries.next().is_none(),
                "direct writes require a bare repository without attached worktrees"
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", worktrees.display()));
            }
        }
        Ok(git_dir)
    }

    pub fn verify_inbox(&self, git: &Path, key: &str) -> Result<&str> {
        let prefix = self
            .inbox_prefix(key)
            .context("peer has no reserved inbox prefix")?;
        self.check_inbox(git, prefix, false)?;
        Ok(prefix)
    }

    fn check_inbox(&self, git: &Path, prefix: &str, fresh: bool) -> Result<()> {
        validate_name(prefix)?;
        let git_dir = self.verified_git_dir()?;
        let pin = self.pin.as_ref().context("missing repository pin")?;
        let namespace = format!("refs/remotes/{prefix}");
        let output = repository_git(git, &git_dir)
            .arg("remote")
            .output()
            .context("inspect repository Git remotes")?;
        ensure!(
            output.status.success(),
            "could not inspect repository Git remotes"
        );
        ensure!(
            !std::str::from_utf8(&output.stdout)?
                .lines()
                .any(|name| ref_paths_overlap(name, prefix)),
            "inbox prefix {prefix:?} conflicts with an existing Git remote"
        );

        let output = repository_git(git, &git_dir)
            .args([
                "config",
                "--includes",
                "-z",
                "--get-regexp",
                r"^remote\..*\.fetch$",
            ])
            .output()
            .context("inspect repository Git fetch refspecs")?;
        ensure!(
            output.status.success() || output.status.code() == Some(1),
            "could not inspect repository Git fetch refspecs"
        );
        for entry in std::str::from_utf8(&output.stdout)?.split_terminator('\0') {
            let (_, refspec) = entry
                .split_once('\n')
                .context("invalid Git fetch refspec")?;
            if let Some((_, destination)) = refspec.split_once(':') {
                ensure!(
                    !refspec_intersects(destination, &namespace),
                    "inbox prefix {prefix:?} conflicts with an existing Git fetch refspec"
                );
            }
        }

        let output = repository_git(git, &git_dir)
            .args([
                "for-each-ref",
                "--format=%(refname)%00%(symref)",
                "refs/remotes",
            ])
            .output()
            .context("inspect existing inbox refs")?;
        ensure!(
            output.status.success(),
            "could not inspect existing inbox refs"
        );
        for record in std::str::from_utf8(&output.stdout)?.lines() {
            let (name, symbolic) = record.split_once('\0').context("invalid Git ref listing")?;
            if !ref_paths_overlap(name, &namespace) {
                continue;
            }
            ensure!(
                !fresh && !name.eq_ignore_ascii_case(&namespace) && symbolic.is_empty(),
                "inbox prefix {prefix:?} conflicts with an existing Git ref"
            );
        }

        let remotes = pin.common_dir.path.join("refs/remotes");
        for dir in [
            remotes.parent().context("invalid refs directory")?,
            &remotes,
        ] {
            match fs::symlink_metadata(dir) {
                Ok(metadata) => ensure!(
                    metadata.is_dir(),
                    "Git inbox parent is not a regular directory"
                ),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error).context("inspect Git inbox parent"),
            }
        }
        let inbox = remotes.join(prefix);
        match fs::symlink_metadata(&inbox) {
            Ok(metadata) if metadata.is_dir() => check_loose_inbox_refs(&inbox, fresh),
            Ok(_) => bail!("inbox prefix {prefix:?} conflicts with an existing loose Git ref"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("inspect Git inbox directory"),
        }
    }

    pub fn set_permission(
        &mut self,
        git: Option<&Path>,
        key: &str,
        label: Option<&str>,
        permission: Option<Permission>,
    ) -> Result<()> {
        match permission {
            Some(Permission::Push) => {
                let git = git.context("submission permissions require Git")?;
                self.ensure_registration()?;
                if self.inbox_prefix(key).is_some() {
                    self.verify_inbox(git, key)?;
                } else {
                    let prefix = label.context("submission access requires a saved peer label")?;
                    ensure!(
                        !self
                            .inbox_prefixes()
                            .any(|existing| existing.eq_ignore_ascii_case(prefix)),
                        "inbox prefix {prefix:?} is reserved for a different key"
                    );
                    self.check_inbox(git, prefix, true)?;
                    self.inboxes.insert(key.to_owned(), prefix.to_owned());
                }
            }
            Some(Permission::Write) => {
                self.ensure_registration()?;
                self.verified_write_git_dir(git.context("write permissions require Git")?)?;
            }
            _ => {}
        }

        self.read.retain(|entry| entry != key);
        self.push.retain(|entry| entry != key);
        self.write.retain(|entry| entry != key);
        if permission.is_some() {
            self.read.push(key.to_owned());
        }
        match permission {
            Some(Permission::Push) => self.push.push(key.to_owned()),
            Some(Permission::Write) => self.write.push(key.to_owned()),
            _ => {}
        }
        Ok(())
    }
}

fn ref_paths_overlap(left: &str, right: &str) -> bool {
    let left = left.to_ascii_lowercase();
    let right = right.to_ascii_lowercase();
    left == right
        || left
            .strip_prefix(&right)
            .is_some_and(|tail| tail.starts_with('/'))
        || right
            .strip_prefix(&left)
            .is_some_and(|tail| tail.starts_with('/'))
}

fn refspec_intersects(destination: &str, namespace: &str) -> bool {
    if destination.is_empty() {
        return false;
    }
    if let Some((stem, _)) = destination.split_once('*') {
        let stem = stem.to_ascii_lowercase();
        let namespace = format!("{}/", namespace.to_ascii_lowercase());
        namespace.starts_with(&stem) || stem.starts_with(&namespace)
    } else {
        ref_paths_overlap(destination, namespace)
    }
}

fn check_loose_inbox_refs(directory: &Path, fresh: bool) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            check_loose_inbox_refs(&entry.path(), fresh)?;
        } else {
            ensure!(
                file_type.is_file(),
                "inbox conflicts with an existing loose Git ref"
            );
            let path = entry.path();
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            ensure!(
                file.metadata()?.is_file(),
                "inbox Git ref is not a regular file"
            );
            let mut prefix = Vec::new();
            file.take(4).read_to_end(&mut prefix)?;
            ensure!(
                prefix != b"ref:",
                "inbox conflicts with an existing symbolic Git ref"
            );
            ensure!(!fresh, "inbox conflicts with an existing loose Git ref");
        }
    }
    Ok(())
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
    let rule = if name.is_empty() || name.len() > 100 {
        "use 1 to 100 characters"
    } else if !name.as_bytes()[0].is_ascii_alphanumeric() {
        "start with a letter or number"
    } else if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    {
        "use ASCII letters, numbers, hyphens, underscores or periods"
    } else if name.contains("..") {
        "use single periods"
    } else if name.ends_with('.') || name.ends_with(".lock") {
        "end without a period or .lock"
    } else {
        return Ok(());
    };
    Err(
        crate::diagnostics::Diagnostic::new(format!("invalid name: {rule}"))
            .hint("Choose a valid name, for example --as team-app.")
            .into(),
    )
}

pub fn suggest_name<'a>(
    input: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let limit = match input.len() {
        0..=2 | 101.. => return None,
        3..=4 => 1,
        _ => 2,
    };
    let input = input.to_ascii_lowercase();
    let mut best = None;
    let mut distance = limit + 1;
    for name in candidates {
        let candidate = name.to_ascii_lowercase();
        let score = name_distance(input.as_bytes(), candidate.as_bytes());
        if score < distance {
            best = Some(name);
            distance = score;
        } else if score == distance && best != Some(name) {
            best = None;
        }
    }
    best.map(str::to_owned)
}

fn name_distance(left: &[u8], right: &[u8]) -> usize {
    let mut cost: Vec<Vec<usize>> = (0..=left.len())
        .map(|row| (0..=right.len()).map(|col| row + col).collect())
        .collect();
    for (row, a) in left.iter().enumerate() {
        for (col, b) in right.iter().enumerate() {
            let mut value = (cost[row][col] + usize::from(a != b))
                .min(cost[row][col + 1] + 1)
                .min(cost[row + 1][col] + 1);
            if row > 0 && col > 0 && *a == right[col - 1] && *b == left[row - 1] {
                value = value.min(cost[row - 1][col - 1] + 1);
            }
            cost[row + 1][col + 1] = value;
        }
    }
    cost[left.len()][right.len()]
}

pub fn canonical_key(key: &str) -> Result<String> {
    let key: PublicKey = key.parse().map_err(|_| {
        crate::diagnostics::Diagnostic::new(
            "invalid iroh public key (expected 64 hexadecimal or 52 base32 characters)",
        )
        .hint("Ask the peer for a fresh `git peer id` link and copy it on one line.")
    })?;
    Ok(key.to_string())
}

impl Config {
    pub fn reserved_remote(&self, common_dir: &Path, label: &str) -> bool {
        self.repos.values().any(|repo| {
            repo.pin
                .as_ref()
                .is_some_and(|pin| pin.common_dir.path == common_dir)
                && repo
                    .inbox_prefixes()
                    .any(|prefix| ref_paths_overlap(prefix, label))
        })
    }

    fn validate(&mut self) -> Result<()> {
        if let Some(name) = &self.identity.name {
            validate_name(name)?;
        }

        for (name, key) in &mut self.peers {
            validate_name(name)?;
            *key = canonical_key(key).with_context(|| format!("peer {name}"))?;
        }

        let mut registrations = BTreeSet::new();
        let mut common_dirs = BTreeMap::new();
        for (name, repo) in &mut self.repos {
            validate_name(name)?;
            ensure!(
                repo.path.is_absolute(),
                "repository {name} needs an absolute path"
            );
            for (mode, grants) in [
                ("read", &mut repo.read),
                ("push", &mut repo.push),
                ("write", &mut repo.write),
            ] {
                for key in grants.iter_mut() {
                    *key =
                        canonical_key(key).with_context(|| format!("{mode} grant for {name}"))?;
                }
                grants.sort();
                grants.dedup();
            }

            if let Some(registration) = repo.registration_id() {
                ensure!(
                    registration.len() == 32
                        && registration
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')),
                    "invalid registration ID for {name}"
                );
                ensure!(
                    repo.is_pinned() && registrations.insert(registration.to_owned()),
                    "registration ID for {name} needs a unique pinned repository"
                );
            }
            ensure!(
                repo.registration_id().is_some()
                    || (repo.push.is_empty() && repo.write.is_empty() && repo.inboxes.is_empty()),
                "push permissions and inboxes require a pinned registration for {name}"
            );
            let mut inbox_names = BTreeSet::new();
            for (key, prefix) in std::mem::take(&mut repo.inboxes) {
                let key =
                    canonical_key(&key).with_context(|| format!("inbox reservation for {name}"))?;
                validate_name(&prefix)?;
                ensure!(
                    inbox_names.insert(prefix.to_ascii_lowercase())
                        && repo.inboxes.insert(key, prefix).is_none(),
                    "duplicate inbox reservation for {name}"
                );
            }
            ensure!(
                repo.push.iter().all(|key| repo.read.contains(key)
                    && !repo.write.contains(key)
                    && repo.inboxes.contains_key(key))
                    && repo.write.iter().all(|key| repo.read.contains(key)),
                "push and write must be disjoint subsets of read, and push requires a reserved inbox for {name}"
            );
            if let Some(pin) = &repo.pin {
                let id = pin.common_dir.file_id.clone();
                let (count, has_inboxes) = common_dirs.entry(id).or_insert((0, false));
                *count += 1;
                *has_inboxes |= !repo.inboxes.is_empty();
                ensure!(
                    *count == 1 || !*has_inboxes,
                    "an inbox requires a single registration for shared Git storage at {}",
                    pin.common_dir.path.display()
                );
            }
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
    let invalid = |action: &str| {
        crate::diagnostics::Diagnostic::new(format!(
            "configuration error: could not {action} {}",
            path.display()
        ))
        .hint("Check the configuration with `git peer config edit`.")
    };
    let Some(mut file) = open_config(&path).with_context(|| invalid("open"))? else {
        return Ok(Config::default());
    };
    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .with_context(|| invalid("read"))?;
    let mut config: Config = toml::from_str(&contents).map_err(|error: toml::de::Error| {
        let location = error
            .span()
            .and_then(|span| contents.as_bytes().get(..span.start))
            .map(|prefix| 1 + prefix.iter().filter(|byte| **byte == b'\n').count());
        let message = match location {
            Some(line) => format!(
                "configuration error: invalid TOML at {} line {line}",
                path.display()
            ),
            None => format!("configuration error: invalid TOML at {}", path.display()),
        };
        crate::diagnostics::Diagnostic::new(message)
            .hint("Check the configuration with `git peer config edit`.")
            .detail("Parsing stopped before the policy could be loaded.")
    })?;
    config.validate().map_err(|_| {
        invalid("validate")
            .detail("Check identity names, peer keys, repository paths and read grants.")
    })?;
    Ok(config)
}

pub(crate) fn lock(dir: &Path, name: &str) -> Result<File> {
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
    update_with(change)
}

pub fn update_with<T>(change: impl FnOnce(&mut Config) -> Result<T>) -> Result<T> {
    let dir = ensure_config_dir()?;
    let _lock = lock(&dir, "config.lock")?;
    let mut config = load()?;
    let result = change(&mut config)?;
    config.validate()?;
    let path = config_path()?;
    let mut file = NamedTempFile::new_in(&dir)?;
    file.write_all(toml::to_string_pretty(&config)?.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(&path)
        .with_context(|| format!("replace {}", path.display()))?;
    Ok(result)
}

#[cfg(feature = "web-ui")]
pub fn inspect_locked<T>(inspect: impl FnOnce(Config) -> Result<T>) -> Result<T> {
    let dir = ensure_config_dir()?;
    let _lock = lock(&dir, "config.lock")?;
    inspect(load()?)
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

fn identity_problem(path: &Path) -> crate::diagnostics::Diagnostic {
    crate::diagnostics::Diagnostic::new(format!("could not use identity key {}", path.display()))
        .hint("Check ownership and permissions (0600). If the key is damaged, restore the original from a trusted backup.")
}

fn read_identity(path: &Path) -> Result<Option<SecretKey>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| identity_problem(path)),
    };
    let metadata = file.metadata().with_context(|| identity_problem(path))?;
    if !metadata.is_file() || !owned(&metadata) || metadata.mode() & 0o777 != 0o600 {
        return Err(identity_problem(path)
            .detail("The identity must be a regular file owned by the current user with permissions 0600.")
            .into());
    }
    let mut bytes = Vec::new();
    file.take(33)
        .read_to_end(&mut bytes)
        .with_context(|| identity_problem(path))?;
    let Ok(bytes) = bytes.as_slice().try_into() else {
        return Err(identity_problem(path)
            .detail("The identity file must contain exactly 32 bytes.")
            .into());
    };
    Ok(Some(SecretKey::from_bytes(bytes)))
}

pub fn existing_secret() -> Result<Option<SecretKey>> {
    let dir = data_dir()?;
    match dir.symlink_metadata() {
        Ok(metadata) => ensure!(
            metadata.is_dir() && owned(&metadata) && metadata.mode() & 0o077 == 0,
            "{} must be a directory accessible only to its owner",
            dir.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("inspect {}", dir.display())),
    }
    read_identity(&dir.join("identity.key"))
}

pub fn secret() -> Result<SecretKey> {
    let dir = ensure_data_dir()?;
    let path = dir.join("identity.key");
    let _lock = lock(&dir, "identity.lock").with_context(|| identity_problem(&path))?;
    if let Some(key) = read_identity(&path)? {
        return Ok(key);
    }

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
