//! Local service discovery and mutual HMAC authentication over HTTP/1.1
//! WebSocket upgrade. Only the profile lock holder publishes or retires an
//! endpoint. A PID or an open port alone never authenticates a peer.
use super::{ClientSocket, MAX_IPC_FRAME, Profile};
use anyhow::{Context, Result, ensure};
use aws_lc_rs::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use futures_util::SinkExt;
use serde::{Deserialize, Serialize};
use std::{fmt::Write as _, fs, io::Read, net::Ipv4Addr, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{
        Message as WsMessage, client::IntoClientRequest, http::HeaderValue,
        protocol::WebSocketConfig,
    },
};

const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;
pub(crate) const IPC_PATH: &str = "/api/v1/ipc";
pub(crate) const HEADER_NONCE: &str = "x-xh-nonce";
pub(crate) const HEADER_PROOF: &str = "x-xh-proof";
pub(crate) const HANDSHAKE: Duration = Duration::from_secs(2);
pub(crate) type Nonce = [u8; 32];

pub(crate) fn random_nonce() -> Result<Nonce> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("cannot generate xh service nonce"))?;
    Ok(bytes)
}

pub(crate) fn encode_hex32(bytes: &Nonce) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub(crate) fn decode_hex32(text: &str) -> Result<Nonce> {
    ensure!(
        text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected 64 hex characters"
    );
    let mut bytes = [0; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)?;
    }
    Ok(bytes)
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Endpoint {
    port: u16,
    pid: u32,
    token: String,
}

impl Endpoint {
    fn load(profile: &Profile) -> Result<Option<Self>> {
        #[cfg(unix)]
        let file = {
            use std::{
                io::ErrorKind,
                os::unix::fs::{MetadataExt, OpenOptionsExt},
            };
            let mut options = fs::File::options();
            options.read(true).custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            );
            let file = match options.open(profile.record()) {
                Ok(file) => file,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).context("cannot open server.json"),
            };
            let meta = file.metadata()?;
            ensure!(
                meta.is_file()
                    && meta.nlink() == 1
                    && meta.mode() & 0o077 == 0
                    && meta.uid() == rustix::process::geteuid().as_raw(),
                "expected a private server.json owned by you (mode 0600)"
            );
            file
        };
        #[cfg(windows)]
        let file = {
            let parent = crate::winfs::open_dir(&profile.dir)?;
            match crate::winfs::open_child(&parent, "server.json", false) {
                Ok(file) => file,
                Err(e) if crate::winfs::missing(&e) => return Ok(None),
                Err(e) => return Err(e),
            }
        };
        let mut data = Vec::new();
        file.take(1025).read_to_end(&mut data)?;
        ensure!(data.len() <= 1024, "oversized server.json");
        let endpoint: Self =
            serde_json::from_slice(&data).map_err(|_| anyhow::anyhow!("invalid xh server.json"))?;
        ensure!(
            endpoint.port != 0
                && endpoint.pid != 0
                && endpoint.token.len() == 64
                && endpoint.token.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid xh server.json"
        );
        Ok(Some(endpoint))
    }

    fn key(&self) -> Result<hmac::Key> {
        let bytes = decode_hex32(&self.token)?;
        Ok(hmac::Key::new(hmac::HMAC_SHA256, &bytes))
    }
}

// Bind both fresh challenges to the direction of the proof. In particular, a
// process that inherited a stale port gets no credentials or request frames.
fn challenge(role: &[u8], client: &Nonce, server: &Nonce) -> Vec<u8> {
    [role, client, server].concat()
}

pub(crate) fn sign_proof(key: &hmac::Key, role: &[u8], client: &Nonce, server: &Nonce) -> Nonce {
    let tag = hmac::sign(key, &challenge(role, client, server));
    let mut out = [0; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

pub(crate) fn verify_proof(
    key: &hmac::Key,
    role: &[u8],
    client: &Nonce,
    server: &Nonce,
    proof: &[u8],
) -> Result<()> {
    hmac::verify(key, &challenge(role, client, server), proof)
        .map_err(|_| anyhow::anyhow!("invalid handshake proof"))
}

pub(super) fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_IPC_FRAME))
        .max_frame_size(Some(MAX_IPC_FRAME))
}

async fn authenticate_client(port: u16, key: &hmac::Key) -> Result<ClientSocket> {
    let stream = TcpStream::connect((LOCAL, port)).await?;
    stream.set_nodelay(true)?;
    let client_nonce = random_nonce()?;
    let url = format!("ws://{LOCAL}:{port}{IPC_PATH}");
    let mut req = url.into_client_request()?;
    req.headers_mut().insert(
        HEADER_NONCE,
        HeaderValue::from_str(&encode_hex32(&client_nonce))?,
    );
    let (mut ws, response) = client_async_with_config(req, stream, Some(ws_config())).await?;
    let verify = (|| -> Result<Nonce> {
        let server_nonce = response
            .headers()
            .get(HEADER_NONCE)
            .context("missing server nonce")?
            .to_str()
            .context("invalid server nonce header")
            .and_then(decode_hex32)?;
        let server_proof = response
            .headers()
            .get(HEADER_PROOF)
            .context("missing server proof")?
            .to_str()
            .context("invalid server proof header")
            .and_then(decode_hex32)?;
        verify_proof(key, b"server", &client_nonce, &server_nonce, &server_proof)?;
        Ok(server_nonce)
    })();
    // Drop the WebSocket immediately on failure without sending a Close frame
    // or any client proof so a forged peer receives zero trailing bytes.
    let server_nonce = match verify {
        Ok(nonce) => nonce,
        Err(err) => {
            drop(ws);
            return Err(err);
        }
    };
    let client_proof = sign_proof(key, b"client", &client_nonce, &server_nonce);
    ws.send(WsMessage::Binary(client_proof.to_vec().into()))
        .await?;
    Ok(ws)
}

pub(super) async fn try_connect(profile: &Profile) -> Result<Option<ClientSocket>> {
    let Some(endpoint) = Endpoint::load(profile)? else {
        return Ok(None);
    };
    let key = endpoint.key()?;
    // A crash can leave a perfectly valid record pointing at another process.
    // Only the next lock holder may replace it, after binding its own port.
    Ok(timeout(HANDSHAKE, authenticate_client(endpoint.port, &key))
        .await
        .ok()
        .and_then(Result::ok))
}

pub(crate) struct EndpointGuard {
    profile: Profile,
    endpoint: Endpoint,
}

impl Drop for EndpointGuard {
    fn drop(&mut self) {
        if matches!(Endpoint::load(&self.profile), Ok(Some(record)) if record == self.endpoint) {
            let _ = fs::remove_file(self.profile.record());
        }
    }
}

pub(crate) struct Listener {
    tcp: TcpListener,
    guard: EndpointGuard,
    key: hmac::Key,
}

impl Listener {
    pub(crate) async fn bind(profile: &Profile) -> Result<Self> {
        Endpoint::load(profile)?; // Never overwrite unrelated data at this path.
        let tcp = TcpListener::bind((LOCAL, 0)).await?;
        let endpoint = Endpoint {
            port: tcp.local_addr()?.port(),
            pid: std::process::id(),
            token: encode_hex32(&random_nonce()?),
        };
        let key = endpoint.key()?;
        let mut temp = tempfile::NamedTempFile::new_in(&profile.dir)?;
        serde_json::to_writer(&mut temp, &endpoint)?;
        temp.persist(profile.record())?;
        Ok(Self {
            tcp,
            guard: EndpointGuard {
                profile: profile.clone(),
                endpoint,
            },
            key,
        })
    }

    pub(crate) fn into_parts(self) -> (TcpListener, hmac::Key, EndpointGuard) {
        (self.tcp, self.key, self.guard)
    }

    #[cfg(test)]
    pub(crate) async fn accept(&self) -> Result<super::TestSocket> {
        use futures_util::StreamExt;
        use tokio_tungstenite::{
            accept_hdr_async_with_config,
            tungstenite::{
                handshake::server::{ErrorResponse, Request as WsRequest, Response as WsResponse},
                http::StatusCode,
            },
        };

        let (stream, _) = self.tcp.accept().await?;
        stream.set_nodelay(true)?;
        let key = self.key.clone();
        timeout(HANDSHAKE, async move {
            let mut nonces: Option<(Nonce, Nonce)> = None;
            let mut ws = accept_hdr_async_with_config(
                stream,
                |req: &WsRequest, mut res: WsResponse| {
                    if req.uri().path() != IPC_PATH {
                        return Err(ErrorResponse::new(Some("not found".into())));
                    }
                    let Some(client_nonce) = req
                        .headers()
                        .get(HEADER_NONCE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| decode_hex32(s).ok())
                    else {
                        let mut err = ErrorResponse::new(Some("invalid nonce".into()));
                        *err.status_mut() = StatusCode::BAD_REQUEST;
                        return Err(err);
                    };
                    let Ok(server_nonce) = random_nonce() else {
                        let mut err = ErrorResponse::new(None);
                        *err.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                        return Err(err);
                    };
                    let server_proof = sign_proof(&key, b"server", &client_nonce, &server_nonce);
                    res.headers_mut().insert(
                        HEADER_NONCE,
                        HeaderValue::from_str(&encode_hex32(&server_nonce)).unwrap(),
                    );
                    res.headers_mut().insert(
                        HEADER_PROOF,
                        HeaderValue::from_str(&encode_hex32(&server_proof)).unwrap(),
                    );
                    nonces = Some((client_nonce, server_nonce));
                    Ok(res)
                },
                Some(ws_config()),
            )
            .await?;
            let (client_nonce, server_nonce) = nonces.context("missing handshake nonces")?;
            let frame = ws
                .next()
                .await
                .context("client closed during handshake")??;
            let WsMessage::Binary(bytes) = frame else {
                anyhow::bail!("expected binary client proof");
            };
            ensure!(bytes.len() == 32, "invalid client proof length");
            verify_proof(&key, b"client", &client_nonce, &server_nonce, &bytes)?;
            Ok(super::TestSocket::new(ws))
        })
        .await
        .context("client handshake timed out")?
    }
}
