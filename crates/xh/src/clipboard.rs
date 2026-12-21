//! Read images and transfer text without exposing clipboard contents in command arguments.
use crate::{
    protocol::ImageData,
    raster::{MAX_SOURCE_BYTES, Raster},
    tools::{Group, image_mime},
};
use anyhow::{Result, anyhow, bail, ensure};
use rustix::fs::{Mode, OFlags, open};
use std::{ffi::OsStr, fs::File, io::Read, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

const TIMEOUT: Duration = Duration::from_secs(8);
pub(crate) const MAX_TEXT_PASTE_BYTES: usize = 2 * 1024 * 1024;
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    Linux,
    Macos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Wayland,
    X11,
    Macos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Error {
    Unavailable,
    Exit,
    Timeout,
    TooLarge,
    Invalid,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Source {
    Clipboard,
    File(std::path::PathBuf),
    Terminal(Vec<u8>),
    DataUrl(String),
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Image source")
    }
}

impl Source {
    /// Prepare the model payload and the thumbnail off the terminal thread.
    pub async fn prepare(self) -> Result<(ImageData, Option<Raster>)> {
        let source = match self {
            Self::Clipboard => Self::Terminal(read().await?),
            other => other,
        };
        tokio::task::spawn_blocking(move || {
            let image = match source {
                Self::File(path) => ImageData::from_bytes(&read_path(&path)?)?,
                Self::Terminal(bytes) => ImageData::from_bytes(&bytes)?,
                Self::DataUrl(url) => ImageData::from_data_url(&url)?,
                Self::Clipboard => bail!("clipboard not read"),
            };
            let (_, raw) = image.decode()?;
            Ok((image, Raster::decode(&raw)))
        })
        .await
        .map_err(|_| anyhow!("Could not prepare image"))?
    }
}

/// Only a desktop helper can confirm a native copy. Remote clients and
/// local clients without a usable helper send an OSC 52 request instead.
pub(crate) async fn copy_text(text: &str) -> bool {
    if cfg!(target_os = "macos") {
        return write_clipboard("/usr/bin/pbcopy", &[], text).await;
    }
    if env_set("WAYLAND_DISPLAY")
        && write_clipboard("wl-copy", &["--type", "text/plain;charset=utf-8"], text).await
    {
        return true;
    }
    env_set("DISPLAY")
        && (write_clipboard("xclip", &["-selection", "clipboard", "-in"], text).await
            || write_clipboard("xsel", &["--clipboard", "--input"], text).await)
}

async fn write_clipboard(program: &str, args: &[&str], text: &str) -> bool {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut group) = Group::spawn(command) else {
        return false;
    };
    let Some(mut input) = group.child.stdin.take() else {
        return false;
    };
    let write = async {
        input.write_all(text.as_bytes()).await?;
        drop(input);
        group.wait_clipboard_owner().await
    };
    matches!(timeout(Duration::from_secs(2),write).await, Ok(Ok(status)) if status.success())
}

/// Read a PNG, JPEG, GIF, or WebP image from the local clipboard.
async fn read() -> Result<Vec<u8>> {
    read_with(
        platform(),
        None,
        env_set("WAYLAND_DISPLAY"),
        env_set("DISPLAY"),
    )
    .await
}

fn platform() -> Platform {
    if cfg!(target_os = "macos") {
        Platform::Macos
    } else {
        Platform::Linux
    }
}

/// A missing format lets the composer fall back to its image paste action.
pub(crate) async fn read_text() -> Result<Option<String>> {
    let available = backends(platform(), env_set("WAYLAND_DISPLAY"), env_set("DISPLAY"));
    read_text_with(available, None).await
}

async fn read_text_with(backends: &[Backend], path: Option<&OsStr>) -> Result<Option<String>> {
    for backend in backends {
        let (program, args): (_, &[&str]) = match backend {
            Backend::Wayland => ("wl-paste", &["--no-newline", "--type", "text"]),
            Backend::X11 => (
                "xclip",
                &["-selection", "clipboard", "-t", "UTF8_STRING", "-o"],
            ),
            Backend::Macos => ("pbpaste", &[]),
        };
        match read_output(
            program,
            args,
            path,
            Duration::from_secs(2),
            MAX_TEXT_PASTE_BYTES,
        )
        .await
        {
            Ok(bytes) if bytes.is_empty() => continue,
            Ok(bytes) => {
                return String::from_utf8(bytes)
                    .map(Some)
                    .map_err(|_| anyhow!("Clipboard text is not valid UTF-8"));
            }
            Err(Error::Unavailable | Error::Exit) => continue,
            Err(Error::Timeout) => bail!("Clipboard command timed out"),
            Err(Error::TooLarge) => bail!("Clipboard text exceeds 2 MiB"),
            Err(Error::Invalid) => bail!("Invalid clipboard data"),
        }
    }
    Ok(None)
}

/// Read an explicit local image path without opening devices or pipes.
fn read_path(path: &Path) -> Result<Vec<u8>> {
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| anyhow!("cannot open image path"))?;
    let file = File::from(fd);
    let meta = file
        .metadata()
        .map_err(|_| anyhow!("cannot read image path"))?;
    ensure!(meta.is_file(), "image path is not a regular file");
    ensure!(
        meta.len() <= MAX_SOURCE_BYTES as u64,
        "image exceeds 64 MiB"
    );
    let mut data = Vec::new();
    file.take(MAX_SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|_| anyhow!("cannot read image path"))?;
    ensure!(data.len() <= MAX_SOURCE_BYTES, "image exceeds 64 MiB");
    ensure!(image_mime(&data).is_some(), "unsupported image format");
    Ok(data)
}

fn env_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

fn backends(platform: Platform, wayland: bool, display: bool) -> &'static [Backend] {
    match (platform, wayland, display) {
        (Platform::Macos, ..) => &[Backend::Macos],
        (Platform::Linux, true, false) => &[Backend::Wayland],
        (Platform::Linux, false, true) => &[Backend::X11],
        (Platform::Linux, _, _) => &[Backend::Wayland, Backend::X11],
    }
}

async fn read_with(
    platform: Platform,
    path: Option<&OsStr>,
    wayland: bool,
    display: bool,
) -> Result<Vec<u8>> {
    for &backend in backends(platform, wayland, display) {
        match read_backend(backend, path).await {
            Ok(bytes) => return Ok(bytes),
            Err(Error::Timeout) => bail!("clipboard command timed out"),
            Err(Error::TooLarge) => bail!("Image exceeds 64 MiB · use a smaller image"),
            Err(Error::Invalid) => bail!("clipboard does not contain a supported image"),
            Err(Error::Unavailable | Error::Exit) => {}
        }
    }
    bail!("Clipboard image unavailable · use /image PATH")
}

async fn read_backend(backend: Backend, path: Option<&OsStr>) -> Result<Vec<u8>, Error> {
    match backend {
        Backend::Macos => run("pngpaste", &["-"], path, TIMEOUT).await,
        Backend::Wayland | Backend::X11 => {
            for mime in IMAGE_TYPES {
                let result = if backend == Backend::Wayland {
                    run("wl-paste", &["--no-newline", "--type", mime], path, TIMEOUT).await
                } else {
                    run(
                        "xclip",
                        &["-selection", "clipboard", "-t", mime, "-o"],
                        path,
                        TIMEOUT,
                    )
                    .await
                };
                match result {
                    Ok(bytes) => return Ok(bytes),
                    Err(Error::Exit) => continue,
                    Err(error) => return Err(error),
                }
            }
            Err(Error::Exit)
        }
    }
}

async fn run(
    program: &str,
    args: &[&str],
    path: Option<&OsStr>,
    deadline: Duration,
) -> Result<Vec<u8>, Error> {
    let bytes = read_output(program, args, path, deadline, MAX_SOURCE_BYTES).await?;
    image_mime(&bytes).ok_or(Error::Invalid)?;
    Ok(bytes)
}

async fn read_output(
    program: &str,
    args: &[&str],
    path: Option<&OsStr>,
    deadline: Duration,
    limit: usize,
) -> Result<Vec<u8>, Error> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(path) = path {
        command.env("PATH", path);
    }
    let mut group = Group::spawn(command).map_err(|_| Error::Unavailable)?;
    let mut stdout = group.child.stdout.take().ok_or(Error::Unavailable)?;
    let work = async {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let count = stdout
                .read(&mut chunk)
                .await
                .map_err(|_| Error::Unavailable)?;
            if count == 0 {
                break;
            }
            if bytes.len() + count > limit {
                return Err(Error::TooLarge);
            }
            bytes.extend_from_slice(&chunk[..count]);
        }
        let status = group.wait().await.map_err(|_| Error::Unavailable)?;
        if !status.success() {
            return Err(Error::Exit);
        }
        Ok(bytes)
    };
    match timeout(deadline, work).await {
        Ok(result) => result,
        Err(_) => Err(Error::Timeout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        time::Instant,
    };

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture";
    const JPEG: &[u8] = b"\xff\xd8\xff\xe0fixture";
    const GIF: &[u8] = b"GIF89afixture";
    const WEBP: &[u8] = b"RIFF\x10\x00\x00\x00WEBPfixture";

    fn shell_quote(path: &Path) -> String {
        format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
    }

    fn fake(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test]
    async fn clipboard_writer_sends_only_stdin_and_checks_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let received = dir.path().join("selected");
        fake(
            dir.path(),
            "writer",
            &format!(
                "test \"$#\" -eq 0 || exit 1\n/bin/cat > {}",
                shell_quote(&received)
            ),
        );
        let program = dir.path().join("writer");
        let program = program.to_str().unwrap();
        let text = "选中内容\n  $HOME && 'literal'";
        assert!(write_clipboard(program, &[], text).await);
        assert_eq!(fs::read_to_string(received).unwrap(), text);
        assert!(!write_clipboard(program, &["bad"], text).await);
    }

    fn fixture(dir: &Path, bytes: &[u8]) -> PathBuf {
        let path = dir.join("fixture");
        fs::write(&path, bytes).unwrap();
        path
    }

    fn path(dir: &Path) -> Option<&OsStr> {
        Some(dir.as_os_str())
    }

    #[tokio::test]
    async fn text_helpers_are_explicit_bounded_and_do_not_disclose_contents() {
        for (backend, program, args) in [
            (Backend::Wayland, "wl-paste", "--no-newline --type text"),
            (
                Backend::X11,
                "xclip",
                "-selection clipboard -t UTF8_STRING -o",
            ),
            (Backend::Macos, "pbpaste", ""),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let path = path(tmp.path());
            let text = "内容\n  preserved\n";
            let file = fixture(tmp.path(), text.as_bytes());
            fake(
                tmp.path(),
                program,
                &format!(
                    r#"[ "$*" = "{args}" ] && exec /bin/cat {}"#,
                    shell_quote(&file)
                ),
            );
            assert_eq!(
                read_text_with(&[backend], path).await.unwrap().as_deref(),
                Some(text)
            );
            fs::write(&file, b"private\xff").unwrap();
            let error = read_text_with(&[backend], path)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("UTF-8") && !error.contains("private"));
            File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_len(MAX_TEXT_PASTE_BYTES as u64 + 1)
                .unwrap();
            let error = read_text_with(&[backend], path)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("2 MiB") && !error.contains("private"));
            fake(tmp.path(), program, "exit 1");
            assert!(read_text_with(&[backend], path).await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn wayland_returns_png_and_uses_standard_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("log");
        let file = fixture(tmp.path(), PNG);
        fake(
            tmp.path(),
            "wl-paste",
            &format!(
                "printf '%s\\n' \"$*\" >> {}\nexec /bin/cat {}",
                shell_quote(&log),
                shell_quote(&file)
            ),
        );
        let bytes = read_with(Platform::Linux, path(tmp.path()), true, false)
            .await
            .unwrap();
        assert_eq!(bytes, PNG);
        assert!(
            fs::read_to_string(log)
                .unwrap()
                .contains("--no-newline --type image/png")
        );
    }

    #[tokio::test]
    async fn wayland_tries_supported_image_types() {
        for (mime, bytes) in [
            ("image/png", PNG),
            ("image/jpeg", JPEG),
            ("image/gif", GIF),
            ("image/webp", WEBP),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let file = fixture(tmp.path(), bytes);
            fake(
                tmp.path(),
                "wl-paste",
                &format!(
                    "case \"$*\" in *{mime}*) exec /bin/cat {} ;; *) exit 1 ;; esac",
                    shell_quote(&file)
                ),
            );
            let got = read_with(Platform::Linux, path(tmp.path()), true, false)
                .await
                .unwrap();
            assert_eq!(got, bytes, "{mime}");
        }
    }

    #[tokio::test]
    async fn x11_uses_xclip_and_accepts_webp() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("log");
        let file = fixture(tmp.path(), WEBP);
        fake(
            tmp.path(),
            "xclip",
            &format!(
                "printf '%s\\n' \"$*\" >> {}\nexec /bin/cat {}",
                shell_quote(&log),
                shell_quote(&file)
            ),
        );
        let bytes = read_with(Platform::Linux, path(tmp.path()), false, true)
            .await
            .unwrap();
        assert_eq!(bytes, WEBP);
        assert!(
            fs::read_to_string(log)
                .unwrap()
                .contains("-selection clipboard -t image/png -o")
        );
    }

    #[tokio::test]
    async fn wayland_failure_falls_back_to_x11() {
        let tmp = tempfile::tempdir().unwrap();
        let file = fixture(tmp.path(), JPEG);
        fake(tmp.path(), "wl-paste", "exit 1");
        fake(
            tmp.path(),
            "xclip",
            &format!("exec /bin/cat {}", shell_quote(&file)),
        );
        let bytes = read_with(Platform::Linux, path(tmp.path()), true, true)
            .await
            .unwrap();
        assert_eq!(bytes, JPEG);
    }

    #[tokio::test]
    async fn macos_uses_pngpaste() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("log");
        let file = fixture(tmp.path(), GIF);
        fake(
            tmp.path(),
            "pngpaste",
            &format!(
                "printf '%s\\n' \"$*\" >> {}\nexec /bin/cat {}",
                shell_quote(&log),
                shell_quote(&file)
            ),
        );
        let bytes = read_with(Platform::Macos, path(tmp.path()), false, false)
            .await
            .unwrap();
        assert_eq!(bytes, GIF);
        assert_eq!(fs::read_to_string(log).unwrap().trim(), "-");
    }

    #[tokio::test]
    async fn command_failures_do_not_leak_stderr_or_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        fake(
            tmp.path(),
            "wl-paste",
            "printf 'SECRET_KEY=topsecret\\n' >&2\nexit 3",
        );
        let error = read_with(Platform::Linux, path(tmp.path()), true, false)
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("unavailable"), "{text}");
        assert!(!text.contains("SECRET_KEY") && !text.contains("topsecret"));

        let empty = tempfile::tempdir().unwrap();
        let error = read_with(Platform::Linux, path(empty.path()), true, false)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("unavailable"));
    }

    #[tokio::test]
    async fn rejects_invalid_oversized_and_slow_output() {
        let invalid = tempfile::tempdir().unwrap();
        let file = fixture(invalid.path(), b"plain text");
        fake(
            invalid.path(),
            "wl-paste",
            &format!("exec /bin/cat {}", shell_quote(&file)),
        );
        let error = read_with(Platform::Linux, path(invalid.path()), true, false)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("supported image"));

        let large = tempfile::tempdir().unwrap();
        let file = fixture(large.path(), PNG);
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(MAX_SOURCE_BYTES as u64 + 1)
            .unwrap();
        fake(
            large.path(),
            "wl-paste",
            &format!("exec /bin/cat {}", shell_quote(&file)),
        );
        let error = read_with(Platform::Linux, path(large.path()), true, false)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("64 MiB"));

        let slow = tempfile::tempdir().unwrap();
        fake(slow.path(), "wl-paste", "/bin/sleep 30");
        let started = Instant::now();
        let error = run(
            "wl-paste",
            &[],
            path(slow.path()),
            Duration::from_millis(100),
        )
        .await
        .unwrap_err();
        assert_eq!(error, Error::Timeout);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn read_path_reads_supported_regular_files_and_enforces_limits() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, bytes) in [
            ("a.png", PNG),
            ("b.jpg", JPEG),
            ("c.gif", GIF),
            ("d.webp", WEBP),
        ] {
            let file = tmp.path().join(name);
            fs::write(&file, bytes).unwrap();
            assert_eq!(read_path(&file).unwrap(), bytes);
        }

        let exact = tmp.path().join("exact.png");
        fs::write(&exact, PNG).unwrap();
        let file = File::options().write(true).open(&exact).unwrap();
        file.set_len(MAX_SOURCE_BYTES as u64).unwrap();
        assert_eq!(read_path(&exact).unwrap().len(), MAX_SOURCE_BYTES);
        file.set_len(MAX_SOURCE_BYTES as u64 + 1).unwrap();
        assert!(read_path(&exact).is_err());

        let text = tmp.path().join("text");
        fs::write(&text, b"not an image").unwrap();
        assert!(read_path(&text).is_err());
        assert!(read_path(tmp.path()).is_err());
        assert!(read_path(Path::new("/dev/null")).is_err());

        let fifo = tmp.path().join("pipe");
        if std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|status| status.success())
        {
            assert!(read_path(&fifo).is_err());
        }
    }
}
