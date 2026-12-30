use std::{
    env,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{OpenOptionsExt, PermissionsExt, symlink},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt};

const CONTEXT_ENV: &str = "GIT_PEER_HOOK_CONTEXT";
const MAX_PACKET: usize = 8192;
const MAX_PACK: usize = 64 * 1024 * 1024;
const MAX_STORAGE: u64 = 2 * 1024 * 1024 * 1024;
const MAX_BRANCHES: usize = 128;
const REF_BASE: &str = "refs/heads/";
const HIDDEN_REFS: &str = "refs/remotes";
const DIRECT_HOOKS: &[&str] = &[
    "pre-receive",
    "update",
    "proc-receive",
    "reference-transaction",
    "post-receive",
    "post-update",
    "push-to-checkout",
    "pre-auto-gc",
];

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum PushMode {
    Inbox { prefix: String },
    Direct,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HookContext {
    pub operation: String,
    pub repository: String,
    pub registration: String,
    pub peer: String,
    pub git_dir: PathBuf,
    pub mode: PushMode,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Update {
    pub old: String,
    pub new: String,
    pub reference: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Receipt {
    pub operation: String,
    pub time: u64,
    pub repository: String,
    pub registration: String,
    pub peer: String,
    pub mode: PushMode,
    pub updates: Vec<Update>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_updates: usize,
}

fn is_zero(number: &usize) -> bool {
    *number == 0
}

#[derive(Deserialize, Serialize)]
struct HookState {
    context: HookContext,
    executable: PathBuf,
    objects: PathBuf,
    host_hooks: Option<PathBuf>,
}

pub struct ReceivePack {
    scratch: TempDir,
    state: HookState,
    receive_dir: PathBuf,
    config_root: PathBuf,
    data_root: PathBuf,
    _lock: File,
}

impl ReceivePack {
    pub fn prepare(context: HookContext) -> Result<Self> {
        ensure!(
            context.git_dir.is_absolute()
                && !context.operation.is_empty()
                && context.operation.len() <= 100
                && context
                    .operation
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "invalid push context"
        );
        let executable = crate::net::trusted_git()?;
        let root = output(
            clean_git(&executable)
                .arg("--git-dir")
                .arg(&context.git_dir)
                .args(["rev-parse", "--path-format=absolute", "--git-common-dir"]),
        )?;
        let common = Path::new(root.trim_end_matches('\n')).canonicalize()?;
        let objects = common.join("objects").canonicalize()?;
        ensure!(objects.is_dir(), "Git object store is unavailable");

        let data = crate::config::ensure_data_dir()?;
        let config_root = crate::config::config_dir()?
            .parent()
            .context("missing Git Peer configuration root")?
            .to_path_buf();
        let data_root = data
            .parent()
            .context("missing Git Peer data root")?
            .to_path_buf();
        // Serialize receives to the same pinned Git storage, including linked worktrees.
        // Git's compare-and-swap protection still guards against concurrent local writers.
        let lock_dir = data.join("push-locks");
        fs::create_dir_all(&lock_dir)?;
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&common, &mut hash);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(lock_dir.join(format!("{:016x}", std::hash::Hasher::finish(&hash))))?;
        ensure!(lock.metadata()?.is_file(), "invalid receive lock");
        fs2::FileExt::try_lock_exclusive(&lock)
            .context("another push is active for this repository")?;
        let scratch = tempfile::Builder::new()
            .prefix("receive-")
            .tempdir_in(&data)?;
        let mut state = HookState {
            context,
            executable,
            objects,
            host_hooks: None,
        };
        let hooks = scratch.path().join("hooks");
        fs::create_dir(&hooks)?;
        let program = env::current_exe()?.canonicalize()?;
        let receive_dir = match &state.context.mode {
            PushMode::Inbox { prefix } => {
                check_storage(&state.objects)?;
                for name in ["pre-receive", "proc-receive", "post-receive"] {
                    symlink(&program, hooks.join(name))?;
                }
                validate_prefix(&state, prefix)?;
                let format = output(git(&state).args(["rev-parse", "--show-object-format"]))?;
                ensure!(
                    matches!(format.trim(), "sha1" | "sha256"),
                    "unsupported Git object format"
                );
                let dir = scratch.path().join("inbox.git");
                output(
                    clean_git(&state.executable)
                        .args(["init", "--bare", "--template="])
                        .arg(format!("--object-format={}", format.trim()))
                        .arg(&dir),
                )?;
                dir
            }
            PushMode::Direct => {
                ensure_bare(&state)?;
                let directory = host_hooks_path(&state)?;
                for &name in DIRECT_HOOKS {
                    if matches!(
                        name,
                        "pre-receive" | "proc-receive" | "reference-transaction" | "post-receive"
                    ) || executable_hook(&directory.join(name))?
                    {
                        symlink(&program, hooks.join(name))?;
                    }
                }
                state.host_hooks = Some(directory);
                state.context.git_dir.clone()
            }
        };
        let context_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(scratch.path().join("context.json"))?;
        serde_json::to_writer(context_file, &state)?;
        Ok(Self {
            scratch,
            state,
            receive_dir,
            config_root,
            data_root,
            _lock: lock,
        })
    }

    pub fn command(&self) -> tokio::process::Command {
        let mut command = clean_git(&self.state.executable);
        let hooks = self.scratch.path().join("hooks");
        if matches!(self.state.context.mode, PushMode::Inbox { .. }) {
            let mut hooks_setting = std::ffi::OsString::from("core.hooksPath=");
            hooks_setting.push(&hooks);
            command
                .arg("-c")
                .arg(hooks_setting)
                .args([
                    "-c",
                    "receive.denyDeletes=true",
                    "-c",
                    "receive.denyNonFastForwards=true",
                    "-c",
                    "receive.denyCurrentBranch=refuse",
                    "-c",
                    "receive.shallowUpdate=false",
                    "-c",
                    "receive.advertisePushOptions=false",
                    "-c",
                    "receive.advertiseAtomic=false",
                    "-c",
                    "receive.hideRefs=refs/remotes/",
                    "-c",
                    "receive.autogc=false",
                    "-c",
                    "receive.fsckObjects=true",
                    "-c",
                    "receive.unpackLimit=1",
                ])
                .arg("-c")
                .arg(format!("receive.maxInputSize={MAX_PACK}"))
                .args(["-c", "receive.procReceiveRefs=refs/heads/"])
                .env("GIT_OBJECT_DIRECTORY", &self.state.objects);
        } else {
            // Use an environment override so the trampoline can give host hooks
            // the repository's original Git configuration.
            command
                .env("GIT_CONFIG_COUNT", "2")
                .env("GIT_CONFIG_KEY_0", "core.hooksPath")
                .env("GIT_CONFIG_VALUE_0", hooks)
                .env("GIT_CONFIG_KEY_1", "receive.hideRefs")
                .env("GIT_CONFIG_VALUE_1", HIDDEN_REFS);
        }
        command
            .arg("receive-pack")
            .arg("--")
            .arg(&self.receive_dir)
            .env(CONTEXT_ENV, self.scratch.path().join("context.json"))
            .env("XDG_CONFIG_HOME", &self.config_root)
            .env("XDG_DATA_HOME", &self.data_root)
            .env(crate::net::GIT_EXECUTABLE_ENV, &self.state.executable)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut command = tokio::process::Command::from(command);
        command.kill_on_drop(true);
        command
    }
}

fn clean_git(executable: &Path) -> Command {
    let mut command = Command::new(executable);
    command
        .env_clear()
        .env("PATH", crate::net::SYSTEM_PATH)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .current_dir("/")
        .stdin(Stdio::null());
    command
}

fn git(state: &HookState) -> Command {
    let mut command = clean_git(&state.executable);
    command
        .args(["-c", "core.hooksPath=/dev/null", "--git-dir"])
        .arg(&state.context.git_dir);
    command
}

fn output(command: &mut Command) -> Result<String> {
    let result = command.output()?;
    ensure!(
        result.status.success(),
        "Git could not validate the push destination"
    );
    Ok(String::from_utf8(result.stdout)?)
}

fn host_hooks_path(state: &HookState) -> Result<PathBuf> {
    let result = clean_git(&state.executable)
        .current_dir(&state.context.git_dir)
        .args(["rev-parse", "--path-format=absolute", "--git-path", "hooks"])
        .output()?;
    ensure!(
        result.status.success(),
        "Git could not locate the native hooks"
    );
    let path = result
        .stdout
        .strip_suffix(b"\n")
        .context("missing Git hooks path")?;
    let path = PathBuf::from(OsStr::from_bytes(path));
    ensure!(path.is_absolute(), "invalid Git hooks path");
    Ok(path)
}

fn executable_hook(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_file() && metadata.permissions().mode() & 0o111 != 0),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

fn check_storage(objects: &Path) -> Result<()> {
    let mut pending = vec![objects.to_path_buf()];
    let mut size = 0u64;
    let mut entries = 0u64;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            entries += 1;
            ensure!(entries < 500_000, "Git object storage entry limit reached");
            let metadata = entry.path().symlink_metadata()?;
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                size = size.saturating_add(metadata.len());
                ensure!(size <= MAX_STORAGE, "Git object storage quota reached");
            }
        }
    }
    Ok(())
}

fn ensure_bare(state: &HookState) -> Result<()> {
    ensure!(
        output(git(state).args(["rev-parse", "--is-bare-repository"]))?.trim() == "true",
        "direct writes require a bare repository"
    );
    let worktrees = output(git(state).args(["worktree", "list", "--porcelain"]))?;
    ensure!(
        worktrees
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count()
            == 1
            && worktrees.lines().any(|line| line == "bare"),
        "direct writes require a bare repository without attached worktrees"
    );
    Ok(())
}

fn validate_prefix(state: &HookState, prefix: &str) -> Result<()> {
    crate::config::validate_name(prefix)?;
    let remotes = output(git(state).arg("remote"))?;
    ensure!(
        !remotes.lines().any(|name| name == prefix),
        "the inbox prefix conflicts with a Git remote"
    );
    let inbox = format!("refs/remotes/{prefix}/");
    let fetches = git(state)
        .args(["config", "--get-regexp", r"^remote\..*\.fetch$"])
        .output()?;
    ensure!(
        fetches.status.success() || fetches.status.code() == Some(1),
        "could not check Git fetch destinations"
    );
    for entry in String::from_utf8(fetches.stdout)?.lines() {
        let Some((_, destination)) = entry.split_once(':') else {
            continue;
        };
        let fixed = destination.split('*').next().unwrap_or_default();
        ensure!(
            !inbox.starts_with(fixed) && !fixed.starts_with(&inbox),
            "the inbox prefix conflicts with a Git fetch rule"
        );
    }
    let refs = output(git(state).args(["for-each-ref", "--format=%(symref)", &inbox]))?;
    ensure!(
        refs.lines().all(str::is_empty),
        "the inbox contains a symbolic reference"
    );
    Ok(())
}

fn parse_command(line: &[u8]) -> Result<Update> {
    let line = std::str::from_utf8(line)?.trim_end_matches('\n');
    let mut fields = line.split(' ');
    let old = fields.next().context("missing old object ID")?;
    let new = fields.next().context("missing new object ID")?;
    let reference = fields.next().context("missing branch")?;
    ensure!(
        fields.next().is_none()
            && matches!(old.len(), 40 | 64)
            && new.len() == old.len()
            && [old, new].iter().all(|oid| oid
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
            && new.bytes().any(|byte| byte != b'0'),
        "push must create or fast-forward one branch"
    );
    let branch = reference
        .strip_prefix(REF_BASE)
        .context("push must target a branch")?;
    ensure!(
        !branch.is_empty()
            && branch != "HEAD"
            && reference.len() <= 1024
            && !reference
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace()),
        "invalid push branch"
    );
    Ok(Update {
        old: old.into(),
        new: new.into(),
        reference: reference.into(),
    })
}

fn size(header: [u8; 4]) -> Result<usize> {
    ensure!(
        header.iter().all(u8::is_ascii_hexdigit),
        "invalid push packet header"
    );
    let size = usize::from_str_radix(std::str::from_utf8(&header)?, 16)?;
    ensure!(
        size == 0 || (5..=MAX_PACKET).contains(&size),
        "invalid push packet length"
    );
    Ok(size)
}

/// Return the verified command prefix for receive-pack, leaving pack bytes unread.
pub async fn read_commands<R: AsyncRead + Unpin>(input: &mut R) -> Result<Vec<u8>> {
    let mut header = [0; 4];
    input.read_exact(&mut header).await?;
    let length = size(header)?;
    if length == 0 {
        return Ok(header.into()); // no update requested
    }
    let mut packet = vec![0; length - 4];
    input.read_exact(&mut packet).await?;
    let (command, capabilities) = packet.split_at(
        packet
            .iter()
            .position(|byte| *byte == 0)
            .context("peer push requires report-status-v2")?,
    );
    let capabilities = &capabilities[1..];
    let capabilities = capabilities.strip_suffix(b"\n").unwrap_or(capabilities);
    ensure!(
        capabilities
            .iter()
            .all(|byte| byte.is_ascii_graphic() || *byte == b' ')
            && capabilities
                .split(|byte| *byte == b' ')
                .any(|name| name == b"report-status-v2"),
        "peer push requires report-status-v2"
    );
    parse_command(command)?;
    let mut flush = [0; 4];
    input.read_exact(&mut flush).await?;
    ensure!(
        &flush == b"0000",
        "push must contain exactly one branch update"
    );
    let mut bytes = header.to_vec();
    bytes.extend(packet);
    bytes.extend(flush);
    Ok(bytes)
}

pub fn is_hook(program: &Path) -> bool {
    env::var_os(CONTEXT_ENV).is_some()
        && program
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| DIRECT_HOOKS.contains(&name))
}

pub fn run_hook(program: &Path, authorize: impl Fn(&HookContext) -> Result<()>) -> Result<()> {
    ensure!(is_hook(program), "invalid receive hook");
    let context_path = PathBuf::from(env::var_os(CONTEXT_ENV).context("missing receive context")?);
    let state: HookState = serde_json::from_reader(File::open(&context_path)?)?;
    let scratch = context_path.parent().context("missing receive directory")?;
    let name = program
        .file_name()
        .and_then(OsStr::to_str)
        .context("missing receive hook name")?;
    let mut input = io::stdin().lock();
    if let Some(hooks) = &state.host_hooks {
        return run_direct_hook(&state, scratch, name, hooks, input, authorize);
    }
    match name {
        "pre-receive" => {
            let update = line_command(&mut input)?;
            authorize(&state.context)?;
            check_storage(&state.objects)?;
            let PushMode::Inbox { prefix } = &state.context.mode else {
                bail!("invalid submission destination");
            };
            validate_prefix(&state, prefix)?;
            output(git(&state).args(["check-ref-format", &update.reference]))?;
            Ok(())
        }
        "proc-receive" => proc_receive(&state, input, io::stdout().lock(), authorize, |receipt| {
            record_receipt(&receipt)
        }),
        "post-receive" => Ok(()),
        _ => bail!("unexpected receive hook"),
    }
}

fn host_hook(path: &Path) -> Result<Option<Command>> {
    if !executable_hook(path)? {
        return Ok(None);
    }
    let mut command = Command::new(path);
    command
        .args(env::args_os().skip(1))
        .env_remove(CONTEXT_ENV)
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_KEY_0")
        .env_remove("GIT_CONFIG_VALUE_0")
        .env_remove("GIT_CONFIG_KEY_1")
        .env_remove("GIT_CONFIG_VALUE_1");
    Ok(Some(command))
}

fn run_direct_hook(
    state: &HookState,
    scratch: &Path,
    name: &str,
    hooks: &Path,
    mut input: impl Read,
    authorize: impl Fn(&HookContext) -> Result<()>,
) -> Result<()> {
    if name == "proc-receive" {
        // An external dispatcher can update arbitrary destinations and claim
        // refs that the receive transaction never touched.
        eprintln!(
            "git peer: direct pushes cannot use receive.procReceiveRefs; choose an ordinary ref or adjust the server configuration"
        );
        bail!("unsupported receive dispatcher");
    }
    let mut native = host_hook(&hooks.join(name))?;
    let protected = name == "pre-receive"
        || (name == "reference-transaction"
            && env::args_os().nth(1).as_deref() == Some(OsStr::new("prepared")));
    if protected || name == "post-receive" {
        // Preserve the host hook's input verbatim without keeping an unbounded
        // list of Git commands in memory.
        let mut commands = tempfile::tempfile_in(scratch)?;
        io::copy(&mut input, &mut commands)?;
        commands.rewind()?;

        if protected {
            let check = || authorize(&state.context);
            check()?;
            for line in BufReader::new(&commands).split(b'\n') {
                let line = line?;
                let reference = line
                    .splitn(3, |byte| *byte == b' ')
                    .nth(2)
                    .context("invalid receive reference")?;
                ensure!(
                    reference != HIDDEN_REFS.as_bytes()
                        && !reference
                            .strip_prefix(HIDDEN_REFS.as_bytes())
                            .is_some_and(|suffix| suffix.starts_with(b"/")),
                    "push cannot update a reserved remote-tracking ref"
                );
            }
            if let Some(command) = &mut native {
                commands.rewind()?;
                ensure!(
                    command.stdin(commands).status()?.success(),
                    "host receive hook rejected the push"
                );
                check()?;
            }
            return Ok(());
        }

        let mut receipt = empty_receipt(state);
        // Keep room for the omission count and each comma between entries.
        let mut size = serde_json::to_vec(&receipt)?.len() + 50;
        for line in BufReader::new(&commands).split(b'\n') {
            let line = line?;
            let Some(update) = parse_confirmed_update(&line) else {
                continue;
            };
            let length = serde_json::to_vec(&update)?.len() + 1;
            if size + length <= crate::activity::MAX_RECORD {
                size += length;
                receipt.updates.push(update);
            } else {
                receipt.omitted_updates = receipt.omitted_updates.saturating_add(1);
            }
        }
        if !receipt.updates.is_empty() || receipt.omitted_updates != 0 {
            record_receipt(&receipt);
        }
        if let Some(command) = &mut native {
            commands.rewind()?;
            return Err(command.stdin(commands).exec().into());
        }
        return Ok(());
    }

    if let Some(command) = &mut native {
        if name == "update" {
            ensure!(
                command.status()?.success(),
                "host update hook rejected the ref"
            );
        } else {
            return Err(command.exec().into());
        }
    }
    Ok(())
}

fn parse_confirmed_update(line: &[u8]) -> Option<Update> {
    let mut fields = line.splitn(3, |byte| *byte == b' ');
    let old = std::str::from_utf8(fields.next()?).ok()?;
    let new = std::str::from_utf8(fields.next()?).ok()?;
    let reference = fields.next()?;
    // Git allows non-UTF-8 ref names. Quote them as byte escapes for the
    // JSON receipt rather than changing the accepted refs or losing a name.
    let reference = match std::str::from_utf8(reference) {
        Ok(reference) => reference.to_owned(),
        Err(_) => {
            let mut quoted = String::from("\"");
            for &byte in reference {
                use std::fmt::Write as _;
                write!(&mut quoted, "\\{byte:03o}").ok()?;
            }
            quoted.push('"');
            quoted
        }
    };
    (old != new).then(|| Update {
        old: old.into(),
        new: new.into(),
        reference,
    })
}

fn line_command(input: &mut impl BufRead) -> Result<Update> {
    let mut line = Vec::new();
    input.take(MAX_PACKET as u64).read_until(b'\n', &mut line)?;
    ensure!(
        line.last() == Some(&b'\n') && input.fill_buf()?.is_empty(),
        "expected one branch update"
    );
    parse_command(&line)
}

fn read_packet(input: &mut impl Read) -> Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let length = size(header)?;
    if length == 0 {
        return Ok(None);
    }
    let mut packet = vec![0; length - 4];
    input.read_exact(&mut packet)?;
    Ok(Some(packet))
}

fn packet(output: &mut impl Write, value: &str) -> Result<()> {
    writeln!(output, "{:04x}{value}", value.len() + 5)?;
    Ok(())
}

fn flush(output: &mut impl Write) -> Result<()> {
    output.write_all(b"0000")?;
    output.flush()?;
    Ok(())
}

fn proc_receive(
    state: &HookState,
    mut input: impl Read,
    mut response: impl Write,
    authorize: impl Fn(&HookContext) -> Result<()>,
    record: impl FnOnce(Receipt),
) -> Result<()> {
    let version = read_packet(&mut input)?.context("missing proc-receive version")?;
    ensure!(
        version.split(|byte| *byte == 0 || *byte == b'\n').next() == Some(b"version=1"),
        "unsupported proc-receive version"
    );
    ensure!(
        read_packet(&mut input)?.is_none(),
        "invalid proc-receive handshake"
    );
    packet(&mut response, "version=1")?;
    flush(&mut response)?;

    let command = read_packet(&mut input)?.context("missing branch update")?;
    let update = parse_command(&command)?;
    ensure!(
        read_packet(&mut input)?.is_none(),
        "expected one branch update"
    );
    match authorize(&state.context).and_then(|()| apply_inbox(state, &update)) {
        Ok(actual) => {
            if actual.old != actual.new {
                let mut receipt = empty_receipt(state);
                receipt.updates.push(actual.clone());
                record(receipt);
            }
            packet(&mut response, &format!("ok {}", update.reference))?;
            packet(
                &mut response,
                &format!("option refname {}", actual.reference),
            )?;
            packet(&mut response, &format!("option old-oid {}", actual.old))?;
            packet(&mut response, &format!("option new-oid {}", actual.new))?;
        }
        Err(_) => packet(
            &mut response,
            &format!("ng {} peer submission rejected", update.reference),
        )?,
    }
    flush(&mut response)
}

fn apply_inbox(state: &HookState, update: &Update) -> Result<Update> {
    let PushMode::Inbox { prefix } = &state.context.mode else {
        bail!("invalid submission destination");
    };
    validate_prefix(state, prefix)?;
    check_storage(&state.objects)?;
    let branch = update
        .reference
        .strip_prefix(REF_BASE)
        .context("invalid branch")?;
    let inbox = format!("refs/remotes/{prefix}/");
    let reference = format!("{inbox}{branch}");
    output(git(state).args(["check-ref-format", &reference]))?;
    ensure!(
        output(git(state).args(["cat-file", "-t", &update.new]))?.trim() == "commit",
        "push must update a branch to a commit"
    );
    let refs = output(git(state).args([
        "for-each-ref",
        "--format=%(objectname) %(refname)",
        "--count=129",
        &inbox,
    ]))?;
    let existing = refs
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find_map(|(oid, name)| (name == reference).then_some(oid));
    ensure!(
        existing.is_some() || refs.lines().count() < MAX_BRANCHES,
        "inbox branch limit reached"
    );
    let old = existing
        .map(str::to_owned)
        .unwrap_or_else(|| "0".repeat(update.new.len()));
    if old != update.new {
        if existing.is_some() {
            output(git(state).args(["merge-base", "--is-ancestor", &old, &update.new]))?;
        }
        update_reference(state, &reference, &update.new, &old)?;
    }
    Ok(Update {
        old,
        new: update.new.clone(),
        reference,
    })
}

fn update_reference(state: &HookState, reference: &str, new: &str, old: &str) -> Result<()> {
    output(git(state).args(["update-ref", "--no-deref", reference, new, old]))?;
    Ok(())
}

fn empty_receipt(state: &HookState) -> Receipt {
    Receipt {
        operation: state.context.operation.clone(),
        time: crate::activity::now(),
        repository: state.context.repository.clone(),
        registration: state.context.registration.clone(),
        peer: state.context.peer.clone(),
        mode: state.context.mode.clone(),
        updates: Vec::new(),
        omitted_updates: 0,
    }
}

fn record_receipt(receipt: &Receipt) {
    if crate::activity::store_receipt(receipt).is_err() {
        eprintln!("The ref was updated, but the host could not save its receipt.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command_packet(capabilities: &str, reference: &str) -> Vec<u8> {
        let payload = format!(
            "{} {} {reference}\0{capabilities}\n",
            "0".repeat(40),
            "a".repeat(40)
        );
        format!("{:04x}{payload}0000", payload.len() + 4).into_bytes()
    }

    #[tokio::test]
    async fn command_prefix_checks_capabilities_and_leaves_pack_unread() -> Result<()> {
        let command = command_packet("report-status-v2 side-band-64k", "refs/heads/main");
        let mut bytes = command.clone();
        bytes.extend(b"PACK");
        let mut input = bytes.as_slice();
        assert_eq!(read_commands(&mut input).await?, command);
        assert_eq!(input, b"PACK");
        assert!(
            read_commands(&mut command_packet("report-status", "refs/heads/main").as_slice())
                .await
                .is_err()
        );
        assert!(
            read_commands(&mut command_packet("report-status-v2", "refs/tags/main").as_slice())
                .await
                .is_err()
        );
        let mut multi = command;
        multi.truncate(multi.len() - 4);
        multi.extend(command_packet("report-status-v2", "refs/heads/extra"));
        assert!(read_commands(&mut multi.as_slice()).await.is_err());
        assert_eq!(read_commands(&mut b"0000".as_slice()).await?, b"0000");
        let interrupted = command_packet("report-status-v2", "refs/heads/main");
        assert!(
            read_commands(&mut &interrupted[..interrupted.len() - 2])
                .await
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn proc_hook_maps_branch_and_records_only_confirmed_update() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let git_dir = fixture.path().join("repo.git");
        let executable = crate::net::trusted_git()?;
        output(
            clean_git(&executable)
                .args(["init", "--bare", "--template="])
                .arg(&git_dir),
        )?;
        let state = HookState {
            context: HookContext {
                operation: "test-op".into(),
                repository: "repo".into(),
                registration: "test-registration".into(),
                peer: "test-peer".into(),
                git_dir: git_dir.clone(),
                mode: PushMode::Inbox {
                    prefix: "bob".into(),
                },
            },
            executable,
            objects: git_dir.join("objects"),
            host_hooks: None,
        };
        let empty_tree =
            output(git(&state).args(["hash-object", "-t", "tree", "-w", "/dev/null"]))?;
        let commit = output(
            git(&state)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .args(["commit-tree", empty_tree.trim(), "-m", "submission"]),
        )?;
        let payload = format!("{} {} refs/heads/main\n", "0".repeat(40), commit.trim());
        let flow = format!("000eversion=1\n0000{:04x}{payload}0000", payload.len() + 4);
        let mut response = Vec::new();
        proc_receive(
            &state,
            flow.as_bytes(),
            &mut response,
            |_| bail!("grant revoked"),
            |_| panic!("denied submission cannot produce a receipt"),
        )?;
        assert!(String::from_utf8(response)?.contains("ng refs/heads/main"));

        let mut response = Vec::new();
        let mut receipt = None;
        proc_receive(
            &state,
            flow.as_bytes(),
            &mut response,
            |_| Ok(()),
            |confirmed| receipt = Some(confirmed),
        )?;
        assert!(String::from_utf8(response)?.contains("option refname refs/remotes/bob/main"));
        let receipt = receipt.context("missing confirmed receipt")?;
        assert_eq!(receipt.updates.len(), 1);
        assert_eq!(receipt.updates[0].new, commit.trim());
        assert_eq!(receipt.operation, "test-op");
        let refs = output(git(&state).args(["for-each-ref", "--format=%(refname)"]))?;
        assert_eq!(refs.trim(), "refs/remotes/bob/main");
        proc_receive(
            &state,
            flow.as_bytes(),
            Vec::new(),
            |_| Ok(()),
            |_| panic!("unchanged submission cannot produce a receipt"),
        )?;

        let absent = "0".repeat(40);
        let invalid = Update {
            old: absent.clone(),
            new: empty_tree.trim().into(),
            reference: "refs/heads/not-a-commit".into(),
        };
        assert!(apply_inbox(&state, &invalid).is_err());
        let successes = std::thread::scope(|scope| {
            let claim = || {
                update_reference(&state, "refs/remotes/bob/race", commit.trim(), &absent).is_ok()
            };
            let first = scope.spawn(claim);
            let second = scope.spawn(claim);
            usize::from(first.join().unwrap()) + usize::from(second.join().unwrap())
        });
        assert_eq!(successes, 1, "only one contender can create the ref");
        Ok(())
    }

    #[test]
    fn aggregate_quota_counts_storage_before_accepting_a_push() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let quarantine = fixture.path().join("incoming");
        fs::create_dir(&quarantine)?;
        let pack = File::create(quarantine.join("objects.pack"))?;
        pack.set_len(MAX_STORAGE)?;
        check_storage(fixture.path())?;
        pack.set_len(MAX_STORAGE + 1)?;
        assert!(check_storage(fixture.path()).is_err());
        Ok(())
    }
}
