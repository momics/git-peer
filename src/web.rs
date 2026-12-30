use std::convert::Infallible;
use std::fmt::{self, Write as _};
use std::io::{self, Write as _};
use std::net::Ipv4Addr;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout};

const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(125);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(140);
const MAX_CONNECTIONS: usize = 32;
const MAX_REQUEST: usize = 64 * 1024;
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
    base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

type Reply = Response<Full<Bytes>>;

struct Session {
    bootstrap: Option<String>,
    bootstrap_deadline: Instant,
    token: String,
    last_active: Instant,
}

impl Session {
    fn new(secret: String, now: Instant) -> Self {
        Self {
            bootstrap: Some(secret),
            bootstrap_deadline: now + BOOTSTRAP_TIMEOUT,
            token: random_secret(),
            last_active: now,
        }
    }

    fn exchange(&mut self, secret: &str, now: Instant) -> Option<String> {
        if now >= self.bootstrap_deadline
            || !self
                .bootstrap
                .as_ref()
                .is_some_and(|expected| secret_matches(expected.as_bytes(), secret.as_bytes()))
        {
            return None;
        }
        self.bootstrap = None;
        self.last_active = now;
        Some(self.token.clone())
    }

    fn authenticate(&mut self, token: &[u8], now: Instant) -> bool {
        if self.bootstrap.is_some()
            || now >= self.idle_deadline()
            || !secret_matches(self.token.as_bytes(), token)
        {
            return false;
        }
        self.last_active = now;
        true
    }

    fn idle_deadline(&self) -> Instant {
        self.last_active + IDLE_TIMEOUT
    }
}

struct Server {
    host: String,
    origin: String,
    session: Mutex<Session>,
    active: Notify,
    operation: AsyncMutex<()>,
}

impl Server {
    fn touch(&self, token: &[u8]) -> bool {
        let authorized = self
            .session
            .lock()
            .unwrap()
            .authenticate(token, Instant::now());
        if authorized {
            self.active.notify_one();
        }
        authorized
    }

    async fn handle(&self, request: Request<Incoming>) -> Result<Reply, Infallible> {
        Ok(self.route(request).await)
    }

    async fn route(&self, request: Request<Incoming>) -> Reply {
        if request.uri().authority().is_some()
            || !header_matches(request.headers(), header::HOST, &self.host)
        {
            return failure(StatusCode::FORBIDDEN, "unexpected host");
        }

        let origin_required =
            request.method() == Method::POST || request.headers().contains_key(header::ORIGIN);
        if origin_required && !header_matches(request.headers(), header::ORIGIN, &self.origin) {
            return failure(StatusCode::FORBIDDEN, "unexpected origin");
        }
        if request.uri().query().is_some() {
            return failure(StatusCode::BAD_REQUEST, "unexpected query parameters");
        }

        let path = request.uri().path();
        match (request.method(), path) {
            (&Method::GET, "/") => asset(
                "text/html; charset=utf-8",
                include_str!("../web/index.html"),
            ),
            (&Method::GET, "/style.css") => {
                asset("text/css; charset=utf-8", include_str!("../web/style.css"))
            }
            (&Method::GET, "/app.js") => asset(
                "text/javascript; charset=utf-8",
                include_str!("../web/app.js"),
            ),
            (&Method::GET, "/PHOSPHOR-LICENSE") => asset(
                "text/plain; charset=utf-8",
                include_str!("../web/PHOSPHOR-LICENSE"),
            ),
            (&Method::POST, "/bootstrap" | "/api") => {
                let bootstrap = path == "/bootstrap";
                if !header_matches(request.headers(), header::CONTENT_TYPE, "application/json") {
                    return failure(StatusCode::UNSUPPORTED_MEDIA_TYPE, "send application/json");
                }
                if !bootstrap {
                    let authorized = single_header(request.headers(), header::AUTHORIZATION)
                        .and_then(|value| value.as_bytes().strip_prefix(b"Bearer "))
                        .is_some_and(|token| self.touch(token));
                    if !authorized {
                        return failure(
                            StatusCode::UNAUTHORIZED,
                            "open a new local session from git peer ui",
                        );
                    }
                }
                match timeout(
                    REQUEST_TIMEOUT,
                    Limited::new(request.into_body(), MAX_REQUEST).collect(),
                )
                .await
                {
                    Ok(Ok(body)) if bootstrap => self.bootstrap(&body.to_bytes()),
                    Ok(Ok(body)) => self.api(&body.to_bytes()).await,
                    Ok(Err(error)) if error.is::<LengthLimitError>() => {
                        failure(StatusCode::PAYLOAD_TOO_LARGE, "request is too large")
                    }
                    Ok(Err(_)) => failure(StatusCode::BAD_REQUEST, "could not read request"),
                    Err(_) => failure(StatusCode::REQUEST_TIMEOUT, "request body timed out"),
                }
            }
            (_, "/" | "/style.css" | "/app.js" | "/PHOSPHOR-LICENSE" | "/bootstrap" | "/api") => {
                let mut reply =
                    failure(StatusCode::METHOD_NOT_ALLOWED, "unsupported request method");
                let allow = if matches!(path, "/bootstrap" | "/api") {
                    "POST"
                } else {
                    "GET"
                };
                reply
                    .headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static(allow));
                reply
            }
            _ => failure(StatusCode::NOT_FOUND, "no such route"),
        }
    }

    fn bootstrap(&self, body: &[u8]) -> Reply {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Bootstrap {
            secret: String,
        }

        let Ok(input) = serde_json::from_slice::<Bootstrap>(body) else {
            return failure(StatusCode::BAD_REQUEST, "invalid bootstrap request");
        };
        let token = self
            .session
            .lock()
            .unwrap()
            .exchange(&input.secret, Instant::now());
        let Some(token) = token else {
            return failure(
                StatusCode::UNAUTHORIZED,
                "open a new local session from git peer ui",
            );
        };
        self.active.notify_one();
        json_reply(StatusCode::OK, json!({"token": token}))
    }

    async fn api(&self, body: &[u8]) -> Reply {
        let Ok(input) = serde_json::from_slice::<Value>(body) else {
            return failure(StatusCode::BAD_REQUEST, "invalid JSON request");
        };
        // Serialize dispatch so repository and service mutations cannot overlap in this session.
        // This also bounds discovery to one request without maintaining a second op registry.
        let Ok(_operation) = timeout(REQUEST_TIMEOUT, self.operation.lock()).await else {
            return failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "another operation is running; try again",
            );
        };
        match timeout(OPERATION_TIMEOUT, crate::webops::dispatch(input)).await {
            Ok(Ok(value)) => json_reply(StatusCode::OK, value),
            Ok(Err(error)) => operation_error(error),
            Err(_) => failure(
                StatusCode::GATEWAY_TIMEOUT,
                "operation timed out; refresh to check the current state",
            ),
        }
    }
}

fn single_header(headers: &HeaderMap, name: HeaderName) -> Option<&HeaderValue> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn header_matches(headers: &HeaderMap, name: HeaderName, expected: &str) -> bool {
    single_header(headers, name).is_some_and(|value| value.as_bytes() == expected.as_bytes())
}

fn secret_matches(expected: &[u8], supplied: &[u8]) -> bool {
    expected.len() == supplied.len()
        && std::hint::black_box(
            expected
                .iter()
                .zip(supplied)
                .fold(0, |diff, (a, b)| diff | (a ^ b)),
        ) == 0
}

fn random_secret() -> String {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes);
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(encoded, "{byte:02x}").unwrap();
    }
    encoded
}

fn reply(status: StatusCode, content_type: &'static str, body: Bytes) -> Reply {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_SECURITY_POLICY, CSP)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::X_FRAME_OPTIONS, "DENY")
        .header("cross-origin-resource-policy", "same-origin")
        .body(Full::new(body))
        .unwrap()
}

fn asset(content_type: &'static str, text: &'static str) -> Reply {
    reply(
        StatusCode::OK,
        content_type,
        Bytes::from_static(text.as_bytes()),
    )
}

fn json_reply(status: StatusCode, value: Value) -> Reply {
    reply(status, "application/json", Bytes::from(value.to_string()))
}

fn failure(status: StatusCode, error: &str) -> Reply {
    json_reply(status, json!({"error": error}))
}

/// A browser-facing message assembled from trusted text by a UI operation.
#[derive(Debug)]
pub(crate) struct PublicError(pub String);

impl fmt::Display for PublicError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for PublicError {}

fn operation_error(error: anyhow::Error) -> Reply {
    if let Some(error) = error.downcast_ref::<PublicError>() {
        return failure(StatusCode::UNPROCESSABLE_ENTITY, &error.0);
    }
    let message = error.to_string();
    if error.is::<crate::Diagnostic>() {
        let public = if message == "repository unavailable or access denied" {
            Some((
                StatusCode::FORBIDDEN,
                "the peer did not grant access or the repository is unavailable",
            ))
        } else if message == "peer is busy; try again" {
            Some((
                StatusCode::SERVICE_UNAVAILABLE,
                "the peer is busy; try again",
            ))
        } else if message.starts_with("timed out connecting to peer ") {
            Some((
                StatusCode::GATEWAY_TIMEOUT,
                "the peer did not respond in time",
            ))
        } else if message.starts_with("could not reach peer ") {
            Some((
                StatusCode::SERVICE_UNAVAILABLE,
                "the peer is unreachable; check that sharing is running on their machine",
            ))
        } else if message.starts_with("unknown peer ") {
            Some((StatusCode::BAD_REQUEST, "choose a saved peer"))
        } else if message.starts_with("peer label ") && message.contains(" already refers to ") {
            Some((
                StatusCode::CONFLICT,
                "that label belongs to a different peer; choose another label",
            ))
        } else if message.starts_with("Git remote ")
            && (message.contains(" has a different ")
                || message.ends_with(" conflicts with a reserved inbox"))
        {
            Some((
                StatusCode::CONFLICT,
                "that remote name is already in use; choose another name",
            ))
        } else if message.starts_with("invalid name: ") {
            Some((
                StatusCode::BAD_REQUEST,
                "use a name of 1 to 100 letters, digits, hyphens, underscores or periods, starting with a letter or digit",
            ))
        } else {
            None
        };
        if let Some((status, message)) = public {
            return failure(status, message);
        }
    }
    // Shared commands can carry TOML parse excerpts or third-party process output in their errors.
    // Only expose explicitly known messages, and never serialize an error chain.
    let (status, public_message) = match message.as_str() {
        "the local configuration changed; refresh and confirm the current state"
        | "the reviewed repository path changed; review its current target"
        | "the staged files changed; refresh the repository before continuing"
        | "the confirmed push destination changed; refresh the repository" => {
            (StatusCode::CONFLICT, message.as_str())
        }
        "choose a UI operation"
        | "invalid UI operation or arguments"
        | "invalid Git operation"
        | "enter a peer identity link, full key, or saved label"
        | "confirm the displayed full public key"
        | "no such registered repository"
        | "unknown registered repository"
        | "pin the repository before granting access"
        | "give the peer a local label"
        | "choose an existing Git checkout"
        | "use a share link for a peer repository"
        | "choose a destination directory that does not exist"
        | "this operation requires a working tree"
        | "HEAD changed; refresh the repository"
        | "the selected file is no longer in the change list"
        | "the current branch has no tracking branch on that remote"
        | "create a commit before pushing"
        | "confirm direct writes using a saved peer or explicit identity link"
        | "confirm the login startup change"
        | "choose bash, zsh or fish" => (StatusCode::BAD_REQUEST, message.as_str()),
        "the peer did not respond in time"
        | "cloning the peer repository timed out"
        | "Git did not finish in time" => (StatusCode::GATEWAY_TIMEOUT, message.as_str()),
        "the service did not complete the requested operation; check git peer status or doctor"
        | "a foreground listener is still running; stop it in its terminal"
        | "Git could not clone the peer repository"
        | "Git could not add the remote; check its current configuration" => {
            (StatusCode::UNPROCESSABLE_ENTITY, message.as_str())
        }
        _ => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "the operation failed; check the current state or run git peer doctor",
        ),
    };
    failure(status, public_message)
}

fn print_launch_url(url: &str) -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(output, "{url}")?;
    output.flush()
}

async fn open_browser(url: &str) -> bool {
    let opener = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    let mut command = tokio::process::Command::new(opener);
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match timeout(Duration::from_secs(8), command.status()).await {
        Ok(result) => result.is_ok_and(|status| status.success()),
        Err(_) => true, // Some launchers wait for the browser to exit.
    }
}

pub async fn run(no_open: bool) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .context("listen for the local browser")?;
    let host = listener.local_addr()?.to_string();
    let origin = format!("http://{host}");
    let secret = random_secret();
    let url = format!("{origin}/#{secret}");
    let server = Arc::new(Server {
        host,
        origin,
        session: Mutex::new(Session::new(secret, Instant::now())),
        active: Notify::new(),
        operation: AsyncMutex::new(()),
    });
    let browser = async {
        if no_open || !open_browser(&url).await {
            print_launch_url(&url).context("print the one-time browser link")?;
        }
        std::future::pending::<Result<()>>().await
    };
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(browser, shutdown);

    let mut connections = JoinSet::new();
    loop {
        let deadline = server.session.lock().unwrap().idle_deadline();
        tokio::select! {
            biased;
            result = &mut shutdown => return result.context("listen for Ctrl-C"),
            result = &mut browser => return result,
            () = server.active.notified() => continue,
            () = sleep_until(deadline) => {
                if server.session.lock().unwrap().idle_deadline() <= Instant::now() {
                    return Ok(());
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {},
            incoming = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let (stream, _) = incoming.context("accept a local browser connection")?;
                let server = Arc::clone(&server);
                connections.spawn(async move {
                    let service = service_fn(|request| server.handle(request));
                    let mut http = http1::Builder::new();
                    http.timer(TokioTimer::new())
                        .header_read_timeout(REQUEST_TIMEOUT)
                        .max_headers(32)
                        .max_buf_size(16 * 1024)
                        .keep_alive(false);
                    let _ = timeout(CONNECTION_TIMEOUT, http.serve_connection(TokioIo::new(stream), service)).await;
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use clap::CommandFactory;

    use super::*;

    #[test]
    fn browser_coverage_matches_the_cli() {
        fn callable_commands(command: &clap::Command, prefix: &str, names: &mut BTreeSet<String>) {
            for subcommand in command
                .get_subcommands()
                .filter(|command| command.get_name() != "help")
            {
                let name = if prefix.is_empty() {
                    subcommand.get_name().to_owned()
                } else {
                    format!("{prefix} {}", subcommand.get_name())
                };
                if !subcommand.is_subcommand_required_set() {
                    names.insert(name.clone());
                }
                callable_commands(subcommand, &name, names);
            }
        }

        let guide = include_str!("../docs/web-ui.md");
        let (_, coverage) = guide
            .split_once("## Command coverage\n")
            .expect("command coverage heading");
        let documented = coverage
            .lines()
            .take_while(|line| !line.starts_with("## "))
            .filter_map(|line| {
                line.strip_prefix("| `")
                    .and_then(|line| line.split_once("` |"))
            })
            .map(|(command, _)| command.to_owned())
            .collect::<BTreeSet<_>>();
        let mut cli = crate::cli::Cli::command();
        cli.build();
        let mut actual = BTreeSet::new();
        callable_commands(&cli, "", &mut actual);
        let missing: Vec<_> = actual.difference(&documented).collect();
        let removed: Vec<_> = documented.difference(&actual).collect();
        assert!(
            missing.is_empty() && removed.is_empty(),
            "update docs/web-ui.md command coverage: undocumented commands {missing:?}; obsolete rows {removed:?}"
        );
    }

    #[test]
    fn bootstrap_is_single_use_and_session_expires_after_idle() {
        let now = Instant::now();
        let mut session = Session::new("secret".to_owned(), now);
        let token = session.token.clone();
        assert!(!session.authenticate(token.as_bytes(), now));
        assert!(session.exchange("wrong", now).is_none());
        assert_eq!(session.exchange("secret", now), Some(token.clone()));
        assert!(session.exchange("secret", now).is_none());
        let still_active = now + IDLE_TIMEOUT - Duration::from_secs(1);
        assert!(session.authenticate(token.as_bytes(), still_active));
        assert!(!session.authenticate(b"wrong", still_active));
        assert!(!session.authenticate(token.as_bytes(), still_active + IDLE_TIMEOUT));
    }

    #[test]
    fn expired_bootstrap_and_duplicate_headers_are_rejected() {
        let now = Instant::now();
        let mut session = Session::new("secret".to_owned(), now);
        assert!(
            session
                .exchange("secret", now + BOOTSTRAP_TIMEOUT)
                .is_none()
        );
        let mut headers = HeaderMap::new();
        headers.append(header::HOST, HeaderValue::from_static("127.0.0.1:1234"));
        assert!(header_matches(&headers, header::HOST, "127.0.0.1:1234"));
        headers.append(header::HOST, HeaderValue::from_static("other"));
        assert!(!header_matches(&headers, header::HOST, "127.0.0.1:1234"));
    }

    #[tokio::test]
    async fn unexpected_errors_do_not_include_config_contents() {
        let response = operation_error(anyhow::anyhow!("TOML parse failure: private contents"));
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"error": "the operation failed; check the current state or run git peer doctor"})
        );
    }

    #[tokio::test]
    async fn operation_errors_keep_safe_actionable_messages() {
        let response = operation_error(
            crate::Diagnostic::new("peer label \"alice\" already refers to another key")
                .detail("private details")
                .into(),
        );
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"error": "that label belongs to a different peer; choose another label"})
        );

        let response =
            operation_error(PublicError("Confirm the push mode with the host.".into()).into());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"error": "Confirm the push mode with the host."})
        );
    }
}
