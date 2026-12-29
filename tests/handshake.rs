use std::{process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use iroh::{
    Endpoint, EndpointAddr,
    endpoint::{ConnectError, ConnectingError, ConnectionError, presets},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::timeout,
};

#[tokio::test]
async fn rejects_ungranted_peer_before_opening_a_stream() -> Result<()> {
    let scratch = tempfile::Builder::new()
        .prefix("git-peer-handshake.")
        .tempdir_in("/tmp")?;
    let network = scratch.path().join("network");
    std::fs::create_dir(&network)?;
    let mut server = Command::new(env!("CARGO_BIN_EXE_git-peer"))
        .arg("serve")
        .env("XDG_CONFIG_HOME", scratch.path().join("config"))
        .env("XDG_DATA_HOME", scratch.path().join("data"))
        .env("GIT_PEER_TEST_DIR", &network)
        .env_remove("GIT_PEER_GIT")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    let mut output = BufReader::new(server.stdout.take().context("missing server stdout")?).lines();
    let ready = timeout(Duration::from_secs(10), output.next_line())
        .await
        .context("listener did not become ready")??
        .context("listener exited before becoming ready")?;
    let key = ready
        .strip_prefix("ready ")
        .and_then(|line| line.split_once(' '))
        .map(|(key, _)| key)
        .context("missing listener key")?;
    let address: EndpointAddr = serde_json::from_slice(&std::fs::read(network.join(key))?)?;

    let client = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")?
        .bind()
        .await?;
    // The client opens no streams. A stream-level denial cannot satisfy this check.
    let reason = timeout(Duration::from_secs(3), async {
        match client.connect(address, b"git-peer/1").await {
            Ok(connection) => Ok(connection.closed().await),
            Err(
                ConnectError::Connecting {
                    source: ConnectingError::ConnectionError { source, .. },
                    ..
                }
                | ConnectError::Connection { source, .. },
            ) => Ok(source),
            Err(error) => Err(error),
        }
    })
    .await
    .context("listener did not reject the ungranted peer during the handshake")??;
    ensure!(
        matches!(reason, ConnectionError::ApplicationClosed(ref close)
            if close.error_code == 1u32.into()
                && close.reason == b"repository unavailable or access denied"[..]),
        "unexpected connection close: {reason:?}"
    );

    client.close().await;
    server.kill().await?;
    Ok(())
}
