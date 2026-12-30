use std::{
    collections::{VecDeque, hash_map::DefaultHasher},
    ffi::{OsStr, OsString},
    hash::{Hash, Hasher},
    io::Read as _,
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Component, Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

use crate::{
    Link,
    config::{self, Config, Repo},
    push_client::{self, ExpectedMode},
};

const MAX_OUTPUT: usize = 512 * 1024;
const MAX_REMOTES: usize = 32;
const MAX_BRANCHES: usize = 200;
const MAX_CHANGES: usize = 300;
const MAX_HISTORY: usize = 60;
const MAX_SUBMISSIONS: usize = 32;
const GIT_TIMEOUT: Duration = Duration::from_secs(90);
pub const EXACT_REMOTE: &str = "GIT_PEER_WEB_REMOTE_URL";
pub const EXPECTED_PUSH_MODE: &str = "GIT_PEER_WEB_PUSH_MODE";
const STALE_MODE: &str = "the confirmed push destination changed; refresh the repository";
const STALE_INDEX: &str = "the staged files changed; refresh the repository before continuing";
const STARTUP_SELECTOR: &str = "@startup";
static STARTUP: OnceLock<Option<Repo>> = OnceLock::new();
static CLONES: Mutex<VecDeque<(String, Arc<Repo>)>> = Mutex::new(VecDeque::new());

pub fn remember_clone(path: PathBuf) -> Result<String> {
    let repo = Repo::register(path.canonicalize()?)?;
    let selector = format!(
        "@clone-{}",
        repo.registration_id().context("missing clone ID")?
    );
    let mut clones = CLONES.lock().unwrap();
    clones.push_front((selector.clone(), Arc::new(repo)));
    clones.truncate(MAX_SUBMISSIONS);
    Ok(selector)
}

fn clone_repo(selector: &str) -> Option<Arc<Repo>> {
    CLONES
        .lock()
        .unwrap()
        .iter()
        .find(|(name, _)| name == selector)
        .map(|(_, repo)| Arc::clone(repo))
}

pub fn startup_selector() -> Option<&'static str> {
    STARTUP
        .get_or_init(|| {
            let cwd = std::env::current_dir().ok()?.canonicalize().ok()?;
            let path = crate::checkout_root(Some(&cwd))?.canonicalize().ok()?;
            if !cwd.starts_with(&path) {
                return None;
            }
            Repo::register(path).ok()
        })
        .as_ref()
        .map(|_| STARTUP_SELECTOR)
}

fn selected<'a>(config: &'a Config, name: &str) -> Result<&'a Repo> {
    if name == STARTUP_SELECTOR {
        startup_selector().context("the UI was started outside a working tree")?;
        return STARTUP
            .get()
            .and_then(Option::as_ref)
            .context("no startup checkout");
    }
    config::validate_name(name)?;
    config
        .repos
        .get(name)
        .context("unknown registered repository")
}

#[derive(Deserialize)]
struct Request {
    repo: String,
    #[serde(flatten)]
    action: Action,
}

#[derive(Deserialize)]
#[serde(tag = "op")]
enum Action {
    #[serde(rename = "git-detail")]
    Detail,
    #[serde(rename = "git-diff")]
    Diff { path: String, staged: bool },
    #[serde(rename = "git-commit-detail")]
    CommitDetail { oid: String },
    #[serde(rename = "git-stage")]
    Stage {
        #[serde(deserialize_with = "required_target")]
        head: Head,
        #[serde(deserialize_with = "required_target")]
        expected_branch: Head,
        expected_index: String,
        path: Option<String>,
        stage: bool,
    },
    #[serde(rename = "git-commit")]
    Commit {
        #[serde(deserialize_with = "required_target")]
        head: Head,
        #[serde(deserialize_with = "required_target")]
        expected_branch: Head,
        expected_index: String,
        message: String,
    },
    #[serde(rename = "git-switch")]
    Switch {
        #[serde(deserialize_with = "required_target")]
        head: Head,
        #[serde(deserialize_with = "required_target")]
        expected_branch: Head,
        branch: String,
        create: bool,
    },
    #[serde(rename = "git-fetch")]
    Fetch { remote: String, url: String },
    #[serde(rename = "git-pull")]
    Pull {
        #[serde(deserialize_with = "required_target")]
        head: Head,
        remote: String,
        url: String,
        branch: String,
    },
    #[serde(rename = "git-push")]
    Push {
        #[serde(deserialize_with = "required_target")]
        head: Head,
        #[serde(deserialize_with = "required_mode")]
        expected_mode: Option<Mode>,
        remote: String,
        url: String,
        branch: String,
    },
    #[serde(rename = "git-mode")]
    Mode {
        remote: String,
        url: String,
        mode: Mode,
    },
    #[serde(rename = "git-own-tip")]
    OwnTip {
        remote: String,
        url: String,
        reference: String,
        tip: String,
    },
}

// The wrapper requires a field in mutations even when HEAD is unborn.
#[derive(Deserialize)]
#[serde(transparent)]
struct Head(Option<String>);

fn required_target<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Head, D::Error> {
    Head::deserialize(deserializer)
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Inbox,
    Direct,
}

fn required_mode<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Mode>, D::Error> {
    Option::deserialize(deserializer)
}

pub fn push_mode_name(mode: Option<ExpectedMode>) -> &'static str {
    match mode {
        Some(ExpectedMode::Inbox) => "inbox",
        Some(ExpectedMode::Direct) => "direct",
        None => "auto",
    }
}

enum Transfer<'a> {
    Read(&'a str),
    Push {
        url: &'a str,
        expected_mode: Option<Mode>,
    },
}

impl From<ExpectedMode> for Mode {
    fn from(mode: ExpectedMode) -> Self {
        match mode {
            ExpectedMode::Inbox => Self::Inbox,
            ExpectedMode::Direct => Self::Direct,
        }
    }
}

impl From<Mode> for ExpectedMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Inbox => Self::Inbox,
            Mode::Direct => Self::Direct,
        }
    }
}

struct Repository {
    config: Config,
    clone: Option<Arc<Repo>>,
    name: String,
    root: PathBuf,
    git_dir: PathBuf,
    bare: bool,
}

#[derive(Serialize)]
struct Change {
    path: String,
    index: char,
    worktree: char,
    staged: bool,
    #[serde(skip)]
    raw_path: OsString,
}

#[derive(Serialize)]
struct Branch {
    name: String,
    oid: String,
    subject: String,
}

#[derive(Serialize)]
struct Commit {
    oid: String,
    parents: Vec<String>,
    subject: String,
    author: String,
    time: i64,
}

#[derive(Serialize)]
struct Remote {
    name: String,
    url: Option<String>,
    push_url: Option<String>,
    key: String,
    peer: String,
    repository: String,
    mode: Option<Mode>,
}

#[derive(Clone, Serialize)]
struct Submission {
    remote: String,
    url: String,
    reference: String,
    tip: String,
}

static SUBMISSIONS: Mutex<VecDeque<(String, Submission)>> = Mutex::new(VecDeque::new());

#[derive(Serialize)]
struct Sync {
    upstream: Option<String>,
    ahead: u64,
    behind: u64,
}

struct GitOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
}

impl GitOutput {
    fn check(&self, operation: &str) -> Result<()> {
        if self.status.success() {
            return Ok(());
        }
        let error = String::from_utf8_lossy(&self.stderr);
        let reason = if error.contains("different push destination") {
            "The host granted a different push destination. Confirm the mode with the host."
        } else if error.contains("non-fast-forward") {
            "The refs diverged. Inspect them before continuing."
        } else if error.contains("Author identity unknown") {
            "Set your Git author name and email first."
        } else if error.contains("would be overwritten") {
            "Local changes would be overwritten."
        } else if error.contains("remote URL changed") {
            "The remote URL changed. Refresh the repository and review the destination."
        } else if error.contains("did not grant")
            || error.contains("not admitted")
            || error.contains("access denied")
        {
            "The host did not grant access for this operation."
        } else if error.contains("could not reach peer")
            || error.contains("timed out connecting to peer")
        {
            "Check that sharing is running on the host."
        } else {
            "Check the repository and its Git settings."
        };
        Err(crate::web::PublicError(format!("Git {operation} failed. {reason}")).into())
    }
}

async fn capture(mut input: impl AsyncRead + Unpin) -> std::io::Result<(Vec<u8>, bool)> {
    let mut buffer = vec![0; 8192];
    let mut result = Vec::new();
    let mut truncated = false;
    loop {
        let read = input.read(&mut buffer).await?;
        if read == 0 {
            return Ok((result, truncated));
        }
        let kept = read.min(MAX_OUTPUT - result.len());
        result.extend_from_slice(&buffer[..kept]);
        truncated |= kept < read;
    }
}

fn display(value: &[u8], max_chars: usize) -> String {
    String::from_utf8_lossy(value)
        .chars()
        .take(max_chars)
        .map(|ch| {
            if ch.is_control() && !matches!(ch, '\n' | '\t') {
                '�'
            } else {
                ch
            }
        })
        .collect()
}

fn valid_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Repository {
    async fn open(name: String, config: Config) -> Result<Self> {
        let clone = clone_repo(&name);
        let repo = if let Some(repo) = &clone {
            repo
        } else {
            selected(&config, &name)?
        };
        let root = repo.path.clone();
        let git_dir = repo.verified_git_dir()?;
        let mut repository = Self {
            config,
            clone,
            name,
            root,
            git_dir,
            bare: true,
        };
        let bare = repository
            .read("inspect", ["rev-parse", "--is-bare-repository"])
            .await?;
        ensure!(
            matches!(bare.as_slice(), b"true\n" | b"false\n"),
            "invalid repository type"
        );
        repository.bare = bare == b"true\n";
        Ok(repository)
    }

    fn verify(&self) -> Result<()> {
        if let Some(repo) = &self.clone {
            ensure!(
                repo.verified_git_dir()? == self.git_dir,
                "the repository registration changed; refresh the repository"
            );
            return Ok(());
        }
        let stored = selected(&self.config, &self.name)?;
        let current = config::load()?;
        let repo =
            selected(&current, &self.name).context("the repository registration was removed")?;
        ensure!(
            repo.registration_id() == stored.registration_id()
                && repo.path == self.root
                && repo.verified_git_dir()? == self.git_dir,
            "the repository registration changed; refresh the repository"
        );
        Ok(())
    }

    fn checkout(&self) -> Result<()> {
        ensure!(!self.bare, "this operation requires a working tree");
        Ok(())
    }

    fn git(&self) -> Result<Command> {
        let mut command = git_command()?;
        command
            .current_dir(&self.root)
            .arg("--git-dir")
            .arg(&self.git_dir);
        if !self.bare {
            command.arg("--work-tree").arg(&self.root);
        }
        Ok(command)
    }

    async fn run(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        transfer: Option<Transfer<'_>>,
    ) -> Result<GitOutput> {
        let mut command = self.git()?;
        let _helper = match transfer {
            None => None,
            Some(Transfer::Read(url)) => Some(network_helper(&mut command, url)?),
            Some(Transfer::Push { url, expected_mode }) => {
                command.env(
                    EXPECTED_PUSH_MODE,
                    push_mode_name(expected_mode.map(Into::into)),
                );
                Some(network_helper(&mut command, url)?)
            }
        };
        let mut child = command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("start Git")?;
        let stdout = child.stdout.take().context("capture Git output")?;
        let stderr = child.stderr.take().context("capture Git errors")?;
        let (status, (stdout, truncated), (stderr, _)) = timeout(GIT_TIMEOUT, async {
            tokio::try_join!(child.wait(), capture(stdout), capture(stderr))
        })
        .await
        .context("Git did not finish in time")??;
        Ok(GitOutput {
            status,
            stdout,
            stderr,
            truncated,
        })
    }

    async fn read(
        &self,
        operation: &str,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> Result<Vec<u8>> {
        let output = self.run(args, None).await?;
        output.check(operation)?;
        ensure!(!output.truncated, "Git {operation} returned too much data");
        Ok(output.stdout)
    }

    async fn mutate(
        &self,
        operation: &str,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        transfer: Option<Transfer<'_>>,
    ) -> Result<GitOutput> {
        self.verify()?;
        let output = self.run(args, transfer).await?;
        output.check(operation)?;
        Ok(output)
    }

    async fn current_branch(&self) -> Result<Option<String>> {
        let output = self.run(["symbolic-ref", "--quiet", "HEAD"], None).await?;
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        output.check("read branch")?;
        let branch = std::str::from_utf8(&output.stdout)?
            .strip_suffix('\n')
            .and_then(|value| value.strip_prefix("refs/heads/"))
            .context("invalid current branch")?;
        Ok(Some(branch.to_owned()))
    }

    async fn head(&self) -> Result<Option<String>> {
        let output = self
            .run(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"], None)
            .await?;
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        output.check("read HEAD")?;
        let oid = std::str::from_utf8(&output.stdout)?.trim();
        ensure!(valid_oid(oid), "invalid repository object ID");
        Ok(Some(oid.to_owned()))
    }

    async fn check_head(&self, expected: &Head) -> Result<Option<String>> {
        let head = self.head().await?;
        ensure!(head == expected.0, "HEAD changed; refresh the repository");
        Ok(head)
    }

    async fn check_branch(&self, name: &str) -> Result<String> {
        ensure!(
            !name.is_empty() && !name.starts_with('-') && name.len() <= 240,
            "invalid branch name"
        );
        let reference = format!("refs/heads/{name}");
        self.read("validate branch", ["check-ref-format", reference.as_str()])
            .await?;
        Ok(reference)
    }

    async fn changes(&self) -> Result<(Vec<Change>, bool)> {
        if self.bare {
            return Ok((Vec::new(), false));
        }
        let output = self
            .run(
                [
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--no-renames",
                    "--ignore-submodules=all",
                ],
                None,
            )
            .await?;
        output.check("read changes")?;
        parse_changes(&output.stdout, output.truncated)
    }

    async fn branches(&self) -> Result<Vec<Branch>> {
        let count = format!("--count={MAX_BRANCHES}");
        let bytes = self
            .read(
                "list branches",
                [
                    "for-each-ref",
                    &count,
                    "--format=%(refname:lstrip=2)%00%(objectname)%00%(subject)",
                    "refs/heads",
                ],
            )
            .await?;
        bytes
            .split_terminator_byte(b'\n')
            .map(|line| {
                let parts: Vec<_> = line.splitn(3, |byte| *byte == 0).collect();
                ensure!(parts.len() == 3, "invalid Git branch record");
                Ok(Branch {
                    name: std::str::from_utf8(parts[0])?.to_owned(),
                    oid: display(parts[1], 64),
                    subject: display(parts[2], 500),
                })
            })
            .collect()
    }

    async fn history(&self, head: Option<&str>) -> Result<Vec<Commit>> {
        let Some(head) = head else {
            return Ok(Vec::new());
        };
        let count = format!("--max-count={MAX_HISTORY}");
        let bytes = self
            .read(
                "read history",
                [
                    "log",
                    "--topo-order",
                    "-z",
                    "--format=%H%x00%P%x00%s%x00%an%x00%at",
                    &count,
                    head,
                    "--",
                ],
            )
            .await?;
        let mut records = bytes.split_terminator_byte(0);
        let mut commits = Vec::new();
        while let Some(oid) = records.next() {
            let parents = records.next().context("missing Git commit parents")?;
            let subject = records.next().context("missing Git commit subject")?;
            let author = records.next().context("missing Git commit author")?;
            let time = records.next().context("missing Git commit date")?;
            commits.push(Commit {
                oid: display(oid, 64),
                parents: std::str::from_utf8(parents)?
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect(),
                subject: display(subject, 500),
                author: display(author, 200),
                time: std::str::from_utf8(time)?.parse()?,
            });
        }
        Ok(commits)
    }

    async fn sync(&self, head: Option<&str>, branch: Option<&str>) -> Result<Sync> {
        let (Some(head), Some(branch)) = (head, branch) else {
            return Ok(Sync {
                upstream: None,
                ahead: 0,
                behind: 0,
            });
        };
        let reference = format!("refs/heads/{branch}");
        let upstream = self
            .read(
                "read upstream",
                ["for-each-ref", "--format=%(upstream)", &reference],
            )
            .await?;
        let upstream = std::str::from_utf8(&upstream)?.trim();
        if !upstream.starts_with("refs/remotes/") || upstream.contains('\n') {
            return Ok(Sync {
                upstream: None,
                ahead: 0,
                behind: 0,
            });
        }
        let display = upstream.trim_start_matches("refs/remotes/").to_owned();
        let count = self
            .run(
                [
                    "rev-list",
                    "--left-right",
                    "--count",
                    &format!("{head}...{upstream}"),
                    "--",
                ],
                None,
            )
            .await?;
        if !count.status.success() {
            return Ok(Sync {
                upstream: Some(display),
                ahead: 0,
                behind: 0,
            });
        }
        let counts = std::str::from_utf8(&count.stdout)?
            .split_whitespace()
            .collect::<Vec<_>>();
        ensure!(counts.len() == 2, "invalid Git sync counts");
        Ok(Sync {
            upstream: Some(display),
            ahead: counts[0].parse()?,
            behind: counts[1].parse()?,
        })
    }

    async fn remote_url(&self, name: &str, push: bool) -> Result<(String, Link)> {
        config::validate_name(name)?;
        let mut args = vec!["remote", "get-url", "--all"];
        if push {
            args.push("--push");
        }
        args.push(name);
        let bytes = self.read("read remote destination", args).await?;
        let url = std::str::from_utf8(&bytes)?
            .strip_suffix('\n')
            .context("missing remote URL")?;
        ensure!(
            !url.contains('\n') && url.len() <= 512,
            "exactly one peer URL is required"
        );
        let link = Link::parse(url).context("this operation requires an iroh peer remote")?;
        ensure!(link.repo.is_some(), "remote URL must name a repository");
        Ok((url.to_owned(), link))
    }

    async fn remotes(&self) -> Result<Vec<Remote>> {
        let bytes = self.read("list remotes", ["remote"]).await?;
        let mut remotes = Vec::new();
        for name in std::str::from_utf8(&bytes)?.lines().take(MAX_REMOTES) {
            let fetch = self.remote_url(name, false).await.ok();
            let push = self.remote_url(name, true).await.ok();
            let Some((_, link)) = fetch.as_ref().or(push.as_ref()) else {
                continue;
            };
            let mode = if let Some((_, push_link)) = &push {
                push_client::web_expected(&self.root, name, push_link)
                    .ok()
                    .flatten()
                    .map(Mode::from)
            } else {
                None
            };
            let key = link.key.clone();
            let repository = link.repo.clone().unwrap_or_default();
            let peer = self
                .config
                .peers
                .iter()
                .find(|(_, value)| *value == &key)
                .map_or_else(|| key.clone(), |(name, _)| name.clone());
            remotes.push(Remote {
                name: name.to_owned(),
                url: fetch.map(|(url, _)| url),
                push_url: push.map(|(url, _)| url),
                key,
                peer,
                repository,
                mode,
            });
        }
        Ok(remotes)
    }

    async fn verified_remote(&self, name: &str, expected: &str, push: bool) -> Result<Link> {
        let (url, link) = self.remote_url(name, push).await?;
        ensure!(
            url == expected,
            "the remote URL changed; refresh the repository"
        );
        Ok(link)
    }

    fn registration(&self) -> Option<String> {
        self.clone
            .as_deref()
            .or_else(|| selected(&self.config, &self.name).ok())?
            .registration_id()
            .map(str::to_owned)
    }

    fn last_submission(&self) -> Option<Submission> {
        let registration = self.registration()?;
        SUBMISSIONS
            .lock()
            .ok()?
            .iter()
            .find(|(id, _)| *id == registration)
            .map(|(_, submission)| submission.clone())
    }

    fn remember_submission(&self, submission: Submission) {
        if let Some(registration) = self.registration()
            && let Ok(mut recent) = SUBMISSIONS.lock()
        {
            recent.retain(|(id, _)| *id != registration);
            recent.push_front((registration, submission));
            recent.truncate(MAX_SUBMISSIONS);
        }
    }

    async fn index_revision(&self) -> Result<String> {
        if self.bare {
            return Ok(String::new());
        }
        let bytes = self
            .read(
                "locate index",
                ["rev-parse", "--path-format=absolute", "--git-path", "index"],
            )
            .await?;
        let path = PathBuf::from(OsStr::from_bytes(
            bytes.strip_suffix(b"\n").context("invalid index path")?,
        ));
        ensure!(path.is_absolute(), "invalid index path");
        tokio::task::spawn_blocking(move || {
            let mut hasher = DefaultHasher::new();
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path);
            match file {
                Ok(mut file) => {
                    ensure!(file.metadata()?.is_file(), "invalid Git index");
                    true.hash(&mut hasher);
                    let mut buffer = [0; 8192];
                    let mut offset = 0;
                    loop {
                        let read = file.read(&mut buffer[offset..])?;
                        if read == 0 {
                            hasher.write(&buffer[..offset]);
                            break;
                        }
                        offset += read;
                        if offset == buffer.len() {
                            hasher.write(&buffer);
                            offset = 0;
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    false.hash(&mut hasher)
                }
                Err(error) => return Err(error).context("read Git index"),
            }
            Ok(format!("{:016x}", hasher.finish()))
        })
        .await?
    }

    async fn check_index(&self, expected: &str) -> Result<()> {
        ensure!(self.index_revision().await? == expected, STALE_INDEX);
        Ok(())
    }

    async fn detail(&self) -> Result<Value> {
        let index_revision = self.index_revision().await?;
        let (branch, head, (files, files_truncated), branches, remotes) = tokio::try_join!(
            self.current_branch(),
            self.head(),
            self.changes(),
            self.branches(),
            self.remotes(),
        )?;
        let (history, sync) = tokio::try_join!(
            self.history(head.as_deref()),
            self.sync(head.as_deref(), branch.as_deref())
        )?;
        self.check_index(&index_revision).await?;
        Ok(json!({
            "index_revision": index_revision, "branch": branch, "head": head, "bare": self.bare, "files": files, "files_truncated": files_truncated,
            "branches": branches, "remotes": remotes, "history": history, "sync": sync,
            "last_submission": self.last_submission(),
        }))
    }
}

trait SplitTerminatorByte {
    fn split_terminator_byte(&self, delimiter: u8) -> impl Iterator<Item = &[u8]>;
}

impl SplitTerminatorByte for [u8] {
    fn split_terminator_byte(&self, delimiter: u8) -> impl Iterator<Item = &[u8]> {
        self.strip_suffix(&[delimiter])
            .unwrap_or(self)
            .split(move |byte| *byte == delimiter)
            .filter(|field| !self.is_empty() || !field.is_empty())
    }
}

fn parse_changes(bytes: &[u8], truncated: bool) -> Result<(Vec<Change>, bool)> {
    use std::os::unix::ffi::OsStrExt;

    let mut files = Vec::new();
    for record in bytes
        .split_inclusive(|byte| *byte == 0)
        .take(MAX_CHANGES + 1)
    {
        if record.last() != Some(&0) && truncated {
            break;
        }
        ensure!(
            record.len() >= 5 && record[2] == b' ' && record.last() == Some(&0),
            "invalid Git status record"
        );
        let path = &record[3..record.len() - 1];
        let path_string =
            std::str::from_utf8(path).map_or_else(|_| display(path, 4096), str::to_owned);
        files.push(Change {
            path: path_string,
            index: record[0].into(),
            worktree: record[1].into(),
            staged: !matches!(record[0], b' ' | b'?'),
            raw_path: OsStr::from_bytes(path).to_owned(),
        });
    }
    let truncated = truncated || files.len() > MAX_CHANGES;
    files.truncate(MAX_CHANGES);
    Ok((files, truncated))
}

fn find_file<'a>(files: &'a [Change], path: &str) -> Result<&'a Change> {
    ensure!(
        !path.is_empty()
            && path.len() <= 4096
            && Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        "invalid changed path"
    );
    files
        .iter()
        .find(|file| file.raw_path == OsStr::new(path))
        .context("the selected file is no longer in the change list")
}

impl Repository {
    async fn check_current_branch(&self, expected: Option<&str>) -> Result<()> {
        ensure!(
            self.current_branch().await?.as_deref() == expected,
            "the current branch changed; refresh the repository"
        );
        Ok(())
    }

    async fn diff(&self, path: &str, staged: bool) -> Result<Value> {
        self.checkout()?;
        let (files, _) = self.changes().await?;
        let file = find_file(&files, path)?;
        let mut args = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color"];
        let untracked = file.index == '?' && !staged;
        let relative = format!("./{path}");
        if untracked {
            // Avoid following a link, opening a pipe or reading a directory.
            let mut cursor = self.root.clone();
            for component in Path::new(path).components() {
                cursor.push(component);
                let metadata =
                    std::fs::symlink_metadata(&cursor).context("inspect changed file")?;
                if metadata.file_type().is_symlink() {
                    return Ok(json!({"diff": "Untracked symbolic link", "truncated": false}));
                }
                ensure!(
                    metadata.is_file() || metadata.is_dir(),
                    "this change is not a regular file"
                );
            }
            ensure!(
                std::fs::metadata(&cursor)?.is_file(),
                "this change is not a regular file"
            );
            args.extend(["--no-index", "--", "/dev/null", &relative]);
        } else {
            if staged {
                args.push("--cached");
            }
            args.extend(["--", path]);
        }
        let output = self.run(args, None).await?;
        if !untracked || output.status.code() != Some(1) {
            output.check("read diff")?;
        }
        Ok(json!({"diff": display(&output.stdout, MAX_OUTPUT), "truncated": output.truncated}))
    }

    async fn commit_detail(&self, oid: &str) -> Result<Value> {
        ensure!(valid_oid(oid), "invalid commit object ID");
        let commit = format!("{oid}^{{commit}}");
        let head = self.head().await?;
        if head.as_deref() != Some(oid) {
            let reaches = self
                .read(
                    "check commit visibility",
                    [
                        "for-each-ref",
                        "--count=1",
                        "--format=%(refname)",
                        "--contains",
                        &commit,
                        "refs/heads",
                        "refs/remotes",
                    ],
                )
                .await?;
            // Detached HEAD can contain commits that no other ref points to.
            if reaches.is_empty() {
                let detached = self
                    .run(["merge-base", "--is-ancestor", &commit, "HEAD"], None)
                    .await?;
                ensure!(
                    detached.status.success(),
                    "this commit is outside the visible history"
                );
            }
        }
        let output = self
            .run(
                [
                    "show",
                    "--format=fuller",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--no-notes",
                    "--no-show-signature",
                    "--first-parent",
                    &commit,
                    "--",
                ],
                None,
            )
            .await?;
        output.check("inspect commit")?;
        Ok(json!({"diff": display(&output.stdout, MAX_OUTPUT), "truncated": output.truncated}))
    }

    async fn stage(
        &self,
        head: Head,
        expected_branch: Head,
        expected_index: String,
        path: Option<String>,
        stage: bool,
    ) -> Result<Value> {
        self.checkout()?;
        let head = self.check_head(&head).await?;
        self.check_current_branch(expected_branch.0.as_deref())
            .await?;
        let (files, truncated) = self.changes().await?;
        self.check_index(&expected_index).await?;
        let paths = if let Some(path) = path {
            let selected = find_file(&files, &path)?;
            vec![selected.raw_path.clone()]
        } else {
            ensure!(
                !truncated,
                "too many changed files; stage or unstage files individually"
            );
            files
                .into_iter()
                .filter(|file| stage || file.staged)
                .map(|file| file.raw_path)
                .collect()
        };
        if !paths.is_empty() {
            let args = if stage {
                vec!["add", "-A", "--"]
            } else if head.is_some() {
                vec!["restore", "--staged", "--"]
            } else {
                vec!["rm", "--cached", "-r", "-f", "--"]
            };
            let args = args.into_iter().map(OsString::from).chain(paths);
            self.mutate(
                if stage {
                    "stage files"
                } else {
                    "unstage files"
                },
                args,
                None,
            )
            .await?;
        }
        Ok(json!({"staged": stage}))
    }

    async fn commit(
        &self,
        head: Head,
        expected_branch: Head,
        expected_index: &str,
        message: &str,
    ) -> Result<Value> {
        self.checkout()?;
        self.check_head(&head).await?;
        self.check_current_branch(expected_branch.0.as_deref())
            .await?;
        ensure!(
            !message.trim().is_empty() && message.len() <= 16 * 1024 && !message.contains('\0'),
            "enter a commit message of up to 16 KiB"
        );
        self.check_index(expected_index).await?;
        self.mutate("commit", ["commit", "--message", message], None)
            .await?;
        Ok(json!({ "head": self.head().await? }))
    }

    async fn switch(
        &self,
        head: Head,
        expected_branch: Head,
        branch: &str,
        create: bool,
    ) -> Result<Value> {
        self.checkout()?;
        self.check_head(&head).await?;
        self.check_current_branch(expected_branch.0.as_deref())
            .await?;
        self.check_branch(branch).await?;
        let args = if create {
            vec!["switch", "--no-guess", "-c", branch]
        } else {
            vec!["switch", "--no-guess", "--", branch]
        };
        self.mutate("switch branches", args, None).await?;
        Ok(json!({ "branch": self.current_branch().await? }))
    }

    async fn check_tracking(&self, remote: &str) -> Result<()> {
        let bytes = self
            .read(
                "inspect tracking refs",
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .await?;
        use std::os::unix::ffi::OsStrExt;
        let common = bytes
            .strip_suffix(b"\n")
            .context("invalid common Git directory")?;
        let common = Path::new(OsStr::from_bytes(common)).canonicalize()?;
        ensure!(
            !config::load()?.reserved_remote(&common, remote),
            "this remote name overlaps a reserved inbox"
        );
        let prefix = format!("refs/remotes/{remote}/");
        let refs = self
            .read(
                "inspect tracking refs",
                ["for-each-ref", "--format=%(refname)%00%(symref)", &prefix],
            )
            .await?;
        for entry in refs.split_terminator_byte(b'\n') {
            let Some((reference, target)) = std::str::from_utf8(entry)?.split_once('\0') else {
                bail!("invalid tracking ref record");
            };
            ensure!(
                target.is_empty()
                    || (reference == format!("{prefix}HEAD") && target.starts_with(&prefix)),
                "this remote has an unexpected symbolic tracking ref"
            );
        }
        Ok(())
    }

    async fn fetch(&self, remote: &str, url: &str, branch: Option<&str>) -> Result<()> {
        self.verified_remote(remote, url, false).await?;
        self.check_tracking(remote).await?;
        let refspec = if let Some(branch) = branch {
            let reference = self.check_branch(branch).await?;
            ensure!(branch != "HEAD", "the HEAD tracking ref is reserved");
            format!("+{reference}:refs/remotes/{remote}/{branch}")
        } else {
            format!("+refs/heads/*:refs/remotes/{remote}/*")
        };
        let mut args = vec![
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-prune",
            "--no-prune-tags",
            "--refmap=",
            "--",
            url,
            &refspec,
        ];
        if branch.is_none() {
            args.push("^refs/heads/HEAD");
        }
        self.mutate("fetch", args, Some(Transfer::Read(url)))
            .await?;
        Ok(())
    }

    async fn pull(&self, head: Head, remote: &str, url: &str, branch: &str) -> Result<Value> {
        self.checkout()?;
        self.check_head(&head)
            .await?
            .context("commit to the local branch before pulling")?;
        self.check_current_branch(Some(branch)).await?;
        let reference = self.check_branch(branch).await?;
        let upstream = self
            .read(
                "read upstream",
                [
                    "for-each-ref",
                    "--format=%(refname)%00%(upstream:remotename)%00%(upstream:remoteref)",
                    &reference,
                ],
            )
            .await?;
        let mut fields = std::str::from_utf8(&upstream)?
            .trim_end_matches('\n')
            .split('\0');
        ensure!(
            fields.next() == Some(reference.as_str()) && fields.next() == Some(remote),
            "select the current branch's configured upstream remote"
        );
        let upstream_branch = fields
            .next()
            .and_then(|value| value.strip_prefix("refs/heads/"))
            .context("the current branch has no tracking branch on that remote")?;
        self.fetch(remote, url, Some(upstream_branch)).await?;
        let target = format!("refs/remotes/{remote}/{upstream_branch}^{{commit}}");
        let bytes = self
            .read("read fetched tip", ["rev-parse", "--verify", &target])
            .await?;
        let oid = std::str::from_utf8(&bytes)?.trim();
        ensure!(valid_oid(oid), "invalid fetched tip");
        self.check_head(&head).await?;
        self.check_current_branch(Some(branch)).await?;
        self.mutate(
            "fast-forward",
            ["merge", "--ff-only", "--no-edit", "--no-autostash", oid],
            None,
        )
        .await?;
        Ok(json!({"head": self.head().await?}))
    }

    async fn push(
        &self,
        head: Head,
        remote: &str,
        url: &str,
        branch: &str,
        expected_mode: Option<Mode>,
    ) -> Result<Value> {
        self.checkout()?;
        let link = self.verified_remote(remote, url, true).await?;
        ensure!(
            push_client::web_expected(&self.root, remote, &link)?.map(Mode::from) == expected_mode,
            STALE_MODE
        );
        let oid = self
            .check_head(&head)
            .await?
            .context("create a commit before pushing")?;
        self.check_current_branch(Some(branch)).await?;
        let reference = self.check_branch(branch).await?;
        self.check_tracking(remote).await?;
        let mirror = format!("remote.{remote}.mirror=false");
        let refspec = format!("{oid}:{reference}");
        self.mutate(
            "push",
            [
                "-c",
                &mirror,
                "-c",
                "push.autoSetupRemote=false",
                "push",
                "--porcelain",
                "--no-follow-tags",
                "--recurse-submodules=no",
                "--",
                remote,
                &refspec,
            ],
            Some(Transfer::Push { url, expected_mode }),
        )
        .await?;
        let mode = push_client::web_expected(&self.root, remote, &link)
            .ok()
            .flatten()
            .map(Mode::from);
        let submission = if mode == Some(Mode::Inbox) {
            self.discover_submission(remote, url, &link, branch, &oid)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        if let Some(submission) = &submission {
            self.remember_submission(submission.clone());
        }
        Ok(json!({"mode": mode, "tip": oid, "submission": submission}))
    }

    async fn discover_submission(
        &self,
        remote: &str,
        url: &str,
        link: &Link,
        branch: &str,
        oid: &str,
    ) -> Result<Option<Submission>> {
        let inbox = format!(
            "{}?inbox=1",
            crate::share_link(&link.key, link.repo.as_deref(), None)
        );
        let pattern = format!("refs/remotes/*/{branch}");
        let output = self
            .run(
                ["ls-remote", "--refs", "--", &inbox, &pattern],
                Some(Transfer::Read(&inbox)),
            )
            .await?;
        output.check("read own inbox")?;
        ensure!(!output.truncated, "the inbox ref listing is too large");
        Ok(
            submission_ref(&output.stdout, branch, oid)?.map(|reference| Submission {
                remote: remote.to_owned(),
                url: url.to_owned(),
                reference,
                tip: oid.to_owned(),
            }),
        )
    }

    async fn own_tip(&self, remote: &str, url: &str, reference: &str, tip: &str) -> Result<Value> {
        let prior = self
            .last_submission()
            .context("no recent submission from this UI session")?;
        ensure!(
            prior.remote == remote
                && prior.url == url
                && prior.reference == reference
                && prior.tip == tip,
            "the last submission changed; refresh the repository"
        );
        let link = self.verified_remote(remote, url, true).await?;
        let inbox = format!(
            "{}?inbox=1",
            crate::share_link(&link.key, link.repo.as_deref(), None)
        );
        let listing = self
            .run(
                ["ls-remote", "--refs", "--", &inbox, reference],
                Some(Transfer::Read(&inbox)),
            )
            .await?;
        listing.check("verify submitted tip")?;
        ensure!(
            listing.stdout == format!("{tip}\t{reference}\n").as_bytes(),
            "the host's submission has changed"
        );
        self.mutate(
            "fetch submitted tip",
            [
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                "--no-prune",
                "--refmap=",
                "--",
                &inbox,
                tip,
            ],
            Some(Transfer::Read(&inbox)),
        )
        .await?;
        Ok(json!({"tip": tip, "reference": reference}))
    }
}

fn submission_ref(bytes: &[u8], branch: &str, oid: &str) -> Result<Option<String>> {
    let mut matched = None;
    for line in std::str::from_utf8(bytes)?.lines() {
        let (target, reference) = line.split_once('\t').context("invalid inbox ref record")?;
        if target != oid {
            continue;
        }
        if let Some((prefix, suffix)) = reference
            .strip_prefix("refs/remotes/")
            .and_then(|reference| reference.split_once('/'))
            && suffix == branch
        {
            config::validate_name(prefix)?;
            ensure!(
                matched.is_none(),
                "multiple inbox refs matched the submitted branch"
            );
            matched = Some(reference.to_owned());
        }
    }
    Ok(matched)
}

pub async fn dispatch(input: Value, config: Config) -> Result<Value> {
    let Request { repo, action } =
        serde_json::from_value(input).context("invalid Git operation")?;
    let repo = Repository::open(repo, config).await?;
    match action {
        Action::Detail => repo.detail().await,
        Action::Diff { path, staged } => repo.diff(&path, staged).await,
        Action::CommitDetail { oid } => repo.commit_detail(&oid).await,
        Action::Stage {
            head,
            expected_branch,
            expected_index,
            path,
            stage,
        } => {
            repo.stage(head, expected_branch, expected_index, path, stage)
                .await
        }
        Action::Commit {
            head,
            expected_branch,
            expected_index,
            message,
        } => {
            repo.commit(head, expected_branch, &expected_index, &message)
                .await
        }
        Action::Switch {
            head,
            expected_branch,
            branch,
            create,
        } => repo.switch(head, expected_branch, &branch, create).await,
        Action::Fetch { remote, url } => {
            repo.fetch(&remote, &url, None).await?;
            Ok(json!({"remote": remote}))
        }
        Action::Pull {
            head,
            remote,
            url,
            branch,
        } => repo.pull(head, &remote, &url, &branch).await,
        Action::Push {
            head,
            expected_mode,
            remote,
            url,
            branch,
        } => repo.push(head, &remote, &url, &branch, expected_mode).await,
        Action::Mode { remote, url, mode } => {
            repo.verified_remote(&remote, &url, true).await?;
            repo.verify()?;
            push_client::web_pin(&repo.root, &remote, &url, mode.into())?;
            Ok(json!({"mode":mode}))
        }
        Action::OwnTip {
            remote,
            url,
            reference,
            tip,
        } => repo.own_tip(&remote, &url, &reference, &tip).await,
    }
}

pub fn git_command() -> Result<Command> {
    Ok(Command::from(git_command_sync()?))
}

pub fn git_command_sync() -> Result<std::process::Command> {
    let mut command = std::process::Command::new(crate::net::trusted_git()?);
    for (name, _) in std::env::vars_os() {
        let bytes = name.as_encoded_bytes();
        if bytes.starts_with(b"GIT_")
            && !matches!(
                bytes,
                b"GIT_PEER_TEST_DIR"
                    | b"GIT_AUTHOR_NAME"
                    | b"GIT_AUTHOR_EMAIL"
                    | b"GIT_COMMITTER_NAME"
                    | b"GIT_COMMITTER_EMAIL"
                    | b"GIT_CONFIG_GLOBAL"
                    | b"GIT_CONFIG_NOSYSTEM"
            )
        {
            command.env_remove(name);
        }
    }
    command
        .args([
            "--no-replace-objects",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "maintenance.auto=false",
            "-c",
            "fetch.writeCommitGraph=false",
        ])
        .env("GIT_ALLOW_PROTOCOL", "git+iroh")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    Ok(command)
}

pub fn network_helper(command: &mut Command, url: &str) -> Result<tempfile::TempDir> {
    let dir = tempfile::tempdir().context("set up the iroh remote helper")?;
    let executable = std::env::current_exe().context("find the git-peer executable")?;
    std::os::unix::fs::symlink(executable, dir.path().join("git-remote-git+iroh"))?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(dir.path().to_owned()).chain(std::env::split_paths(&path)),
    )?;
    command.env("PATH", path).env(EXACT_REMOTE, url);
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_paths_are_literal_and_require_an_exact_match() -> Result<()> {
        let (files, truncated) =
            parse_changes(b"M  tracked\0?? new\nfile\0 M :(glob)here\0", false)?;
        assert!(!truncated);
        assert!(find_file(&files, "tracked")?.staged);
        assert!(!find_file(&files, "new\nfile")?.staged);
        assert_eq!(find_file(&files, ":(glob)here")?.worktree, 'M');
        assert!(find_file(&files, "../tracked").is_err());
        assert!(find_file(&files, "new").is_err());
        assert!(parse_changes(b"M  incomplete", true)?.0.is_empty());
        Ok(())
    }

    #[test]
    fn submissions_match_actual_inbox_refs_and_full_branch() -> Result<()> {
        let bytes = b"old\trefs/remotes/bob/feature/x\nnew\trefs/remotes/bob/x\nnew\trefs/remotes/bob/feature/x\n";
        assert_eq!(
            submission_ref(bytes, "feature/x", "new")?.as_deref(),
            Some("refs/remotes/bob/feature/x")
        );
        assert_eq!(submission_ref(bytes, "feature", "new")?, None);
        let ambiguous = b"new\trefs/remotes/bob/feature/x\nnew\trefs/remotes/carol/feature/x\n";
        assert!(submission_ref(ambiguous, "feature/x", "new").is_err());
        Ok(())
    }

    #[test]
    fn mutation_requires_explicit_head_and_current_branch() {
        let mut input = json!({"repo":"project", "op":"git-commit", "message":"first"});
        assert!(serde_json::from_value::<Request>(input.clone()).is_err());
        input["head"] = Value::Null;
        assert!(serde_json::from_value::<Request>(input.clone()).is_err());
        input["expected_branch"] = json!("main");
        assert!(serde_json::from_value::<Request>(input.clone()).is_err());
        input["expected_index"] = json!("current");
        assert!(serde_json::from_value::<Request>(input).is_ok());
    }
}
