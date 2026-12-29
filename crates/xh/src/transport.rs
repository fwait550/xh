//! One local endpoint per profile. Each RPC uses one authenticated WebSocket
//! connection over loopback HTTP/1.1 Upgrade, and a watch keeps its connection
//! until the subscriber or the service leaves.
use crate::{
    protocol::{Reply, Request},
    tools::shell::Environment,
};
use anyhow::{Context, Result, bail, ensure};
use axum::extract::ws::{Message as ServerWsMessage, WebSocket};
use futures_util::{SinkExt, StreamExt};
use std::{env, fs, io, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    process::Command,
    time::{Instant, sleep, timeout},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Error as WsError, Message as ClientWsMessage, error::ProtocolError},
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
pub(crate) mod endpoint;
pub(crate) use endpoint::Listener;
use endpoint::try_connect;
#[cfg(windows)]
mod windows;

pub(crate) const RPC_TIMEOUT: Duration = Duration::from_secs(10);
// Both submit and withdrawal carry the prepared images. Source bytes never
// cross the socket. Leave room for the envelope, escaped prompt and route.
pub(crate) const IMAGE_FRAME: usize = crate::protocol::MAX_IMAGES
    * crate::raster::MAX_ENCODED_BYTES
    + crate::protocol::MAX_PROMPT_BYTES * 6
    + 128 * 1024;
// Keep client variables separate from the daemon's environment, protocol
// records and SQLite. Unix values can contain newlines and non-UTF-8 bytes.
pub(crate) const ENV_FRAME: usize = 12 * 1024 * 1024;
pub(crate) const MAX_IPC_FRAME: usize = if IMAGE_FRAME > ENV_FRAME {
    IMAGE_FRAME
} else {
    ENV_FRAME
};

pub(crate) type ClientSocket = WebSocketStream<TcpStream>;

#[derive(Clone, Debug)]
pub(crate) struct Profile {
    pub dir: PathBuf,
}

impl Profile {
    pub fn resolve() -> Result<Self> {
        let dir = match env::var_os("XH_HOME").filter(|s| !s.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => env::home_dir()
                .context("set XH_HOME to an absolute private directory")?
                .join(".xh"),
        };
        ensure!(
            dir.is_absolute() && dir.parent().is_some(),
            "XH_HOME must be an absolute directory other than /"
        );
        Ok(Self { dir })
    }

    fn record(&self) -> PathBuf {
        self.dir.join("server.json")
    }

    pub fn prepare(&self, create: bool) -> Result<bool> {
        if create {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            builder
                .recursive(true)
                .create(&self.dir)
                .context("cannot create xh profile directory")?;
        }
        let meta = match self.dir.symlink_metadata() {
            Ok(meta) => meta,
            Err(err) if !create && err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err).context("cannot inspect xh profile directory"),
        };
        #[cfg(windows)]
        {
            ensure!(meta.is_dir(), "XH_HOME must be a private directory");
            crate::winfs::open_dir(&self.dir)?;
        }
        #[cfg(unix)]
        ensure!(
            meta.is_dir()
                && meta.uid() == rustix::process::geteuid().as_raw()
                && meta.mode() & 0o077 == 0,
            "XH_HOME must be a private directory owned by you (mode 0700), not a symlink"
        );
        Ok(true)
    }
}

async fn connect(profile: &Profile, launch: bool) -> Result<Option<ClientSocket>> {
    if !profile.prepare(launch)? {
        return Ok(None);
    }
    if let Some(stream) = try_connect(profile).await? {
        return Ok(Some(stream));
    }
    if !launch {
        return Ok(None);
    }
    // On Linux the path from current_exe may end in " (deleted)" after an
    // upgrade. Execute the running image directly, preserving its protocol.
    #[cfg(target_os = "linux")]
    let executable = std::path::Path::new("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let executable = env::current_exe()?;
    // A single lock held inside the child decides simultaneous first launches.
    let mut command = Command::new(executable);
    command
        .arg("__serve")
        .env_clear()
        .env("XH_HOME", &profile.dir);
    for key in [
        "XH_PREVIEWS",
        "XH_WEB_PORT",
        "XH_WEB_ORIGIN",
        "XH_WEB_ARCHIVE",
        "XH_WEB_DISABLE",
        "XH_WEB_HOSTS",
        "XH_GOOGLE_OAUTH_CLIENT_ID",
        "XH_GOOGLE_OAUTH_CLIENT_SECRET",
        "FX_GOOGLE_OAUTH_CLIENT_SECRET",
        "KIMI_CODE_OAUTH_HOST",
        "KIMI_OAUTH_HOST",
        "AZURE_OPENAI_BASE_URL",
        "AZURE_OPENAI_RESOURCE_NAME",
        "AZURE_OPENAI_API_VERSION",
        "CLOUDFLARE_ACCOUNT_ID",
        "CLOUDFLARE_GATEWAY_ID",
        "XH_TEST_OAUTH_BASE_URL",
    ] {
        if let Some(value) = env::var_os(key) {
            command.env(key, value);
        }
    }
    if let Some(path) = env::var_os("PATH") {
        command.env("PATH", path);
    }
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW keeps a background daemon independent of the console.
        command.creation_flags(0x0800_0000);
        windows::isolate_stdio()?;
        windows::system_environment(&mut command);
    }
    let config = crate::provider::launch_config(&profile.dir)?;
    let mut child = command
        .current_dir(&profile.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot start xh service")?;
    let mut stdin = child.stdin.take().context("missing service pipe")?;
    // A concurrent starter can lose the profile lock and exit without reading.
    if let Err(error) = timeout(RPC_TIMEOUT, stdin.write_all(&config))
        .await
        .context("service startup timed out")?
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(error).context("cannot initialize the xh service");
    }
    drop(stdin);
    let until = Instant::now() + Duration::from_secs(8);
    let mut child_exited_ok_at: Option<Instant> = None;
    loop {
        if let Some(stream) = try_connect(profile).await? {
            // A long-lived terminal may outlive its service, including the
            // short-lived contender when two terminals start simultaneously.
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
            return Ok(Some(stream));
        }
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                bail!(
                    "xh service failed to start ({status}). Run 'xh server start --foreground' for details"
                );
            }
            child_exited_ok_at.get_or_insert_with(Instant::now);
        }
        if child_exited_ok_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(400))
            && (has_legacy_endpoint(profile) || profile.record().exists())
            && server_lock_held(profile)
        {
            bail!(crate::protocol::RESTART_SERVER);
        }
        if Instant::now() >= until {
            if child_exited_ok_at.is_some() && server_lock_held(profile) {
                bail!(crate::protocol::RESTART_SERVER);
            }
            bail!("timed out starting xh service");
        }
        sleep(Duration::from_millis(15)).await;
    }
}

fn has_legacy_endpoint(profile: &Profile) -> bool {
    profile.dir.join("xh.sock").exists() || profile.dir.join("xh.pipe").exists()
}

fn server_lock_held(profile: &Profile) -> bool {
    fs::File::options()
        .read(true)
        .write(true)
        .open(profile.dir.join("server.lock"))
        .is_ok_and(|file| matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)))
}

/// Read the next `Reply` from a tungstenite WebSocket stream. Shared by the
/// local loopback IPC client and the remote HTTPS gateway watcher.
pub(crate) async fn next_ws_reply<S>(
    socket: &mut WebSocketStream<S>,
    limit: Option<usize>,
    read_context: &'static str,
    parse_context: &'static str,
) -> Result<Option<Reply>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    while let Some(item) = socket.next().await {
        match item.context(read_context)? {
            ClientWsMessage::Text(text) => {
                if let Some(limit) = limit {
                    ensure!(text.len() <= limit, "xh frame too large");
                }
                let reply: Reply = serde_json::from_str(text.as_str()).context(parse_context)?;
                return Ok(Some(reply));
            }
            ClientWsMessage::Ping(_) => {
                // tungstenite queues the matching pong; flushing sends it.
                socket.flush().await.context(read_context)?;
            }
            ClientWsMessage::Pong(_) | ClientWsMessage::Frame(_) => {}
            ClientWsMessage::Close(_) => return Ok(None),
            ClientWsMessage::Binary(_) => bail!("unexpected binary message"),
        }
    }
    Ok(None)
}

fn is_ws_closed(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if let Some(ws_err) = cause.downcast_ref::<WsError>() {
            match ws_err {
                WsError::ConnectionClosed
                | WsError::AlreadyClosed
                | WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => true,
                WsError::Io(io_err) => matches!(
                    io_err.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ),
                _ => false,
            }
        } else {
            false
        }
    })
}

async fn send_client_message(socket: &mut ClientSocket, message: ClientWsMessage) -> Result<()> {
    timeout(RPC_TIMEOUT, socket.send(message))
        .await
        .context("xh write timed out")?
        .context("cannot write to xh socket")
}

async fn read_client_reply(socket: &mut ClientSocket) -> Result<Reply> {
    match next_ws_reply(
        socket,
        Some(IMAGE_FRAME),
        "xh connection closed",
        "invalid xh message",
    )
    .await
    {
        Ok(Some(reply)) => Ok(reply),
        Ok(None) => bail!("xh connection closed"),
        Err(err) if is_ws_closed(&err) => bail!("xh connection closed"),
        Err(err) => Err(err),
    }
}

pub(crate) async fn read_ws_request(socket: &mut WebSocket) -> Result<Request> {
    let request = timeout(RPC_TIMEOUT, async {
        loop {
            let frame = socket
                .recv()
                .await
                .context("xh connection closed")?
                .context("xh connection closed")?;
            match frame {
                ServerWsMessage::Text(text) => {
                    ensure!(text.len() <= IMAGE_FRAME, "xh frame too large");
                    let request: Request =
                        serde_json::from_str(text.as_str()).context("invalid xh message")?;
                    return Ok(request);
                }
                ServerWsMessage::Ping(_) | ServerWsMessage::Pong(_) => continue,
                ServerWsMessage::Close(_) => bail!("xh connection closed"),
                ServerWsMessage::Binary(_) => bail!("invalid xh message"),
            }
        }
    })
    .await
    .context("xh request timed out")??;
    request.validate()?;
    Ok(request)
}

pub(crate) async fn send_ws_reply(socket: &mut WebSocket, reply: &Reply) -> Result<()> {
    let text = serde_json::to_string(reply)?;
    ensure!(text.len() <= IMAGE_FRAME, "xh frame too large");
    timeout(RPC_TIMEOUT, socket.send(ServerWsMessage::Text(text.into())))
        .await
        .context("xh write timed out")?
        .context("cannot write to xh socket")
}

pub(crate) async fn request_environment(socket: &mut WebSocket) -> Result<Environment> {
    send_ws_reply(socket, &Reply::ShellEnvironment).await?;
    let data = timeout(RPC_TIMEOUT, async {
        loop {
            let frame = socket
                .recv()
                .await
                .context("xh connection closed")?
                .context("xh connection closed")?;
            match frame {
                ServerWsMessage::Binary(bytes) => {
                    ensure!(bytes.len() <= ENV_FRAME, "xh frame too large");
                    return Ok(bytes);
                }
                ServerWsMessage::Ping(_) | ServerWsMessage::Pong(_) => continue,
                ServerWsMessage::Close(_) => bail!("xh connection closed"),
                ServerWsMessage::Text(_) => bail!("invalid shell environment"),
            }
        }
    })
    .await
    .context("shell environment timed out")??;
    Environment::decode(&data)
}

pub(crate) struct Connection {
    socket: ClientSocket,
    may_send_environment: bool,
}

pub(crate) async fn open(
    profile: &Profile,
    request: &Request,
    launch: bool,
) -> Result<Option<Connection>> {
    request.validate()?;
    let json = serde_json::to_string(request)?;
    ensure!(json.len() <= IMAGE_FRAME, "xh frame too large");
    let Some(mut socket) = timeout(RPC_TIMEOUT, connect(profile, launch))
        .await
        .context("xh connect timed out")??
    else {
        return Ok(None);
    };
    send_client_message(&mut socket, ClientWsMessage::Text(json.into())).await?;
    Ok(Some(Connection {
        socket,
        may_send_environment: request.shell_session().is_some()
            || matches!(request, Request::Reload { .. }),
    }))
}

pub(crate) async fn read_reply(conn: &mut Connection) -> Result<Reply> {
    let reply = read_client_reply(&mut conn.socket).await?;
    let allowed = std::mem::take(&mut conn.may_send_environment);
    if matches!(reply, Reply::ShellEnvironment) {
        ensure!(allowed, "unexpected shell environment request");
        let raw = Environment::current_bytes();
        ensure!(raw.len() <= ENV_FRAME, "xh frame too large");
        send_client_message(&mut conn.socket, ClientWsMessage::Binary(raw.into())).await?;
        return read_client_reply(&mut conn.socket).await;
    }
    Ok(reply)
}

pub(crate) async fn rpc(profile: &Profile, request: Request, launch: bool) -> Result<Reply> {
    let Some(mut conn) = open(profile, &request, launch).await? else {
        return Ok(Reply::stopped());
    };
    // A reload may spend up to ten seconds capturing the login shell.
    let deadline = if matches!(request, Request::Reload { .. }) {
        RPC_TIMEOUT * 2
    } else {
        RPC_TIMEOUT
    };
    match timeout(deadline, read_reply(&mut conn))
        .await
        .context("xh reply timed out")??
    {
        Reply::Error { message } => bail!("{message}"),
        reply => Ok(reply),
    }
}

#[cfg(test)]
pub(crate) struct TestSocket {
    ws: ClientSocket,
}

#[cfg(test)]
impl TestSocket {
    pub(super) fn new(ws: ClientSocket) -> Self {
        Self { ws }
    }

    pub(crate) async fn read_request(&mut self) -> Result<Request> {
        let request = timeout(RPC_TIMEOUT, async {
            loop {
                let frame = self
                    .ws
                    .next()
                    .await
                    .context("xh connection closed")?
                    .context("xh connection closed")?;
                match frame {
                    ClientWsMessage::Text(text) => {
                        ensure!(text.len() <= IMAGE_FRAME, "xh frame too large");
                        let request: Request =
                            serde_json::from_str(text.as_str()).context("invalid xh message")?;
                        return Ok(request);
                    }
                    ClientWsMessage::Ping(_) => {
                        self.ws.flush().await.context("xh connection closed")?;
                    }
                    ClientWsMessage::Pong(_) | ClientWsMessage::Frame(_) => continue,
                    ClientWsMessage::Close(_) => bail!("xh connection closed"),
                    ClientWsMessage::Binary(_) => bail!("invalid xh message"),
                }
            }
        })
        .await
        .context("xh request timed out")??;
        request.validate()?;
        Ok(request)
    }

    pub(crate) async fn send_reply(&mut self, reply: &Reply) -> Result<()> {
        let text = serde_json::to_string(reply)?;
        ensure!(text.len() <= IMAGE_FRAME, "xh frame too large");
        send_client_message(&mut self.ws, ClientWsMessage::Text(text.into())).await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio_tungstenite::{accept_async, client_async};

    async fn ws_pair() -> (ClientSocket, ClientSocket) {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let client_fut = async {
            let tcp = TcpStream::connect(addr).await.unwrap();
            let url = format!("ws://{addr}{}", endpoint::IPC_PATH);
            client_async(url, tcp).await.unwrap().0
        };
        let server_fut = async {
            let (tcp, _) = listener.accept().await.unwrap();
            accept_async(tcp).await.unwrap()
        };
        tokio::join!(client_fut, server_fut)
    }

    #[tokio::test]
    async fn a_viewer_never_supplies_an_environment() {
        let (client, mut server) = ws_pair().await;
        let mut conn = Connection {
            socket: client,
            may_send_environment: false,
        };
        server
            .send(ClientWsMessage::Text(
                serde_json::to_string(&Reply::ShellEnvironment)
                    .unwrap()
                    .into(),
            ))
            .await
            .unwrap();
        assert!(read_reply(&mut conn).await.is_err());
        assert!(
            timeout(Duration::from_millis(50), server.next())
                .await
                .is_err(),
            "viewer must not transmit any environment frame"
        );
    }

    #[tokio::test]
    async fn a_closed_service_socket_is_never_a_successful_output_pipe() {
        let (mut client, server) = ws_pair().await;
        drop(server);
        // Write frames until the closed peer triggers a transport write error.
        let payload = "x".repeat(65536);
        let mut error = None;
        for _ in 0..32 {
            match send_client_message(&mut client, ClientWsMessage::Text(payload.clone().into()))
                .await
            {
                Ok(()) => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(err) => {
                    error = Some(err);
                    break;
                }
            }
        }
        let error = error.expect("expected write failure on closed peer socket");
        assert!(!crate::closed_stdout(&error));
        assert!(crate::closed_stdout(
            &io::Error::from(io::ErrorKind::BrokenPipe).into()
        ));
    }

    #[tokio::test]
    async fn frame_size_limit_and_close_semantics() {
        let (mut client, mut server) = ws_pair().await;
        let reply = Reply::Server {
            running: true,
            pid: Some(1),
            connected: 0,
            busy: 0,
            model: None,
            protocol: Some(crate::protocol::SERVICE_PROTOCOL),
        };
        let text = serde_json::to_string(&reply).unwrap();
        server
            .send(ClientWsMessage::Text(text.clone().into()))
            .await
            .unwrap();
        // Exact limit succeeds.
        assert!(matches!(
            next_ws_reply(&mut client, Some(text.len()), "closed", "invalid")
                .await
                .unwrap(),
            Some(Reply::Server {
                running: true,
                pid: Some(1),
                ..
            })
        ));
        // Oversized frame is rejected.
        server
            .send(ClientWsMessage::Text(text.clone().into()))
            .await
            .unwrap();
        assert!(
            next_ws_reply(&mut client, Some(text.len() - 1), "closed", "invalid")
                .await
                .is_err()
        );
        // Clean close yields None (which read_client_reply maps to "xh connection closed").
        server.send(ClientWsMessage::Close(None)).await.unwrap();
        let err = read_client_reply(&mut client).await.unwrap_err();
        assert_eq!(err.to_string(), "xh connection closed");
    }

    #[tokio::test]
    async fn forged_server_proof_drops_immediately_without_leaking_frames() {
        use tokio_tungstenite::{
            accept_hdr_async,
            tungstenite::{
                handshake::server::{Request as WsRequest, Response as WsResponse},
                http::HeaderValue,
            },
        };

        let tmp = tempfile::tempdir().unwrap();
        let profile = Profile {
            dir: tmp.path().join("private"),
        };
        profile.prepare(true).unwrap();

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let key_bytes = endpoint::random_nonce().unwrap();
        let token = endpoint::encode_hex32(&key_bytes);
        let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, &key_bytes);
        let record = serde_json::json!({
            "port": port,
            "pid": std::process::id(),
            "token": token,
        });
        let path = profile.dir.join("server.json");
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = accept_hdr_async(tcp, |req: &WsRequest, mut res: WsResponse| {
                let client_nonce = endpoint::decode_hex32(
                    req.headers()
                        .get(endpoint::HEADER_NONCE)
                        .unwrap()
                        .to_str()
                        .unwrap(),
                )
                .unwrap();
                let server_nonce = endpoint::random_nonce().unwrap();
                let mut forged =
                    endpoint::sign_proof(&key, b"server", &client_nonce, &server_nonce);
                forged[0] ^= 0xFF;
                res.headers_mut().insert(
                    endpoint::HEADER_NONCE,
                    HeaderValue::from_str(&endpoint::encode_hex32(&server_nonce)).unwrap(),
                );
                res.headers_mut().insert(
                    endpoint::HEADER_PROOF,
                    HeaderValue::from_str(&endpoint::encode_hex32(&forged)).unwrap(),
                );
                Ok(res)
            })
            .await
            .unwrap();
            let mut raw = ws.into_inner();
            let mut leaked = Vec::new();
            let _ = timeout(Duration::from_millis(250), raw.read_to_end(&mut leaked)).await;
            leaked
        });

        assert!(try_connect(&profile).await.unwrap().is_none());
        let leaked = server_task.await.unwrap();
        assert!(
            leaked.is_empty(),
            "client leaked {} bytes after forged server proof",
            leaked.len()
        );
    }
}
