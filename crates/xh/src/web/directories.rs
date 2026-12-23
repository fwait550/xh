//! Server-side directory listing for the Web session-creation picker.

use super::auth::Device;
use anyhow::{Context, Result, ensure};
use axum::{
    Json,
    extract::{Extension, Query},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
pub(super) struct DirectoryQuery {
    path: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct DirectoryListing {
    path: String,
    parent: Option<String>,
    directories: Vec<DirectoryEntry>,
}

#[derive(Debug, Serialize)]
struct DirectoryEntry {
    name: String,
    path: String,
}

/// `GET /api/v1/directories?path=...`
///
/// Directory browsing is a control action: view-only devices cannot inspect
/// the server filesystem.
pub(super) async fn list(
    Extension(device): Extension<Device>,
    Query(query): Query<DirectoryQuery>,
) -> Response {
    if device.view {
        return error(StatusCode::FORBIDDEN, "control device required");
    }
    match tokio::task::spawn_blocking(move || list_sync(query.path.as_deref())).await {
        Ok(Ok(listing)) => Json(listing).into_response(),
        Ok(Err(err)) => error(StatusCode::BAD_REQUEST, err),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "directory listing task failed",
        ),
    }
}

fn error(status: StatusCode, message: impl ToString) -> Response {
    (
        status,
        Json(serde_json::json!({"message": message.to_string()})),
    )
        .into_response()
}

fn list_sync(requested: Option<&str>) -> Result<DirectoryListing> {
    let requested = match requested.filter(|path| !path.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => env::home_dir().context("server home directory is unavailable")?,
    };
    ensure!(requested.is_absolute(), "path must be absolute");

    let canonical = fs::canonicalize(&requested)
        .with_context(|| format!("cannot open directory {}", requested.display()))?;
    let canonical = normalize(canonical);
    ensure!(
        fs::metadata(&canonical)
            .with_context(|| format!("cannot inspect directory {}", canonical.display()))?
            .is_dir(),
        "path is not a directory"
    );
    let path = canonical
        .to_str()
        .context("directory path is not valid UTF-8")?
        .to_owned();

    let mut directories = Vec::new();
    let entries =
        fs::read_dir(&canonical).with_context(|| format!("cannot read directory {path}"))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("cannot read directory {path}"))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let entry_path = entry.path();
        // Follow directory symlinks, but never return regular files, broken
        // links, or entries whose type cannot be determined.
        if !fs::metadata(&entry_path).is_ok_and(|metadata| metadata.is_dir()) {
            continue;
        }
        let Some(entry_text) = entry_path.to_str().map(str::to_owned) else {
            continue;
        };
        directories.push(DirectoryEntry {
            name,
            path: entry_text,
        });
    }
    directories.sort_by(|a, b| a.name.cmp(&b.name));

    let parent = canonical
        .parent()
        .filter(|parent| *parent != canonical)
        .and_then(Path::to_str)
        .map(str::to_owned);
    Ok(DirectoryListing {
        path,
        parent,
        directories,
    })
}

/// Strip the Windows verbatim prefix that `canonicalize` adds so paths exposed
/// to the browser remain in the usual `C:\...` / `\\server\share` form.
fn normalize(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn lists_only_sorted_directories_with_absolute_paths_and_parent() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("beta")).unwrap();
        fs::create_dir(root.path().join("alpha")).unwrap();
        File::create(root.path().join("note.txt")).unwrap();

        let listing = list_sync(root.path().to_str()).unwrap();
        let expected_root = normalize(fs::canonicalize(root.path()).unwrap());
        assert_eq!(listing.path, expected_root.to_str().unwrap());
        assert_eq!(
            listing.parent.as_deref(),
            expected_root.parent().and_then(Path::to_str)
        );
        let names: Vec<_> = listing
            .directories
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["alpha", "beta"]);
        for entry in &listing.directories {
            let path = Path::new(&entry.path);
            assert!(path.is_absolute());
            assert_eq!(
                path.file_name().and_then(|name| name.to_str()),
                Some(entry.name.as_str())
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn follows_directory_symlinks_but_not_files() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        symlink(target.path(), root.path().join("linked")).unwrap();
        symlink(root.path().join("missing"), root.path().join("broken")).unwrap();
        File::create(root.path().join("plain")).unwrap();
        symlink(root.path().join("plain"), root.path().join("file-link")).unwrap();

        let listing = list_sync(root.path().to_str()).unwrap();
        let names: Vec<_> = listing
            .directories
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["linked"]);
        assert_eq!(
            listing.directories[0].path,
            normalize(fs::canonicalize(root.path()).unwrap())
                .join("linked")
                .to_str()
                .unwrap()
        );
    }

    #[test]
    fn rejects_relative_and_non_directory_paths() {
        assert!(list_sync(Some("relative/path")).is_err());

        let file = tempfile::NamedTempFile::new().unwrap();
        let err = list_sync(file.path().to_str()).unwrap_err();
        assert!(format!("{err:#}").contains("not a directory"));
    }

    #[test]
    fn empty_path_uses_server_home() {
        let listing = list_sync(Some("")).unwrap();
        assert!(Path::new(&listing.path).is_absolute());
        assert!(Path::new(&listing.path).is_dir());
    }

    fn device(view: bool) -> Device {
        Device {
            id: "test-device".into(),
            name: "Test".into(),
            view,
        }
    }

    #[tokio::test]
    async fn view_only_devices_are_forbidden() {
        let response = list(
            Extension(device(true)),
            Query(DirectoryQuery { path: None }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn control_devices_receive_directory_json() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("child")).unwrap();
        let response = list(
            Extension(device(false)),
            Query(DirectoryQuery {
                path: Some(root.path().to_str().unwrap().into()),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(Path::new(value["path"].as_str().unwrap()).is_absolute());
        assert_eq!(value["directories"][0]["name"], "child");
        assert!(Path::new(value["directories"][0]["path"].as_str().unwrap()).is_absolute());
    }
}
