//! Track shell startup file metadata so cached environment snapshots expire.
use super::Kind;
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const BASH_SYSTEM: [&str; 3] = ["/etc/profile", "/etc/bashrc", "/etc/bash.bashrc"];
const BASH_HOME: [&str; 4] = [".bash_profile", ".bash_login", ".profile", ".bashrc"];
const ZSH_SYSTEM: [&str; 4] = ["zshenv", "zprofile", "zshrc", "zlogin"];
const ZSH_HOME: [&str; 4] = [".zshenv", ".zprofile", ".zshrc", ".zlogin"];

#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    identity: (u64, u64),
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn stamp(path: &Path) -> Option<Stamp> {
    let m = fs::metadata(path).ok()?;
    Some(Stamp {
        identity: (m.dev(), m.ino()),
        size: m.size(),
        modified: (m.mtime(), m.mtime_nsec()),
        changed: (m.ctime(), m.ctime_nsec()),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct StartupFiles {
    entries: Vec<(Option<Stamp>, PathBuf)>,
}

impl StartupFiles {
    pub(super) fn inspect(
        kind: Kind,
        home: &Path,
        initial: Option<&Path>,
        loaded: Option<&Path>,
    ) -> Self {
        let mut paths = BTreeSet::new();
        let custom = [initial, loaded]
            .into_iter()
            .flatten()
            .filter(|path| path.is_absolute());
        match kind {
            Kind::Sh => {}
            Kind::Bash => {
                paths.extend(BASH_SYSTEM.map(PathBuf::from));
                paths.extend(BASH_HOME.map(|name| home.join(name)));
                paths.extend(custom.map(Path::to_owned));
            }
            Kind::Zsh => {
                for dir in ["/etc", "/etc/zsh"] {
                    paths.extend(ZSH_SYSTEM.map(|name| Path::new(dir).join(name)));
                }
                for dir in std::iter::once(home).chain(custom) {
                    paths.extend(ZSH_HOME.map(|name| dir.join(name)));
                }
            }
        }
        let entries = paths.into_iter().map(|path| (stamp(&path), path)).collect();
        Self { entries }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn tracks_creation_modification_replacement_and_deletion() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let snap = || StartupFiles::inspect(Kind::Bash, home.path(), None, None);
        let before = snap();
        fs::write(home.path().join("notes.txt"), "unrelated")?;
        assert_eq!(before, snap());
        let file = home.path().join(".bashrc");
        fs::write(&file, "a")?;
        let created = snap();
        assert_ne!(before, created);
        fs::write(&file, "changed")?;
        let modified = snap();
        assert_ne!(created, modified);
        fs::write(home.path().join("tmp"), "changed")?;
        fs::rename(home.path().join("tmp"), &file)?;
        let replaced = snap();
        assert_ne!(modified, replaced);
        fs::remove_file(&file)?;
        assert_ne!(replaced, snap());
        assert_eq!(before, snap());
        Ok(())
    }

    #[test]
    fn tracks_home_initial_and_rewritten_zdotdir() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path().join("home");
        let zdotdir = root.path().join("zdotdir");
        let loaded = root.path().join("loaded");
        for dir in [&home, &zdotdir, &loaded] {
            fs::create_dir_all(dir)?;
        }
        let inspect = |a, b| StartupFiles::inspect(Kind::Zsh, &home, a, b);
        let before = inspect(Some(zdotdir.as_path()), Some(loaded.as_path()));
        for dir in [&home, &zdotdir, &loaded] {
            let zshrc = dir.join(".zshrc");
            assert!(before.entries.iter().any(|(_, path)| path == &zshrc));
        }
        let relative = inspect(Some(Path::new("rel")), Some(Path::new("./rel")));
        assert!(relative.entries.iter().all(|(_, path)| path.is_absolute()));
        fs::write(loaded.join(".zshenv"), "a")?;
        let after = inspect(Some(zdotdir.as_path()), Some(loaded.as_path()));
        assert_ne!(before, after);
        Ok(())
    }
}
