//! Read images and transfer text without exposing clipboard contents in command arguments.
use crate::{
    protocol::ImageData,
    raster::{MAX_SOURCE_BYTES, Raster},
    tools::{Group, image_mime},
};
use anyhow::{Result, anyhow, bail, ensure};
#[cfg(not(target_os = "windows"))]
use rustix::fs::{Mode, OFlags, open};
use std::{ffi::OsStr, fs::File, io::Read, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

const TIMEOUT: Duration = Duration::from_secs(8);
const TEXT_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const MAX_TEXT_PASTE_BYTES: usize = 2 * 1024 * 1024;
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

const POWERSHELL: &str = "powershell.exe";
const TEXT_COPY_SCRIPT: &str = "$ErrorActionPreference='Stop';Add-Type -AssemblyName System.Windows.Forms;$in=[Console]::OpenStandardInput();$reader=[IO.StreamReader]::new($in,[Text.UTF8Encoding]::new($false),$false);$text=$reader.ReadToEnd();if($text.Length -eq 0){[Windows.Forms.Clipboard]::Clear()}else{[Windows.Forms.Clipboard]::SetText($text)}";
const TEXT_READ_SCRIPT: &str = "$ErrorActionPreference='Stop';Add-Type -AssemblyName System.Windows.Forms;$text=[Windows.Forms.Clipboard]::GetText();if([string]::IsNullOrEmpty($text)){exit 1};$bytes=[Text.Encoding]::UTF8.GetBytes($text);$out=[Console]::OpenStandardOutput();$out.Write($bytes,0,$bytes.Length);$out.Flush()";
const IMAGE_READ_SCRIPT: &str = "$ErrorActionPreference='Stop';Add-Type -AssemblyName System.Windows.Forms;Add-Type -AssemblyName System.Drawing;$image=[Windows.Forms.Clipboard]::GetImage();if($null -eq $image){exit 1};$stream=[IO.MemoryStream]::new();$image.Save($stream,[Drawing.Imaging.ImageFormat]::Png);$bytes=$stream.ToArray();$out=[Console]::OpenStandardOutput();$out.Write($bytes,0,$bytes.Length);$out.Flush()";

const TEXT_COPY_ARGS: &[&str] = &[
    "-NoLogo",
    "-NoProfile",
    "-NonInteractive",
    "-STA",
    "-Command",
    TEXT_COPY_SCRIPT,
];
const TEXT_READ_ARGS: &[&str] = &[
    "-NoLogo",
    "-NoProfile",
    "-NonInteractive",
    "-STA",
    "-Command",
    TEXT_READ_SCRIPT,
];
const IMAGE_READ_ARGS: &[&str] = &[
    "-NoLogo",
    "-NoProfile",
    "-NonInteractive",
    "-STA",
    "-Command",
    IMAGE_READ_SCRIPT,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    Linux,
    Windows,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Wayland,
    X11,
    Windows,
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
        tokio::task::spawn_blocking(move || match source {
            Self::File(path) => ImageData::with_preview(&read_path(&path)?),
            Self::Terminal(bytes) => ImageData::with_preview(&bytes),
            Self::DataUrl(url) => ImageData::url_with_preview(&url),
            Self::Clipboard => bail!("clipboard not read"),
        })
        .await
        .map_err(|_| anyhow!("Could not prepare image"))?
    }
}

/// Only a desktop helper can confirm a native copy. Remote clients and
/// local clients without a usable helper send an OSC 52 request instead.
pub(crate) async fn copy_text(text: &str, primary: bool) -> bool {
    match platform() {
        Platform::Windows => write_clipboard(POWERSHELL, TEXT_COPY_ARGS, text, TIMEOUT).await,
        Platform::Linux => {
            let wl_args: &[&str] = if primary {
                &["--primary", "--type", "text/plain;charset=utf-8"]
            } else {
                &["--type", "text/plain;charset=utf-8"]
            };
            if env_set("WAYLAND_DISPLAY")
                && write_clipboard("wl-copy", wl_args, text, TEXT_TIMEOUT).await
            {
                return true;
            }
            let selection = if primary { "primary" } else { "clipboard" };
            let xsel = if primary { "--primary" } else { "--clipboard" };
            env_set("DISPLAY")
                && (write_clipboard(
                    "xclip",
                    &["-selection", selection, "-in"],
                    text,
                    TEXT_TIMEOUT,
                )
                .await
                    || write_clipboard("xsel", &[xsel, "--input"], text, TEXT_TIMEOUT).await)
        }
    }
}

async fn write_clipboard(program: &str, args: &[&str], text: &str, deadline: Duration) -> bool {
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
    matches!(timeout(deadline, write).await, Ok(Ok(status)) if status.success())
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
    if cfg!(target_os = "windows") {
        Platform::Windows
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
        let (program, args, deadline): (_, &[&str], _) = match backend {
            Backend::Wayland => (
                "wl-paste",
                &["--no-newline", "--type", "text"],
                TEXT_TIMEOUT,
            ),
            Backend::X11 => (
                "xclip",
                &["-selection", "clipboard", "-t", "UTF8_STRING", "-o"],
                TEXT_TIMEOUT,
            ),
            Backend::Windows => (POWERSHELL, TEXT_READ_ARGS, TIMEOUT),
        };
        match read_output(program, args, path, deadline, MAX_TEXT_PASTE_BYTES).await {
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
#[cfg(not(target_os = "windows"))]
fn read_path(path: &Path) -> Result<Vec<u8>> {
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| anyhow!("cannot open image path"))?;
    read_image_file(File::from(fd))
}

/// Windows opens the path without the Unix link checks.
#[cfg(target_os = "windows")]
fn read_path(path: &Path) -> Result<Vec<u8>> {
    let file = crate::winfs::open_file(path).map_err(|_| anyhow!("cannot open image path"))?;
    read_image_file(file)
}

fn read_image_file(file: File) -> Result<Vec<u8>> {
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
        (Platform::Windows, _, _) => &[Backend::Windows],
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
        Backend::Windows => run(POWERSHELL, IMAGE_READ_ARGS, path, TIMEOUT).await,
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
    use std::{fs, path::Path};
    #[cfg(unix)]
    use std::{os::unix::fs::PermissionsExt, path::PathBuf, time::Instant};

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture";
    const JPEG: &[u8] = b"\xff\xd8\xff\xe0fixture";
    const GIF: &[u8] = b"GIF89afixture";
    const WEBP: &[u8] = b"RIFF\x10\x00\x00\x00WEBPfixture";

    #[test]
    fn platform_backends_keep_linux_ssh_and_windows_paths() {
        assert_eq!(
            platform(),
            if cfg!(target_os = "windows") {
                Platform::Windows
            } else {
                Platform::Linux
            }
        );
        assert_eq!(backends(Platform::Linux, true, false), &[Backend::Wayland]);
        assert_eq!(backends(Platform::Linux, false, true), &[Backend::X11]);
        assert_eq!(
            backends(Platform::Linux, false, false),
            &[Backend::Wayland, Backend::X11]
        );
        assert_eq!(
            backends(Platform::Linux, true, true),
            &[Backend::Wayland, Backend::X11]
        );
        assert_eq!(
            backends(Platform::Windows, false, false),
            &[Backend::Windows]
        );
        assert_eq!(backends(Platform::Windows, true, true), &[Backend::Windows]);
    }

    #[test]
    fn windows_helpers_use_fixed_noninteractive_utf8_powershell_scripts() {
        assert_eq!(POWERSHELL, "powershell.exe");
        for args in [TEXT_COPY_ARGS, TEXT_READ_ARGS, IMAGE_READ_ARGS] {
            assert_eq!(args.len(), 6);
            for (index, flag) in [
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-STA",
                "-Command",
            ]
            .into_iter()
            .enumerate()
            {
                assert_eq!(args[index], flag);
            }
        }
        assert!(TEXT_COPY_SCRIPT.contains("OpenStandardInput"));
        assert!(TEXT_COPY_SCRIPT.contains("UTF8Encoding"));
        assert!(TEXT_COPY_SCRIPT.contains("SetText"));
        assert!(TEXT_READ_SCRIPT.contains("GetText"));
        assert!(TEXT_READ_SCRIPT.contains("UTF8"));
        assert!(TEXT_READ_SCRIPT.contains("OpenStandardOutput"));
        assert!(IMAGE_READ_SCRIPT.contains("GetImage"));
        assert!(IMAGE_READ_SCRIPT.contains("ImageFormat]::Png"));
        assert!(IMAGE_READ_SCRIPT.contains("OpenStandardOutput"));
    }

    #[cfg(unix)]
    fn shell_quote(path: &Path) -> String {
        format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
    }

    #[cfg(unix)]
    fn fake(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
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
        assert!(write_clipboard(program, &[], text, TEXT_TIMEOUT).await);
        assert_eq!(fs::read_to_string(received).unwrap(), text);
        assert!(!write_clipboard(program, &["bad"], text, TEXT_TIMEOUT).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn windows_writer_sends_only_stdin_with_fixed_powershell_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let received = dir.path().join("selected");
        let expected = dir.path().join("expected");
        fs::write(&expected, TEXT_COPY_SCRIPT).unwrap();
        let program = dir.path().join(POWERSHELL);
        fake(
            dir.path(),
            POWERSHELL,
            &format!(
                r#"[ "$#" -eq 6 ] && [ "$1" = "-NoLogo" ] && [ "$2" = "-NoProfile" ] && [ "$3" = "-NonInteractive" ] && [ "$4" = "-STA" ] && [ "$5" = "-Command" ] && [ "$6" = "$(/bin/cat {})" ] || exit 1
/bin/cat > {}"#,
                shell_quote(&expected),
                shell_quote(&received)
            ),
        );
        let text = "选中内容\n  $HOME && 'literal'";
        let program = program.to_str().unwrap();
        assert!(write_clipboard(program, TEXT_COPY_ARGS, text, TIMEOUT).await);
        assert_eq!(fs::read_to_string(received).unwrap(), text);
        assert!(!write_clipboard(program, &["bad"], text, TIMEOUT).await);
        assert!(!write_clipboard("missing-powershell", TEXT_COPY_ARGS, text, TIMEOUT).await);
    }

    #[cfg(unix)]
    fn fixture(dir: &Path, bytes: &[u8]) -> PathBuf {
        let path = dir.join("fixture");
        fs::write(&path, bytes).unwrap();
        path
    }

    #[cfg(unix)]
    fn path(dir: &Path) -> Option<&OsStr> {
        Some(dir.as_os_str())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn text_helpers_are_explicit_bounded_and_do_not_disclose_contents() {
        for (backend, program, args) in [
            (Backend::Wayland, "wl-paste", "--no-newline --type text"),
            (
                Backend::X11,
                "xclip",
                "-selection clipboard -t UTF8_STRING -o",
            ),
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

    #[cfg(unix)]
    #[tokio::test]
    async fn windows_text_helper_uses_fixed_script_and_preserves_utf8_and_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let path = path(tmp.path());
        let expected = tmp.path().join("expected");
        fs::write(&expected, TEXT_READ_SCRIPT).unwrap();
        let text = "内容\n  preserved\n";
        let file = fixture(tmp.path(), text.as_bytes());
        fake(
            tmp.path(),
            POWERSHELL,
            &format!(
                r#"[ "$#" -eq 6 ] && [ "$1" = "-NoLogo" ] && [ "$2" = "-NoProfile" ] && [ "$3" = "-NonInteractive" ] && [ "$4" = "-STA" ] && [ "$5" = "-Command" ] && [ "$6" = "$(/bin/cat {})" ] || exit 1
exec /bin/cat {}"#,
                shell_quote(&expected),
                shell_quote(&file)
            ),
        );
        assert_eq!(
            read_text_with(&[Backend::Windows], path)
                .await
                .unwrap()
                .as_deref(),
            Some(text)
        );
        fs::write(&file, b"private\xff").unwrap();
        let error = read_text_with(&[Backend::Windows], path)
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
        let error = read_text_with(&[Backend::Windows], path)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("2 MiB") && !error.contains("private"));
        fake(tmp.path(), POWERSHELL, "exit 1");
        assert!(
            read_text_with(&[Backend::Windows], path)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[tokio::test]
    async fn windows_reads_png_from_fixed_powershell_script() {
        let tmp = tempfile::tempdir().unwrap();
        let expected = tmp.path().join("expected");
        fs::write(&expected, IMAGE_READ_SCRIPT).unwrap();
        let file = fixture(tmp.path(), PNG);
        fake(
            tmp.path(),
            POWERSHELL,
            &format!(
                r#"[ "$#" -eq 6 ] && [ "$1" = "-NoLogo" ] && [ "$2" = "-NoProfile" ] && [ "$3" = "-NonInteractive" ] && [ "$4" = "-STA" ] && [ "$5" = "-Command" ] && [ "$6" = "$(/bin/cat {})" ] || exit 1
exec /bin/cat {}"#,
                shell_quote(&expected),
                shell_quote(&file)
            ),
        );
        let bytes = read_with(Platform::Windows, path(tmp.path()), false, false)
            .await
            .unwrap();
        assert_eq!(bytes, PNG);

        fs::write(&file, b"plain text").unwrap();
        let error = read_with(Platform::Windows, path(tmp.path()), false, false)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("supported image"));

        fake(tmp.path(), POWERSHELL, "exit 1");
        let error = read_with(Platform::Windows, path(tmp.path()), false, false)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("unavailable"));
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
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
