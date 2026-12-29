use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{AfterHandshakeOutcome, ConnectingError, Connection, EndpointHooks, Side, presets},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    process::Command,
    signal::unix::{SignalKind, signal},
    sync::Semaphore,
    task::JoinSet,
    time::timeout,
};

use crate::{Link, config};

const ALPN: &[u8] = b"git-peer/1";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PEER_REQUESTS: usize = 64;
const REQUEST_LIMIT: usize = 8192;
const RESPONSE_LIMIT: usize = 8 * 1024 * 1024;
const DENIED: &str = "repository unavailable or access denied";

#[derive(Debug)]
struct InboundAuthorization;

impl EndpointHooks for InboundAuthorization {
    async fn after_handshake<'a>(&'a self, connection: &'a Connection) -> AfterHandshakeOutcome {
        if connection.side() == Side::Client {
            return AfterHandshakeOutcome::Accept;
        }

        let key = connection.remote_id().to_string();
        if config::load()
            .is_ok_and(|config| config.repos.values().any(|repo| repo.read.contains(&key)))
        {
            AfterHandshakeOutcome::Accept
        } else {
            AfterHandshakeOutcome::Reject {
                error_code: 1u32.into(),
                reason: DENIED.as_bytes().to_vec(),
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Request {
    Repos,
    Fetch { repo: String },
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

async fn bind(serving: bool) -> Result<Endpoint> {
    use iroh::address_lookup::{DnsAddressLookup, PkarrResolver};

    let mut builder = Endpoint::builder(presets::N0);
    if loopback_directory().is_some() {
        builder = builder
            .clear_address_lookup()
            .clear_relay_transports()
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")?;
    } else if !serving {
        // Only listeners publish addresses. A temporary client must not replace
        // the listening address associated with the same persistent identity.
        builder = builder
            .clear_address_lookup()
            .address_lookup(PkarrResolver::n0_dns())
            .address_lookup(DnsAddressLookup::n0_dns());
    }
    builder = builder.secret_key(config::secret()?);
    if serving {
        builder = builder
            .alpns(vec![ALPN.to_vec()])
            .hooks(InboundAuthorization);
    }
    Ok(builder.bind().await?)
}

async fn dial(
    endpoint: &Endpoint,
    key: EndpointId,
    request: &Request,
) -> Result<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)> {
    let addr = if let Some(dir) = loopback_directory() {
        let path = dir.join(key.to_string());
        let addr: EndpointAddr = serde_json::from_slice(
            &fs::read(path).context("peer is unavailable on the test network")?,
        )?;
        ensure!(
            addr.id == key,
            "test network address does not match peer key"
        );
        addr
    } else {
        EndpointAddr::new(key)
    };

    timeout(CONNECT_TIMEOUT, async {
        let connection = endpoint.connect(addr, ALPN).await?;
        let (mut send, recv) = connection.open_bi().await?;
        write_frame(&mut send, request).await?;
        Ok((send, recv))
    })
    .await
    .context("timed out connecting to peer")?
}

async fn connect(key: EndpointId, request: Request) -> Result<Tunnel> {
    config::ensure_data_dir()?;
    match UnixStream::connect(socket_path()?).await {
        Ok(mut socket) => {
            write_frame(&mut socket, &LocalRequest::Forward { key, request }).await?;
            let (recv, send) = socket.into_split();
            return Ok(Tunnel {
                recv: Box::new(recv),
                send: Box::new(send),
                endpoint: None,
            });
        }
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) => {}
        Err(err) => return Err(err).context("could not connect to local git peer service"),
    }

    let endpoint = bind(false).await?;
    let (send, recv) = dial(&endpoint, key, &request).await?;
    Ok(Tunnel {
        recv: Box::new(recv),
        send: Box::new(send),
        endpoint: Some(endpoint),
    })
}

pub async fn readiness() -> Result<Readiness> {
    timeout(HEADER_TIMEOUT, async {
        let mut socket = UnixStream::connect(socket_path()?).await?;
        write_frame(&mut socket, &LocalRequest::Status).await?;
        match read_frame(&mut socket, RESPONSE_LIMIT).await? {
            Reply::Status { key, repositories } => Ok(Readiness::Ready { key, repositories }),
            Reply::Failed(message) => Ok(Readiness::ConfigurationError(message)),
            _ => bail!("invalid local service response"),
        }
    })
    .await
    .context("timed out waiting for local git peer service")?
}

pub async fn repos(key: &str) -> Result<Vec<String>> {
    let mut tunnel = connect(key.parse()?, Request::Repos).await?;
    tunnel.send.shutdown().await?;
    let reply: Result<Reply> = timeout(
        CONNECT_TIMEOUT,
        read_frame(&mut tunnel.recv, RESPONSE_LIMIT),
    )
    .await
    .context("timed out waiting for repositories")?;
    if let Some(endpoint) = &tunnel.endpoint {
        endpoint.close().await;
    }
    match reply? {
        Reply::Repos(names) => Ok(names),
        Reply::Failed(message) => bail!("{message}"),
        _ => bail!("invalid repository discovery response"),
    }
}

async fn bridge(
    mut upload_in: impl AsyncWrite + Unpin,
    mut from_client: impl AsyncRead + Unpin,
    mut to_client: impl AsyncWrite + Unpin,
    mut upload_out: impl AsyncRead + Unpin,
) -> Result<()> {
    let input = async {
        tokio::io::copy(&mut from_client, &mut upload_in).await?;
        upload_in.shutdown().await?;
        // Closing the child stdin, even if shutdown is a no-op for this handle,
        // lets upload-pack finish on a short or disconnected request.
        drop(upload_in);
        io::Result::Ok(())
    };
    let output = async {
        tokio::io::copy(&mut upload_out, &mut to_client).await?;
        to_client.shutdown().await?;
        io::Result::Ok(())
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

async fn handle_local(endpoint: Endpoint, mut socket: UnixStream) -> Result<()> {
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
                Err(err) => Reply::Failed(format!("configuration error: {err:#}")),
            };
            write_frame(&mut socket, &reply).await
        }
        LocalRequest::Forward { key, request } => match dial(&endpoint, key, &request).await {
            Ok((send, recv)) => {
                let (local_recv, local_send) = socket.into_split();
                bridge(send, local_recv, local_send, recv).await
            }
            Err(err) => {
                write_frame(
                    &mut socket,
                    &Reply::Failed(format!("could not reach peer: {err:#}")),
                )
                .await
            }
        },
    }
}

async fn handle_peer(connection: Connection) -> Result<()> {
    let key = connection.remote_id().to_string();
    let (mut send, mut recv) = timeout(HEADER_TIMEOUT, connection.accept_bi()).await??;
    let request: Request = timeout(HEADER_TIMEOUT, read_frame(&mut recv, REQUEST_LIMIT)).await??;
    let config = match config::load() {
        Ok(config) => config,
        Err(_) => {
            write_frame(&mut send, &Reply::Failed(DENIED.into())).await?;
            send.finish()?;
            let _ = timeout(HEADER_TIMEOUT, send.stopped()).await;
            return Ok(());
        }
    };

    match request {
        Request::Repos => {
            let names = config
                .repos
                .into_iter()
                .filter_map(|(name, repo)| repo.read.contains(&key).then_some(name))
                .collect();
            write_frame(&mut send, &Reply::Repos(names)).await?;
            send.finish()?;
            let _ = timeout(HEADER_TIMEOUT, send.stopped()).await;
        }
        Request::Fetch { repo } => {
            let grant = config
                .repos
                .get(&repo)
                .filter(|repo| repo.read.contains(&key));
            let Some(grant) = grant else {
                write_frame(&mut send, &Reply::Failed(DENIED.into())).await?;
                send.finish()?;
                let _ = timeout(HEADER_TIMEOUT, send.stopped()).await;
                return Ok(());
            };
            let git_entry = grant.path.join(".git");
            let git_dir = if git_entry.exists() {
                &git_entry
            } else {
                &grant.path
            };
            let mut command = Command::new("git");
            command
                .arg("upload-pack")
                .arg("--strict")
                .arg("--timeout=300")
                .arg("--")
                .arg(git_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            for (name, _) in std::env::vars_os() {
                if name.to_string_lossy().starts_with("GIT_") {
                    command.env_remove(name);
                }
            }
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(_) => {
                    write_frame(
                        &mut send,
                        &Reply::Failed("could not start Git upload-pack".into()),
                    )
                    .await?;
                    send.finish()?;
                    let _ = timeout(HEADER_TIMEOUT, send.stopped()).await;
                    return Ok(());
                }
            };
            let stdin = child.stdin.take().context("missing Git stdin")?;
            let stdout = child.stdout.take().context("missing Git stdout")?;
            write_frame(&mut send, &Reply::Ready).await?;
            bridge(stdin, recv, &mut send, stdout).await?;
            let _ = timeout(HEADER_TIMEOUT, send.stopped()).await;
            ensure!(child.wait().await?.success(), "Git upload-pack failed");
        }
    }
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
        .context("another git peer service is already running")?;

    let config = config::load()?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let endpoint = bind(true).await?;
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
    let peer_slots = Arc::new(Semaphore::new(MAX_PEER_REQUESTS));
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            Some(incoming) = endpoint.accept() => {
                let Ok(permit) = peer_slots.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                requests.spawn(async move {
                    let _permit = permit;
                    let result = async {
                        let connection = match timeout(HEADER_TIMEOUT, async { incoming.await }).await? {
                            Ok(connection) => connection,
                            Err(ConnectingError::LocallyRejected { .. }) => return Ok(()),
                            Err(err) => return Err(err.into()),
                        };
                        handle_peer(connection).await
                    }.await;
                    if let Err(err) = result {
                        eprintln!("git peer request: {err:#}");
                    }
                });
            }
            local = socket.accept() => {
                let (socket, _) = local?;
                let endpoint = endpoint.clone();
                requests.spawn(async move {
                    if let Err(err) = handle_local(endpoint, socket).await {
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
    Ok(())
}

pub async fn helper(url: &str) -> Result<()> {
    let link = Link::parse(url)?;
    let repo = link.repo.context("remote URL must name a repository")?;
    let mut line = String::new();
    loop {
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
            "connect git-upload-pack" => break,
            "connect git-receive-pack" => bail!("git peer remotes are read-only"),
            command if command.starts_with("option ") => {
                let mut stdout = io::stdout().lock();
                writeln!(stdout, "unsupported")?;
                stdout.flush()?;
            }
            "" => return Ok(()),
            _ => bail!("unsupported Git remote helper command"),
        }
    }

    let mut tunnel = connect(link.key.parse()?, Request::Fetch { repo }).await?;
    match timeout(
        CONNECT_TIMEOUT + HEADER_TIMEOUT,
        read_frame(&mut tunnel.recv, RESPONSE_LIMIT),
    )
    .await
    .context("timed out waiting for upload-pack")??
    {
        Reply::Ready => {}
        Reply::Failed(message) => bail!("{message}"),
        _ => bail!("invalid upload-pack response"),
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
