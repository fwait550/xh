//! One local endpoint per profile. Each RPC uses one connection, and a
//! watch keeps its connection until the subscriber or the service leaves.
use crate::{
    protocol::{Reply, Request},
    tools::shell::Environment,
};
use anyhow::{Context, Result, bail, ensure};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde::{Serialize, de::DeserializeOwned};
use std::{env, fs, io, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::Command,
    time::{Instant, sleep, timeout},
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
mod endpoint;
pub(crate) use endpoint::Listener;
use endpoint::try_connect;
pub(crate) use tokio::net::TcpStream as LocalStream;
#[cfg(windows)]
mod windows;

const RPC_TIMEOUT: Duration = Duration::from_secs(10);
// Both submit and withdrawal carry the prepared images. Source bytes never
// cross the socket. Leave room for the envelope, escaped prompt and route.
const IMAGE_FRAME: usize = crate::protocol::MAX_IMAGES * crate::raster::MAX_ENCODED_BYTES
    + crate::protocol::MAX_PROMPT_BYTES * 6
    + 128 * 1024;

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

trait ClientStream: tokio::io::AsyncRead + AsyncWrite + Send + Unpin {}
impl ClientStream for LocalStream {}
#[cfg(unix)]
impl ClientStream for tokio::net::UnixStream {}

async fn connect(profile: &Profile, launch: bool) -> Result<Option<Box<dyn ClientStream>>> {
    if !profile.prepare(launch)? {
        return Ok(None);
    }
    if let Some(stream) = try_connect(profile).await? {
        return Ok(Some(Box::new(stream)));
    }
    // A pre-TCP daemon can still own the profile during an in-place upgrade.
    // Never fall back on an authentication failure against a published port.
    #[cfg(unix)]
    if !profile.record().try_exists()? {
        use std::os::unix::fs::FileTypeExt;
        let socket = profile.dir.join("xh.sock");
        if socket
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
        {
            match tokio::net::UnixStream::connect(socket).await {
                Ok(stream) => {
                    ensure!(
                        stream.peer_cred()?.uid() == rustix::process::geteuid().as_raw(),
                        "different user on old xh socket"
                    );
                    return Ok(Some(Box::new(stream)));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) => {}
                Err(err) => return Err(err.into()),
            }
        }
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
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(stream) = try_connect(profile).await? {
            // A long-lived terminal may outlive its service, including the
            // short-lived contender when two terminals start simultaneously.
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
            return Ok(Some(Box::new(stream)));
        }
        if let Some(status) = child.try_wait()?
            && !status.success()
        {
            bail!(
                "xh service failed to start ({status}). Run 'xh server start --foreground' for details"
            );
        }
        ensure!(Instant::now() < until, "timed out starting xh service");
        sleep(Duration::from_millis(15)).await;
    }
}

// Bound the buffer before looking for a newline. An incomplete frame cannot
// be mistaken for a successful request after a disconnect.
async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl AsyncBufRead + Unpin),
    limit: usize,
) -> Result<T> {
    let mut buf = Vec::new();
    loop {
        let bytes = reader.fill_buf().await?;
        ensure!(!bytes.is_empty(), "xh connection closed");
        let newline = bytes.iter().position(|&b| b == b'\n');
        let n = newline.unwrap_or(bytes.len());
        ensure!(n <= limit - buf.len(), "xh frame too large");
        buf.extend_from_slice(&bytes[..n]);
        reader.consume(n + usize::from(newline.is_some()));
        if newline.is_some() {
            return serde_json::from_slice(&buf).context("invalid xh message");
        }
    }
}

async fn send_frame(
    stream: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
    limit: usize,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(message)?;
    ensure!(bytes.len() <= limit, "xh frame too large");
    bytes.push(b'\n');
    timeout(RPC_TIMEOUT, stream.write_all(&bytes))
        .await
        .context("xh write timed out")?
        .context("cannot write to xh socket")
}

pub(crate) async fn read_request(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Request> {
    let request: Request = timeout(RPC_TIMEOUT, read_frame(reader, IMAGE_FRAME))
        .await
        .context("xh request timed out")??;
    request.validate()?;
    Ok(request)
}

pub(crate) async fn send_reply(
    stream: &mut (impl AsyncWrite + Unpin),
    reply: &Reply,
) -> Result<()> {
    send_frame(stream, reply, IMAGE_FRAME).await
}

// Keep client variables separate from the daemon's environment, protocol
// records and SQLite. Unix values can contain newlines and non-UTF-8 bytes.
const ENV_FRAME: usize = 12 * 1024 * 1024;

pub(crate) async fn request_environment(io: &mut BufReader<LocalStream>) -> Result<Environment> {
    send_reply(io.get_mut(), &Reply::ShellEnvironment).await?;
    let encoded: String = timeout(RPC_TIMEOUT, read_frame(io, ENV_FRAME))
        .await
        .context("shell environment timed out")??;
    let data = BASE64_STANDARD
        .decode(encoded)
        .context("invalid shell environment")?;
    Environment::decode(&data)
}

pub(crate) struct Connection {
    reader: BufReader<Box<dyn ClientStream>>,
    may_send_environment: bool,
}

pub(crate) async fn open(
    profile: &Profile,
    request: &Request,
    launch: bool,
) -> Result<Option<Connection>> {
    request.validate()?;
    let Some(mut stream) = timeout(RPC_TIMEOUT, connect(profile, launch))
        .await
        .context("xh connect timed out")??
    else {
        return Ok(None);
    };
    send_frame(&mut stream, request, IMAGE_FRAME).await?;
    Ok(Some(Connection {
        reader: BufReader::new(stream),
        may_send_environment: request.shell_session().is_some(),
    }))
}

pub(crate) async fn read_reply(conn: &mut Connection) -> Result<Reply> {
    let reply = read_frame(&mut conn.reader, IMAGE_FRAME).await?;
    let allowed = std::mem::take(&mut conn.may_send_environment);
    if matches!(reply, Reply::ShellEnvironment) {
        ensure!(allowed, "unexpected shell environment request");
        let encoded = BASE64_STANDARD.encode(Environment::current_bytes());
        send_frame(conn.reader.get_mut(), &encoded, ENV_FRAME).await?;
        return read_frame(&mut conn.reader, IMAGE_FRAME).await;
    }
    Ok(reply)
}

pub(crate) async fn rpc(profile: &Profile, request: Request, launch: bool) -> Result<Reply> {
    let Some(mut conn) = open(profile, &request, launch).await? else {
        return Ok(Reply::stopped());
    };
    match timeout(RPC_TIMEOUT, read_reply(&mut conn))
        .await
        .context("xh reply timed out")??
    {
        Reply::Error { message } => bail!("{message}"),
        reply => Ok(reply),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::net::UnixStream;

    #[tokio::test]
    async fn a_viewer_never_supplies_an_environment() {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let client = LocalStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let mut conn = Connection {
            reader: BufReader::new(Box::new(client)),
            may_send_environment: false,
        };
        send_reply(&mut server, &Reply::ShellEnvironment)
            .await
            .unwrap();
        assert!(read_reply(&mut conn).await.is_err());
        assert_eq!(
            server.try_read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn a_closed_service_socket_is_never_a_successful_output_pipe() {
        let (mut writer, reader) = UnixStream::pair().unwrap();
        // A parallel spawn may briefly inherit a duplicate before exec.
        // Shut down the socket itself so a duplicate cannot keep it writable.
        let reader = reader.into_std().unwrap();
        let _duplicate = reader.try_clone().unwrap();
        reader.shutdown(std::net::Shutdown::Both).unwrap();
        drop(reader);
        let error = send_frame(&mut writer, &Request::List, IMAGE_FRAME)
            .await
            .unwrap_err();
        assert!(!crate::closed_stdout(&error));
        assert!(crate::closed_stdout(
            &io::Error::from(io::ErrorKind::BrokenPipe).into()
        ));
    }

    #[tokio::test]
    async fn frame_boundaries_and_partial_delivery() {
        let mut exact = BufReader::with_capacity(1, &b"true\nfalse\n"[..]);
        assert!(read_frame::<bool>(&mut exact, 4).await.unwrap());
        assert!(read_frame::<bool>(&mut exact, 4).await.is_err());
        assert!(read_frame::<bool>(&mut &b"true"[..], 4).await.is_err());
    }
}
