//! All explicit file tool paths use the same session-relative resolution.
use crate::protocol::Workspace;
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

pub(super) fn resolve(ws: &Workspace, input: &str) -> Result<PathBuf> {
    let input = input.strip_prefix('@').unwrap_or(input);
    ensure!(!input.is_empty(), "expected a path");
    if input.starts_with("file://") {
        return reqwest::Url::parse(input)?
            .to_file_path()
            .ok()
            .context("invalid file URL");
    }
    let path = Path::new(input);
    if let Ok(rest) = path.strip_prefix("~") {
        let home = std::env::home_dir().context("home directory unavailable")?;
        return Ok(home.join(rest));
    }
    // Let the filesystem resolve links and parent components in traversal order.
    Ok(ws.root.join(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolMode;

    #[test]
    fn supports_home_references_and_file_urls() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let ws = Workspace::at(tmp.path().canonicalize()?, ToolMode::Read)?;
        let file = ws.root.join("my file");
        assert_eq!(resolve(&ws, "@my file")?, file);
        assert_eq!(resolve(&ws, "./@literal")?, ws.root.join("@literal"));
        if let Some(home) = std::env::home_dir() {
            assert_eq!(resolve(&ws, "~")?, home);
            assert_eq!(resolve(&ws, "@~/.config/app")?, home.join(".config/app"));
        }
        let url = reqwest::Url::from_file_path(&file).unwrap();
        assert_eq!(resolve(&ws, url.as_str())?, file);
        Ok(())
    }
}
