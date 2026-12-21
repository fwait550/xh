//! Local Windows filesystem handles shared by workspaces, file tools and images.
use anyhow::{Context, Result, ensure};
use std::{
    fs::File,
    os::windows::fs::OpenOptionsExt,
    path::{Component, Path, PathBuf, Prefix},
};
use winx::winapi_util::file::{information, typ};

const REPARSE_POINT: u64 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const SHARE_READ_WRITE: u32 = 3;

pub(crate) fn id(file: &File) -> Result<(u64, u64)> {
    let info = information(file)?;
    Ok((info.volume_serial_number(), info.file_index()))
}

pub(crate) fn path(file: &File) -> Result<PathBuf> {
    Ok(winx::file::get_file_path(file)?)
}

pub(crate) fn drive_root(path: &Path) -> Result<PathBuf> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        anyhow::bail!("expected an absolute local drive path")
    };
    ensure!(
        matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            && matches!(parts.next(), Some(Component::RootDir)),
        "expected an absolute local drive path"
    );
    let mut root = PathBuf::from(prefix.as_os_str());
    root.push(r"\");
    Ok(root)
}

pub(crate) fn valid_name(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || name.chars().any(char::is_control)
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|s| s.chars().count() == 1 && "0123456789¹²³".contains(s))
}

// Pin a directory against rename while resolving a child. Never follow a
// junction or symlink, even when its target is an ordinary file.
fn handle(p: &Path, directory: bool) -> Result<File> {
    let mut options = File::options();
    options
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS);
    if directory {
        options.share_mode(SHARE_READ_WRITE);
    }
    let file = options.open(p)?;
    let info = information(&file)?;
    let meta = file.metadata()?;
    ensure!(
        typ(&file)?.is_disk() && info.file_attributes() & REPARSE_POINT == 0,
        "reparse points and special files are not supported"
    );
    ensure!(
        meta.is_dir() || !directory && meta.is_file() && info.number_of_links() == 1,
        "expected a directory or single-link regular file"
    );
    Ok(file)
}

pub(crate) fn open_child(parent: &File, name: &str, directory: bool) -> Result<File> {
    ensure!(valid_name(name), "invalid Windows path component");
    let p = path(parent)?.join(name);
    let file = handle(&p, directory)?;
    // Do not allow a short DOS alias to bypass protected component checks.
    let canonical = path(&file)?;
    ensure!(
        canonical
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|actual| actual.eq_ignore_ascii_case(name)),
        "ambiguous Windows filename"
    );
    Ok(file)
}

pub(crate) fn missing(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some_and(|err| {
        matches!(
            err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        )
    })
}

pub(crate) fn open_dir(path: &Path) -> Result<File> {
    handle(path, true)
}

pub(crate) fn open_file(input: &Path) -> Result<File> {
    let absolute = std::path::absolute(input)?;
    let mut current = open_dir(&drive_root(&absolute)?)?;
    let mut rest = absolute.components().skip(2).peekable();
    while let Some(component) = rest.next() {
        let Component::Normal(piece) = component else {
            anyhow::bail!("invalid image path")
        };
        current = open_child(
            &current,
            piece.to_str().context("invalid image filename")?,
            rest.peek().is_some(),
        )?;
    }
    ensure!(current.metadata()?.is_file(), "expected an image file");
    Ok(current)
}
