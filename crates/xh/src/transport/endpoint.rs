//! Local service discovery. Only the profile lock holder publishes or retires
//! an endpoint. A PID or an open port alone never authenticates a peer.
use super::{LocalStream, Profile};
use anyhow::{Context, Result, ensure};
use aws_lc_rs::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{fs, io::Read, net::Ipv4Addr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::timeout,
};

const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;
const HANDSHAKE: Duration = Duration::from_secs(2);
type Nonce = [u8; 32];

fn random() -> Result<Nonce> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("cannot generate xh service nonce"))?;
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
        let mut bytes = [0; 32];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&self.token[i * 2..i * 2 + 2], 16)?;
        }
        Ok(hmac::Key::new(hmac::HMAC_SHA256, &bytes))
    }
}

// Bind both fresh challenges to the direction of the proof. In particular, a
// process that inherited a stale port gets no credentials or request frames.
fn challenge(role: &[u8], client: &Nonce, server: &Nonce) -> Vec<u8> {
    [role, client, server].concat()
}

async fn authenticate(
    mut stream: LocalStream,
    key: &hmac::Key,
    server_side: bool,
) -> Result<LocalStream> {
    stream.set_nodelay(true)?;
    let mut peer = [0; 32];
    let mut proof = [0; 32];
    let nonce = random()?;
    if server_side {
        stream.read_exact(&mut peer).await?;
        let tag = hmac::sign(key, &challenge(b"server", &peer, &nonce));
        stream.write_all(&nonce).await?;
        stream.write_all(tag.as_ref()).await?;
        stream.read_exact(&mut proof).await?;
        hmac::verify(key, &challenge(b"client", &peer, &nonce), &proof)
            .map_err(|_| anyhow::anyhow!("invalid client proof"))?;
    } else {
        stream.write_all(&nonce).await?;
        stream.read_exact(&mut peer).await?;
        stream.read_exact(&mut proof).await?;
        hmac::verify(key, &challenge(b"server", &nonce, &peer), &proof)
            .map_err(|_| anyhow::anyhow!("invalid server proof"))?;
        let tag = hmac::sign(key, &challenge(b"client", &nonce, &peer));
        stream.write_all(tag.as_ref()).await?;
    }
    Ok(stream)
}

pub(super) async fn try_connect(profile: &Profile) -> Result<Option<LocalStream>> {
    let Some(endpoint) = Endpoint::load(profile)? else {
        return Ok(None);
    };
    let key = endpoint.key()?;
    // A crash can leave a perfectly valid record pointing at another process.
    // Only the next lock holder may replace it, after binding its own port.
    let connect = async {
        let stream = LocalStream::connect((LOCAL, endpoint.port)).await?;
        authenticate(stream, &key, false).await
    };
    Ok(timeout(HANDSHAKE, connect).await.ok().and_then(Result::ok))
}

pub(crate) struct Listener {
    tcp: TcpListener,
    profile: Profile,
    endpoint: Endpoint,
    key: hmac::Key,
}

impl Listener {
    pub(crate) async fn bind(profile: &Profile) -> Result<Self> {
        Endpoint::load(profile)?; // Never overwrite unrelated data at this path.
        let tcp = TcpListener::bind((LOCAL, 0)).await?;
        let endpoint = Endpoint {
            port: tcp.local_addr()?.port(),
            pid: std::process::id(),
            token: random()?.iter().map(|b| format!("{b:02x}")).collect(),
        };
        let key = endpoint.key()?;
        let mut temp = tempfile::NamedTempFile::new_in(&profile.dir)?;
        serde_json::to_writer(&mut temp, &endpoint)?;
        temp.persist(profile.record())?;
        Ok(Self {
            tcp,
            profile: profile.clone(),
            endpoint,
            key,
        })
    }

    // Only accept() runs inside the service's select loop. The caller counts
    // each pending handshake against the same bound as authenticated clients.
    pub(crate) async fn incoming(
        &self,
    ) -> Result<impl Future<Output = Result<LocalStream>> + Send + 'static + use<>> {
        let (stream, _) = self.tcp.accept().await?;
        let key = self.key.clone();
        Ok(async move {
            timeout(HANDSHAKE, authenticate(stream, &key, true))
                .await
                .context("client handshake timed out")?
        })
    }

    #[cfg(test)]
    pub(crate) async fn accept(&self) -> Result<LocalStream> {
        self.incoming().await?.await
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if matches!(Endpoint::load(&self.profile), Ok(Some(record)) if record == self.endpoint) {
            let _ = fs::remove_file(self.profile.record());
        }
    }
}
