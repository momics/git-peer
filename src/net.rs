use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{
        AfterHandshakeOutcome, ConnectError, ConnectingError, Connection, ConnectionError,
        EndpointHooks, Side, presets,
    },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    process::Command,
    signal::unix::{SignalKind, signal},
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::timeout,
};

use crate::{
    Link,
    activity::{self, Activity, ConnectionStatus},
    config,
    diagnostics::Diagnostic,
    push::{self, HookContext, PushMode, ReceivePack},
    push_client::{self, ExpectedMode},
};

const ALPN: &[u8] = b"git-peer/1";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HANDSHAKES: usize = 64;
const MAX_TRANSFERS: usize = 16;
const MAX_REQUESTS_PER_PEER: usize = 4;
const MAX_LOCAL_HEADERS: usize = 16;
const MAX_LOCAL_FORWARDS: usize = 16;
const REQUEST_LIMIT: usize = 8192;
const RESPONSE_LIMIT: usize = 8 * 1024 * 1024;
const DENIED: &str = "repository unavailable or access denied";
const BUSY: &str = "peer is busy; try again";
const TIMED_OUT: &str = "timed out connecting to peer";
const UNREACHABLE: &str = "could not reach peer";
const MODE_MISMATCH: &str = "the host granted a different push destination";
const PUSH_UNAVAILABLE: &str = "could not start Git receive-pack";

#[derive(Debug)]
enum DialFailure {
    Denied,
    Busy,
    Timeout,
    Unreachable,
    ModeMismatch,
    PushUnavailable,
}

impl DialFailure {
    fn from_close(reason: Option<ConnectionError>) -> Self {
        match reason {
            Some(ConnectionError::ApplicationClosed(close)) if close.error_code == 1u32.into() => {
                Self::Denied
            }
            Some(ConnectionError::ApplicationClosed(close)) if close.error_code == 2u32.into() => {
                Self::Busy
            }
            Some(ConnectionError::TimedOut) => Self::Timeout,
            _ => Self::Unreachable,
        }
    }

    fn from_reply(message: &str) -> Self {
        match message {
            DENIED => Self::Denied,
            BUSY => Self::Busy,
            TIMED_OUT => Self::Timeout,
            MODE_MISMATCH => Self::ModeMismatch,
            PUSH_UNAVAILABLE => Self::PushUnavailable,
            _ => Self::Unreachable,
        }
    }

    fn message(&self) -> &'static str {
        match self {
            Self::Denied => DENIED,
            Self::Busy => BUSY,
            Self::Timeout => TIMED_OUT,
            Self::Unreachable => UNREACHABLE,
            Self::ModeMismatch => MODE_MISMATCH,
            Self::PushUnavailable => PUSH_UNAVAILABLE,
        }
    }

    fn diagnostic(&self, key: EndpointId, pushing: bool) -> Diagnostic {
        let hint = match self {
            Self::Denied if pushing => "Ask the host to check the push grant with `git peer list`.",
            Self::Denied => {
                "Share the result of `git peer id` with the host and ask them to check your read access."
            }
            Self::Busy => "Retry in a moment.",
            Self::Timeout | Self::Unreachable if pushing => {
                "Check that the host is online and both machines are running a build of git peer that supports native push."
            }
            Self::Timeout | Self::Unreachable => {
                "Ask the other machine's owner to check `git peer status` and confirm the machine is online."
            }
            Self::ModeMismatch => {
                "Confirm the intended destination with the host, then run git peer push-mode again."
            }
            Self::PushUnavailable => {
                "Ask the host to check the registered repository and whether another push is active."
            }
        };
        let message = match self {
            Self::Timeout | Self::Unreachable => format!("{} {}", self.message(), key.fmt_short()),
            _ => self.message().to_owned(),
        };
        Diagnostic::new(message).hint(hint)
    }
}
pub const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
pub const GIT_EXECUTABLE_ENV: &str = "GIT_PEER_GIT";

#[derive(Default)]
struct PeerLimits {
    keys: Mutex<HashMap<EndpointId, Weak<Semaphore>>>,
}

impl PeerLimits {
    fn try_acquire(&self, key: EndpointId) -> Option<OwnedSemaphorePermit> {
        let mut keys = self.keys.lock().ok()?;
        keys.retain(|_, entry| entry.strong_count() > 0);
        let limit = keys.entry(key).or_default();
        let semaphore = limit.upgrade().unwrap_or_else(|| {
            let semaphore = Arc::new(Semaphore::new(MAX_REQUESTS_PER_PEER));
            *limit = Arc::downgrade(&semaphore);
            semaphore
        });
        semaphore.try_acquire_owned().ok()
    }
}

pub fn trusted_git() -> Result<PathBuf> {
    let requested = match std::env::var_os(GIT_EXECUTABLE_ENV) {
        Some(path) => PathBuf::from(path),
        None => [Path::new("/usr/bin/git"), Path::new("/bin/git")]
            .into_iter()
            .find(|path| path.is_file())
            .context("system Git was not found; set GIT_PEER_GIT to a trusted absolute executable")?
            .to_path_buf(),
    };
    ensure!(
        requested.is_absolute(),
        "GIT_PEER_GIT must be an absolute path"
    );
    let path = requested
        .canonicalize()
        .with_context(|| format!("resolve Git executable {}", requested.display()))?;
    let executable = path.metadata()?;
    ensure!(
        executable.is_file() && executable.permissions().mode() & 0o111 != 0,
        "Git executable {} is not an executable file",
        path.display()
    );
    // getuid has no inputs and reads the process identity.
    let uid = unsafe { libc::geteuid() };
    for component in path.ancestors() {
        let metadata = component.metadata()?;
        ensure!(
            metadata.uid() == 0 || metadata.uid() == uid,
            "Git executable path {} is owned by another user",
            component.display()
        );
        ensure!(
            metadata.permissions().mode() & 0o022 == 0,
            "Git executable path {} is group- or world-writable",
            component.display()
        );
    }
    Ok(path)
}

struct InboundAuthorization(Activity);

impl std::fmt::Debug for InboundAuthorization {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("InboundAuthorization")
            .finish_non_exhaustive()
    }
}

impl EndpointHooks for InboundAuthorization {
    async fn after_handshake<'a>(&'a self, connection: &'a Connection) -> AfterHandshakeOutcome {
        if connection.side() == Side::Client {
            return AfterHandshakeOutcome::Accept;
        }

        let key = connection.remote_id().to_string();
        let status = match config::load() {
            Ok(config) => {
                let mut status = ConnectionStatus::Denied;
                for repo in config
                    .repos
                    .values()
                    .filter(|repo| repo.read.contains(&key))
                {
                    if repo.verified_git_dir().is_ok() {
                        status = ConnectionStatus::Admitted;
                        break;
                    }
                    status = ConnectionStatus::Unavailable;
                }
                status
            }
            Err(_) => ConnectionStatus::Unavailable,
        };
        let outcome = match status {
            ConnectionStatus::Admitted => AfterHandshakeOutcome::Accept,
            ConnectionStatus::Denied | ConnectionStatus::Unavailable => {
                AfterHandshakeOutcome::Reject {
                    error_code: 1u32.into(),
                    reason: DENIED.as_bytes().to_vec(),
                }
            }
        };
        self.0.connection(key, status);
        outcome
    }
}

#[derive(Serialize, Deserialize)]
enum Request {
    Repos,
    Fetch {
        repo: String,
    },
    Inbox {
        repo: String,
    },
    Push {
        repo: String,
        mode: ExpectedMode,
    },
    NegotiatePush {
        repo: String,
        expected: Option<ExpectedMode>,
    },
}

impl Request {
    fn repository(&self) -> Option<&str> {
        match self {
            Self::Repos => None,
            Self::Fetch { repo }
            | Self::Inbox { repo }
            | Self::Push { repo, .. }
            | Self::NegotiatePush { repo, .. } => Some(repo),
        }
    }
}

#[derive(Serialize, Deserialize)]
enum LocalRequest {
    Status,
    Forward { key: EndpointId, request: Request },
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Repos(Vec<String>),
    Ready,
    PushReady { mode: ExpectedMode },
    Status { key: String, repositories: usize },
    Failed(String),
}

pub enum Readiness {
    Ready { key: String, repositories: usize },
    ConfigurationError(String),
}

struct Tunnel {
    recv: Box<dyn AsyncRead + Send + Unpin>,
    send: Box<dyn AsyncWrite + Send + Unpin>,
    endpoint: Option<Endpoint>,
    reply: Option<Reply>,
}

async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> Result<T> {
    let len = reader.read_u32().await? as usize;
    ensure!(len <= limit, "protocol frame too large");
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn write_frame<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    writer.write_u32(bytes.len().try_into()?).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

fn socket_path() -> Result<PathBuf> {
    Ok(config::data_dir()?.join("peer.sock"))
}

fn loopback_directory() -> Option<PathBuf> {
    std::env::var_os("GIT_PEER_TEST_DIR").map(PathBuf::from)
}

async fn bind(activity: Option<Activity>) -> Result<Endpoint> {
    use iroh::address_lookup::{DnsAddressLookup, PkarrResolver};

    let mut builder = Endpoint::builder(presets::N0);
    if loopback_directory().is_some() {
        builder = builder
            .clear_address_lookup()
            .clear_relay_transports()
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")?;
    } else if activity.is_none() {
        // Only listeners publish addresses. A temporary client must not replace
        // the listening address associated with the same persistent identity.
        builder = builder
            .clear_address_lookup()
            .address_lookup(PkarrResolver::n0_dns())
            .address_lookup(DnsAddressLookup::n0_dns());
    }
    builder = builder.secret_key(config::secret()?);
    if let Some(activity) = activity {
        builder = builder
            .alpns(vec![ALPN.to_vec()])
            .hooks(InboundAuthorization(activity));
    }
    Ok(builder.bind().await?)
}

async fn dial(
    endpoint: &Endpoint,
    key: EndpointId,
    request: &Request,
) -> std::result::Result<
    (
        iroh::endpoint::SendStream,
        iroh::endpoint::RecvStream,
        Reply,
    ),
    DialFailure,
> {
    let addr = if let Some(dir) = loopback_directory() {
        let bytes = fs::read(dir.join(key.to_string())).map_err(|_| DialFailure::Unreachable)?;
        let addr: EndpointAddr =
            serde_json::from_slice(&bytes).map_err(|_| DialFailure::Unreachable)?;
        if addr.id != key {
            return Err(DialFailure::Unreachable);
        }
        addr
    } else {
        EndpointAddr::new(key)
    };

    timeout(CONNECT_TIMEOUT, async {
        let connection = endpoint
            .connect(addr, ALPN)
            .await
            .map_err(|error| match error {
                ConnectError::Connecting {
                    source: ConnectingError::ConnectionError { source, .. },
                    ..
                }
                | ConnectError::Connection { source, .. } => DialFailure::from_close(Some(source)),
                _ => DialFailure::Unreachable,
            })?;
        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .map_err(|error| DialFailure::from_close(Some(error)))?;
        write_frame(&mut send, request)
            .await
            .map_err(|_| DialFailure::from_close(connection.close_reason()))?;
        let reply = read_frame(&mut recv, RESPONSE_LIMIT)
            .await
            .map_err(|_| DialFailure::from_close(connection.close_reason()))?;
        Ok((send, recv, reply))
    })
    .await
    .map_err(|_| DialFailure::Timeout)?
}

async fn connect(key: EndpointId, request: Request) -> Result<Tunnel> {
    let pushing = matches!(
        request,
        Request::Push { .. } | Request::NegotiatePush { .. }
    );
    config::ensure_data_dir()?;
    match UnixStream::connect(socket_path()?).await {
        Ok(mut socket) => {
            write_frame(&mut socket, &LocalRequest::Forward { key, request }).await?;
            let (recv, send) = socket.into_split();
            return Ok(Tunnel {
                recv: Box::new(recv),
                send: Box::new(send),
                endpoint: None,
                reply: None,
            });
        }
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) => {}
        Err(err) => return Err(err).context("could not connect to local git peer service"),
    }

    let endpoint = bind(None).await?;
    let (send, recv, reply) = dial(&endpoint, key, &request)
        .await
        .map_err(|error| error.diagnostic(key, pushing))?;
    Ok(Tunnel {
        recv: Box::new(recv),
        send: Box::new(send),
        endpoint: Some(endpoint),
        reply: Some(reply),
    })
}

pub async fn readiness() -> Result<Readiness> {
    Ok(listener_status().await?.1)
}

pub async fn listener_status() -> Result<(Option<u32>, Readiness)> {
    timeout(HEADER_TIMEOUT, async {
        let mut socket = UnixStream::connect(socket_path()?).await?;
        let pid = socket
            .peer_cred()
            .ok()
            .and_then(|cred| cred.pid())
            .and_then(|pid| pid.try_into().ok());
        write_frame(&mut socket, &LocalRequest::Status).await?;
        let state = match read_frame(&mut socket, RESPONSE_LIMIT).await? {
            Reply::Status { key, repositories } => Readiness::Ready { key, repositories },
            Reply::Failed(message) => Readiness::ConfigurationError(message),
            _ => bail!("invalid local service response"),
        };
        Ok((pid, state))
    })
    .await
    .context("timed out waiting for local git peer service")?
}

async fn peer_reply(tunnel: &mut Tunnel, key: EndpointId, pushing: bool) -> Result<Reply> {
    let reply = match tunnel.reply.take() {
        Some(reply) => reply,
        None => timeout(
            CONNECT_TIMEOUT + HEADER_TIMEOUT,
            read_frame(&mut tunnel.recv, RESPONSE_LIMIT),
        )
        .await
        .map_err(|_| DialFailure::Timeout.diagnostic(key, pushing))?
        .map_err(|_| DialFailure::Unreachable.diagnostic(key, pushing))?,
    };
    match reply {
        Reply::Failed(message) => Err(DialFailure::from_reply(&message)
            .diagnostic(key, pushing)
            .into()),
        _ => Ok(reply),
    }
}

pub async fn repos(key: &str) -> Result<Vec<String>> {
    let key: EndpointId = key.parse()?;
    let mut tunnel = connect(key, Request::Repos).await?;
    let reply = peer_reply(&mut tunnel, key, false).await;
    if let Some(endpoint) = &tunnel.endpoint {
        endpoint.close().await;
    }
    match reply? {
        Reply::Repos(names) => Ok(names),
        _ => bail!("invalid repository discovery response"),
    }
}

enum BridgeMode {
    Forward,
    ReceiveInbox,
    ReceiveDirect,
}

async fn bridge(
    mut upload_in: impl AsyncWrite + Unpin,
    mut from_client: impl AsyncRead + Unpin,
    mut to_client: impl AsyncWrite + Unpin,
    mut upload_out: impl AsyncRead + Unpin,
    mode: BridgeMode,
) -> Result<()> {
    let input = async {
        if matches!(mode, BridgeMode::ReceiveInbox) {
            let prefix = timeout(CONNECT_TIMEOUT, push::read_commands(&mut from_client)).await??;
            upload_in.write_all(&prefix).await?;
        }
        tokio::io::copy(&mut from_client, &mut upload_in).await?;
        upload_in.shutdown().await?;
        // Closing the child stdin, even if shutdown is a no-op for this handle,
        // lets upload-pack finish on a short or disconnected request.
        drop(upload_in);
        Ok::<(), anyhow::Error>(())
    };
    let output = async {
        let copied = tokio::io::copy(&mut upload_out, &mut to_client).await;
        if !matches!(mode, BridgeMode::Forward) && copied.is_err() {
            let _ = tokio::io::copy(&mut upload_out, &mut tokio::io::sink()).await;
        }
        copied?;
        to_client.shutdown().await?;
        Ok::<(), anyhow::Error>(())
    };
    tokio::pin!(input, output);
    tokio::select! {
        result = &mut input => {
            result?;
            output.await?;
        }
        result = &mut output => result?,
    }
    Ok(())
}

async fn handle_local(
    endpoint: Endpoint,
    mut socket: UnixStream,
    header: OwnedSemaphorePermit,
    forwards: &Semaphore,
) -> Result<()> {
    let request = timeout(HEADER_TIMEOUT, read_frame(&mut socket, REQUEST_LIMIT))
        .await
        .context("missing local request")??;

    match request {
        LocalRequest::Status => {
            let reply = match config::load() {
                Ok(cfg) => Reply::Status {
                    key: endpoint.id().to_string(),
                    repositories: cfg.repos.len(),
                },
                Err(err) => Reply::Failed(err.to_string()),
            };
            write_frame(&mut socket, &reply).await
        }
        LocalRequest::Forward { key, request } => {
            let Ok(_forward) = forwards.try_acquire() else {
                return write_frame(&mut socket, &Reply::Failed(BUSY.into())).await;
            };
            drop(header);
            match dial(&endpoint, key, &request).await {
                Ok((send, recv, reply)) => {
                    let ready = matches!(reply, Reply::Ready | Reply::PushReady { .. });
                    write_frame(&mut socket, &reply).await?;
                    if !ready {
                        return Ok(());
                    }
                    let (local_recv, local_send) = socket.into_split();
                    bridge(send, local_recv, local_send, recv, BridgeMode::Forward).await
                }
                Err(err) => write_frame(&mut socket, &Reply::Failed(err.message().into())).await,
            }
        }
    }
}

async fn finish_reply(mut send: iroh::endpoint::SendStream, reply: Reply) -> Result<()> {
    timeout(HEADER_TIMEOUT, write_frame(&mut send, &reply)).await??;
    send.finish()?;
    let _ = timeout(HEADER_TIMEOUT, send.stopped()).await;
    Ok(())
}

async fn handle_peer(
    connection: Connection,
    header: OwnedSemaphorePermit,
    keys: &PeerLimits,
    transfers: &Semaphore,
    git: &Path,
) -> Result<()> {
    let key = connection.remote_id();
    let Some(_peer) = keys.try_acquire(key) else {
        connection.close(2u32.into(), BUSY.as_bytes());
        return Ok(());
    };
    let key = key.to_string();
    let (mut send, mut recv) = timeout(HEADER_TIMEOUT, connection.accept_bi()).await??;
    let Ok(Ok(request)) = timeout(
        HEADER_TIMEOUT,
        read_frame::<Request>(&mut recv, REQUEST_LIMIT),
    )
    .await
    else {
        return Ok(());
    };
    if request
        .repository()
        .is_some_and(|name| config::validate_name(name).is_err())
    {
        return Ok(());
    }
    let Ok(config) = config::load() else {
        return finish_reply(send, Reply::Failed(DENIED.into())).await;
    };

    match request {
        Request::Repos => {
            let names = config
                .repos
                .into_iter()
                .filter_map(|(name, repo)| {
                    (repo.read.contains(&key) && repo.verified_git_dir().is_ok()).then_some(name)
                })
                .collect();
            finish_reply(send, Reply::Repos(names)).await?;
        }
        Request::Fetch { ref repo } | Request::Inbox { ref repo } => {
            let inbox = matches!(request, Request::Inbox { .. });
            let Some(repository) = config
                .repos
                .get(repo)
                .filter(|repo| repo.read.contains(&key))
            else {
                return finish_reply(send, Reply::Failed(DENIED.into())).await;
            };
            let Ok(git_dir) = repository.verified_git_dir() else {
                return finish_reply(send, Reply::Failed(DENIED.into())).await;
            };
            let prefix = if inbox {
                if repository.permission(&key) != Some(config::Permission::Push) {
                    return finish_reply(send, Reply::Failed(DENIED.into())).await;
                }
                let Some(prefix) = repository.inbox_prefix(&key) else {
                    return finish_reply(send, Reply::Failed(DENIED.into())).await;
                };
                Some(prefix)
            } else {
                None
            };
            let Ok(_transfer) = transfers.try_acquire() else {
                return finish_reply(send, Reply::Failed(BUSY.into())).await;
            };
            drop(header);
            let view = if let Some(prefix) = prefix {
                match inbox_view(git, &git_dir, prefix).await {
                    Ok(view) => Some(view),
                    Err(_) => {
                        return finish_reply(send, Reply::Failed(DENIED.into())).await;
                    }
                }
            } else {
                None
            };
            let mut command = server_git(git);
            upload_config(&mut command, view.is_some());
            if let Some((_, objects)) = &view {
                command.env("GIT_OBJECT_DIRECTORY", objects);
            }
            command
                .arg("upload-pack")
                .arg("--strict")
                .arg("--timeout=300")
                .arg("--")
                .arg(
                    view.as_ref()
                        .map_or(git_dir.as_path(), |(dir, _)| dir.path()),
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(_) => {
                    return finish_reply(
                        send,
                        Reply::Failed("could not start Git upload-pack".into()),
                    )
                    .await;
                }
            };
            let stdin = child.stdin.take().context("missing Git stdin")?;
            let stdout = child.stdout.take().context("missing Git stdout")?;
            write_frame(&mut send, &Reply::Ready).await?;
            bridge(stdin, recv, &mut send, stdout, BridgeMode::Forward).await?;
            let _ = timeout(HEADER_TIMEOUT, send.stopped()).await;
            ensure!(child.wait().await?.success(), "Git upload-pack failed");
        }
        Request::Push { ref repo, .. } | Request::NegotiatePush { ref repo, .. } => {
            let (expected, negotiated) = match request {
                Request::Push { mode, .. } => (Some(mode), false),
                Request::NegotiatePush { expected, .. } => (expected, true),
                _ => unreachable!(),
            };
            let Some(repository) = config.repos.get(repo) else {
                return finish_reply(send, Reply::Failed(DENIED.into())).await;
            };
            let Some(permission) = repository.permission(&key) else {
                return finish_reply(send, Reply::Failed(DENIED.into())).await;
            };
            let mode = match permission {
                config::Permission::Read => {
                    return finish_reply(send, Reply::Failed(DENIED.into())).await;
                }
                config::Permission::Push => ExpectedMode::Inbox,
                config::Permission::Write => ExpectedMode::Direct,
            };
            let Some(registration) = repository.registration_id() else {
                return finish_reply(send, Reply::Failed(DENIED.into())).await;
            };
            if expected.is_some_and(|expected| expected != mode) {
                return finish_reply(send, Reply::Failed(MODE_MISMATCH.into())).await;
            }
            let Ok((destination, git_dir)) = receive_destination(repository, git, &key, mode)
            else {
                return finish_reply(send, Reply::Failed(DENIED.into())).await;
            };
            let Ok(_transfer) = transfers.try_acquire() else {
                return finish_reply(send, Reply::Failed(BUSY.into())).await;
            };
            drop(header);
            let context = HookContext {
                operation: activity::operation_id(),
                repository: repo.clone(),
                registration: registration.into(),
                peer: key,
                git_dir,
                mode: destination,
            };
            let reply = if negotiated {
                Reply::PushReady { mode }
            } else {
                Reply::Ready
            };
            handle_push(send, recv, context, reply).await?;
        }
    }
    Ok(())
}

fn upload_config(command: &mut Command, inbox: bool) {
    let hidden = if inbox {
        "uploadpack.hideRefs=HEAD"
    } else {
        "uploadpack.hideRefs=refs/remotes"
    };
    command.args(["-c", hidden]);
    command.args([
        "-c",
        "uploadpack.allowTipSHA1InWant=false",
        "-c",
        "uploadpack.allowReachableSHA1InWant=false",
        "-c",
        "uploadpack.allowAnySHA1InWant=false",
        "-c",
        "uploadpack.allowRefInWant=false",
    ]);
}

fn server_git(git: &Path) -> Command {
    let mut command = Command::new(git);
    command
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn git_output(command: &mut Command) -> Result<Vec<u8>> {
    let output = timeout(HEADER_TIMEOUT, command.output()).await??;
    ensure!(
        output.status.success(),
        "Git could not open the authorized inbox"
    );
    Ok(output.stdout)
}

async fn inbox_view(
    git: &Path,
    source: &Path,
    prefix: &str,
) -> Result<(tempfile::TempDir, PathBuf)> {
    config::validate_name(prefix)?;
    let source_git = || {
        let mut command = server_git(git);
        command.arg("--git-dir").arg(source);
        command
    };
    let path = git_output(source_git().args([
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "objects",
    ]))
    .await?;
    let objects = PathBuf::from(std::ffi::OsStr::from_bytes(
        path.strip_suffix(b"\n")
            .context("missing Git objects path")?,
    ));
    ensure!(objects.is_absolute(), "invalid Git objects path");
    let format = git_output(source_git().args(["rev-parse", "--show-object-format"])).await?;
    let (format, oid_length) = match format.as_slice() {
        b"sha1\n" => ("sha1", 40),
        b"sha256\n" => ("sha256", 64),
        _ => bail!("unsupported Git objects format"),
    };
    let dir = tempfile::tempdir_in(config::ensure_data_dir()?)?;
    git_output(
        server_git(git)
            .args([
                "init",
                "--bare",
                "--template=",
                "--initial-branch=peer-inbox",
            ])
            .arg(format!("--object-format={format}"))
            .arg(dir.path()),
    )
    .await?;
    // Keep an unborn inbox view from advertising any HEAD symref capability.
    fs::write(dir.path().join("HEAD"), format!("{:0oid_length$}\n", 0))?;
    let namespace = format!("refs/remotes/{prefix}/");
    let refs = git_output(source_git().args([
        "for-each-ref",
        "--format=%(objectname) %(refname) %(symref)",
        &namespace,
    ]))
    .await?;
    let mut packed = Vec::new();
    for line in refs
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let mut fields = line.splitn(3, |byte| *byte == b' ');
        let oid = fields.next().unwrap_or_default();
        let name = fields.next().unwrap_or_default();
        let symbol = fields.next().context("missing Git ref type")?;
        if !symbol.is_empty() || !name.starts_with(namespace.as_bytes()) {
            continue;
        }
        ensure!(
            oid.len() == oid_length && oid.iter().all(u8::is_ascii_hexdigit),
            "invalid Git object ID"
        );
        packed.extend_from_slice(oid);
        packed.push(b' ');
        packed.extend_from_slice(name);
        packed.push(b'\n');
    }
    fs::write(dir.path().join("packed-refs"), packed)?;
    Ok((dir, objects))
}

fn receive_destination(
    repo: &config::Repo,
    git: &Path,
    peer: &str,
    mode: ExpectedMode,
) -> Result<(PushMode, PathBuf)> {
    match (mode, repo.permission(peer)) {
        (ExpectedMode::Inbox, Some(config::Permission::Push)) => {
            let prefix = repo.verify_inbox(git, peer)?.to_owned();
            Ok((PushMode::Inbox { prefix }, repo.verified_git_dir()?))
        }
        (ExpectedMode::Direct, Some(config::Permission::Write)) => {
            Ok((PushMode::Direct, repo.verified_write_git_dir(git)?))
        }
        _ => bail!("{DENIED}"),
    }
}

pub fn authorize_hook(context: &HookContext) -> Result<()> {
    let config = config::load()?;
    let repo = config.repos.get(&context.repository).context(DENIED)?;
    ensure!(
        repo.registration_id() == Some(&context.registration),
        "{DENIED}"
    );
    let expected = match context.mode {
        PushMode::Inbox { .. } => ExpectedMode::Inbox,
        PushMode::Direct => ExpectedMode::Direct,
    };
    let (mode, git_dir) = receive_destination(repo, &trusted_git()?, &context.peer, expected)?;
    ensure!(
        mode == context.mode && git_dir == context.git_dir,
        "{DENIED}"
    );
    Ok(())
}

async fn handle_push(
    mut send: iroh::endpoint::SendStream,
    recv: iroh::endpoint::RecvStream,
    context: HookContext,
    reply: Reply,
) -> Result<()> {
    let bridge_mode = match context.mode {
        PushMode::Inbox { .. } => BridgeMode::ReceiveInbox,
        PushMode::Direct => BridgeMode::ReceiveDirect,
    };
    let receive = match tokio::task::spawn_blocking(move || ReceivePack::prepare(context)).await? {
        Ok(receive) => receive,
        Err(_) => {
            return finish_reply(send, Reply::Failed(PUSH_UNAVAILABLE.into())).await;
        }
    };
    let mut child = match receive.command().spawn() {
        Ok(child) => child,
        Err(_) => {
            return finish_reply(send, Reply::Failed(PUSH_UNAVAILABLE.into())).await;
        }
    };
    let stdin = child.stdin.take().context("missing Git stdin")?;
    let stdout = child.stdout.take().context("missing Git stdout")?;
    write_frame(&mut send, &reply).await?;
    let transferred = timeout(
        Duration::from_secs(300),
        bridge(stdin, recv, &mut send, stdout, bridge_mode),
    )
    .await;
    let waited = timeout(HEADER_TIMEOUT, child.wait()).await;
    transferred??;
    ensure!(waited??.success(), "Git receive-pack failed");
    let _ = timeout(HEADER_TIMEOUT, send.stopped()).await;
    Ok(())
}

struct RemoveFile(PathBuf);

impl Drop for RemoveFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub async fn serve() -> Result<()> {
    // Creating the identity initializes the private data directory.
    config::secret()?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(config::data_dir()?.join("serve.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock)
        .context(Diagnostic::new("another git peer service is already running")
            .hint("Check `git peer status`. Stop a foreground listener before installing a login service."))?;

    let config = config::load()?;
    let git = Arc::new(trusted_git()?);
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let activity = Activity::start();
    let endpoint = bind(Some(activity.clone())).await?;
    let _test_registration = if let Some(dir) = loopback_directory() {
        let path = dir.join(endpoint.id().to_string());
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        let addr = EndpointAddr::from_parts(
            endpoint.id(),
            endpoint
                .bound_sockets()
                .into_iter()
                .map(iroh::TransportAddr::Ip),
        );
        serde_json::to_writer(file.as_file_mut(), &addr)?;
        file.persist(&path)
            .context("could not publish loopback test address")?;
        Some(RemoveFile(path))
    } else {
        None
    };

    let path = socket_path()?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(&path)?,
        Ok(_) => bail!("local control path already exists and is not a socket"),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let socket = UnixListener::bind(&path)
        .with_context(|| format!("could not bind local control socket {}", path.display()))?;
    let _socket_cleanup = RemoveFile(path.clone());
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;

    println!("ready {} {}", endpoint.id(), config.repos.len());
    let handshakes = Arc::new(Semaphore::new(MAX_HANDSHAKES));
    let transfers = Arc::new(Semaphore::new(MAX_TRANSFERS));
    let keys = Arc::new(PeerLimits::default());
    let local_headers = Arc::new(Semaphore::new(MAX_LOCAL_HEADERS));
    let local_forwards = Arc::new(Semaphore::new(MAX_LOCAL_FORWARDS));
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            Some(incoming) = endpoint.accept() => {
                let Ok(header) = handshakes.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                let (git, keys, transfers) = (git.clone(), keys.clone(), transfers.clone());
                requests.spawn(async move {
                    let Ok(Ok(connection)) = timeout(HEADER_TIMEOUT, incoming).await else {
                        return;
                    };
                    let result = handle_peer(connection, header, &keys, &transfers, &git).await;
                    if let Err(err) = result {
                        eprintln!("git peer request: {err:#}");
                    }
                });
            }
            local = socket.accept() => {
                let (socket, _) = local?;
                let Ok(header) = local_headers.clone().try_acquire_owned() else {
                    continue;
                };
                let endpoint = endpoint.clone();
                let forwards = local_forwards.clone();
                requests.spawn(async move {
                    if let Err(err) = handle_local(endpoint, socket, header, &forwards).await {
                        eprintln!("git peer local request: {err:#}");
                    }
                });
            }
            _ = requests.join_next(), if !requests.is_empty() => {}
        }
    }
    drop(socket);
    endpoint.close().await;
    requests.shutdown().await;
    activity.finish().await;
    Ok(())
}

pub async fn helper(remote: &str, url: &str) -> Result<()> {
    #[cfg(feature = "web-ui")]
    if let Some(expected) = std::env::var_os(crate::webgit::EXACT_REMOTE) {
        ensure!(
            expected == url,
            "the remote URL changed during the Git operation"
        );
    }
    let (url, inbox) = url
        .strip_suffix("?inbox=1")
        .map_or((url, false), |url| (url, true));
    let link = Link::parse(url)?;
    let repo = link.repo.clone().context(Diagnostic::new("remote URL must name a repository")
        .hint("Save the identity with `git peer add '<link>' --as teammate`, then list shared repositories with `git peer repos teammate`."))?;
    let mut line = String::new();
    let request = loop {
        line.clear();
        if io::stdin().read_line(&mut line)? == 0 {
            return Ok(());
        }
        match line.trim_end() {
            "capabilities" => {
                let mut stdout = io::stdout().lock();
                writeln!(stdout, "connect\n")?;
                stdout.flush()?;
            }
            "connect git-upload-pack" if inbox => break Request::Inbox { repo },
            "connect git-upload-pack" => break Request::Fetch { repo },
            "connect git-receive-pack" if !inbox => {
                let expected = push_client::expected(remote, &link)?;
                #[cfg(feature = "web-ui")]
                if let Some(mode) = std::env::var_os(crate::webgit::EXPECTED_PUSH_MODE) {
                    ensure!(
                        mode == crate::webgit::push_mode_name(expected),
                        "the confirmed push destination changed; refresh the repository"
                    );
                }
                break Request::NegotiatePush { repo, expected };
            }
            "connect git-receive-pack" => bail!("the inbox URL is read-only"),
            command if command.starts_with("option ") => {
                let mut stdout = io::stdout().lock();
                writeln!(stdout, "unsupported")?;
                stdout.flush()?;
            }
            "" => return Ok(()),
            _ => bail!("unsupported Git remote helper command"),
        }
    };

    let push_expected = match request {
        Request::NegotiatePush { expected, .. } => Some(expected),
        _ => None,
    };
    let key = link.key.parse()?;
    let mut tunnel = connect(key, request).await?;
    let reply = peer_reply(&mut tunnel, key, push_expected.is_some()).await?;
    match (push_expected, reply) {
        (None, Reply::Ready) => {}
        (Some(expected), Reply::PushReady { mode }) => {
            if expected.is_some_and(|expected| expected != mode) {
                return Err(DialFailure::ModeMismatch.diagnostic(key, true).into());
            }
            push_client::confirm(remote, &link, mode)?;
        }
        _ => bail!("invalid Git service response"),
    }
    {
        let mut stdout = io::stdout().lock();
        writeln!(stdout)?;
        stdout.flush()?;
    }

    // Git keeps its input pipe open until its transport is done. A detached
    // reader avoids holding the Tokio runtime open when Git is waiting on EOF.
    let (input, mut chunks) = tokio::sync::mpsc::channel(4);
    std::thread::Builder::new()
        .name("git-stdin".into())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            loop {
                let mut buffer = vec![0; 32 * 1024];
                match stdin.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(len) => {
                        buffer.truncate(len);
                        if input.blocking_send(Ok(buffer)).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => {
                        let _ = input.blocking_send(Err(err));
                        break;
                    }
                }
            }
        })?;

    let forward = async {
        while let Some(chunk) = chunks.recv().await {
            tunnel.send.write_all(&chunk?).await?;
        }
        tunnel.send.shutdown().await
    };
    let response = async {
        let mut stdout = tokio::io::stdout();
        let mut buffer = vec![0; 32 * 1024];
        loop {
            let len = tunnel.recv.read(&mut buffer).await?;
            if len == 0 {
                break;
            }
            stdout.write_all(&buffer[..len]).await?;
            stdout.flush().await?;
        }
        io::Result::Ok(())
    };
    let result = {
        tokio::pin!(forward, response);
        tokio::select! {
            input = &mut forward => {
                input?;
                response.await
            }
            output = &mut response => output,
        }
    };
    if let Some(endpoint) = &tunnel.endpoint {
        endpoint.close().await;
    }
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_request_budget_is_independent_and_reusable() {
        let limits = PeerLimits::default();
        let alice = iroh::SecretKey::generate().public();
        let bob = iroh::SecretKey::generate().public();
        let permits: Vec<_> = (0..MAX_REQUESTS_PER_PEER)
            .map(|_| limits.try_acquire(alice).unwrap())
            .collect();
        assert!(limits.try_acquire(alice).is_none());
        assert!(limits.try_acquire(bob).is_some());
        drop(permits);
        assert!(limits.try_acquire(alice).is_some());
    }
}
