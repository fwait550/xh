//! A continuation holds offsets into sorted directory chunks, never paths to open.
//! Rebuild each ancestor using the same chunk boundaries and all ordinary filters.
use super::{MAX_ENTRIES, Search, load_gitignore};
use crate::tools::files::{DirectoryEntries, check_cancelled, directory_entries, open_read};
use anyhow::{Context, Result, ensure};
use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
pub(super) struct Position {
    start: usize,
    size: usize,
    slot: usize,
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Cursor {
    query: u64,
    stack: Vec<Position>,
    pub seen: usize,
    pub lines: usize,
    pub files: usize,
}

impl Cursor {
    pub fn encode(&self) -> String {
        BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).expect("numeric cursor"))
    }

    pub fn decode(encoded: &str) -> Result<Self> {
        // Deep trees can have thousands of directory positions in a checkpoint.
        ensure!(encoded.len() <= 192 * 1024, "invalid cursor");
        let bytes = BASE64_URL_SAFE_NO_PAD
            .decode(encoded)
            .context("invalid cursor")?;
        let cursor: Self = serde_json::from_slice(&bytes).context("invalid cursor")?;
        ensure!(
            !cursor.stack.is_empty()
                && cursor
                    .stack
                    .iter()
                    .all(|f| f.start <= 10_000_000 && f.slot <= f.size && f.size <= MAX_ENTRIES)
                && [cursor.seen, cursor.lines, cursor.files]
                    .iter()
                    .all(|n| *n < usize::MAX / 2),
            "invalid cursor"
        );
        Ok(cursor)
    }
}

impl Search {
    fn query_key(&self, root: &Path) -> Result<u64> {
        // Detect accidental reuse after changing projects, filters or the search root.
        let meta = std::fs::metadata(root)?;
        let identity = open_read(root)
            .ok()
            .and_then(|file| super::super::identity(&file).ok());
        let mut key = DefaultHasher::new();
        (
            identity,
            root,
            meta.modified()?,
            &self.display_root,
            self.mode,
            self.case_insensitive,
            self.include_ignored,
            self.filter.as_ref().map(|f| &f.source),
            self.exclude.as_ref().map(|f| &f.source),
            self.grep
                .as_ref()
                .map(|g| (g.pattern.as_str(), g.context_lines)),
        )
            .hash(&mut key);
        Ok(key.finish())
    }

    pub(super) fn checkpoint(&mut self) {
        // Count mode may keep scanning after a page filled. Save the first
        // unreported file so a later scan limit cannot strand any results.
        if self.checkpoint.is_none() {
            self.checkpoint = Some(Cursor {
                query: self.key,
                stack: self.stack.clone(),
                seen: self.results.seen,
                files: self.results.matched_files,
                lines: self.results.matched_lines,
            });
        }
    }

    pub(super) fn budget_stop(&mut self) {
        self.checkpoint();
        self.scan_truncated = true;
        self.stop = true;
    }

    pub(super) fn walk_dir(&mut self, dir: &Path, relative: &str, depth: usize) -> Result<()> {
        if depth == 0 {
            self.key = self.query_key(dir)?;
            if let Some(cursor) = &self.resume {
                ensure!(
                    cursor.query == self.key,
                    "search changed, restart without cursor"
                );
            }
        }
        let mut frames =
            vec![self.enter_frame(dir.to_path_buf(), relative.to_owned(), depth, false)];
        while let Some(mut frame) = frames.pop() {
            check_cancelled()?;
            if self.stop {
                break;
            }
            if let Some(next) = self.advance_frame(&mut frame)? {
                frames.push(frame);
                frames.push(next);
            }
        }
        Ok(())
    }

    fn enter_frame(
        &mut self,
        dir: PathBuf,
        relative: String,
        depth: usize,
        pop_parent: bool,
    ) -> WalkFrame {
        let rules = if self.include_ignored {
            None
        } else {
            load_gitignore(&dir, &relative)
        };
        let ignore_pushed = if let Some(rules) = rules {
            self.ignores.push((depth, rules));
            true
        } else {
            false
        };
        let resume = self
            .resume
            .as_ref()
            .and_then(|c| c.stack.get(depth))
            .copied();
        let position = resume.unwrap_or_default();
        if self
            .resume
            .as_ref()
            .is_some_and(|c| c.stack.len() == depth + 1)
        {
            self.resume = None;
        }
        let replay = position.size > 0;
        WalkFrame {
            dir,
            relative,
            depth,
            position,
            chunk: None,
            next: position.slot,
            replay,
            pop_parent,
            ignore_pushed,
        }
    }

    fn exit_frame(&mut self, frame: &WalkFrame) -> Result<()> {
        if frame.ignore_pushed {
            self.ignores.pop();
        }
        if frame.pop_parent {
            ensure!(self.resume.is_none() || self.stop, "stale cursor");
            self.stack.pop();
        }
        Ok(())
    }

    fn advance_frame(&mut self, frame: &mut WalkFrame) -> Result<Option<WalkFrame>> {
        loop {
            if frame.chunk.is_none() {
                if !frame.replay {
                    frame.position.size = MAX_ENTRIES.saturating_sub(self.entries);
                    frame.position.slot = 0;
                    frame.next = 0;
                    if frame.position.size == 0 {
                        self.stack.push(frame.position);
                        self.budget_stop();
                        self.stack.pop();
                        self.exit_frame(frame)?;
                        return Ok(None);
                    }
                }
                let chunk = match directory_entries(
                    &frame.dir,
                    frame.position.start,
                    frame.position.size,
                    true,
                ) {
                    Ok(chunk) => chunk,
                    Err(_) => {
                        self.skips.unreadable += 1;
                        self.exit_frame(frame)?;
                        return Ok(None);
                    }
                };
                if frame.replay {
                    ensure!(frame.position.slot < chunk.names.len(), "stale cursor");
                } else {
                    self.entries += chunk.scanned;
                }
                self.skips.unreadable += chunk.unreadable;
                frame.next = frame.position.slot;
                frame.chunk = Some(chunk);
            }
            let exhausted = {
                let chunk = frame.chunk.as_ref().expect("chunk");
                frame.next >= chunk.names.len()
            };
            if exhausted {
                let chunk = frame.chunk.take().expect("chunk");
                if chunk.truncated {
                    frame.position = Position {
                        start: frame.position.start + chunk.scanned,
                        ..Default::default()
                    };
                    frame.replay = false;
                    continue;
                }
                self.exit_frame(frame)?;
                return Ok(None);
            }
            let (index, name, is_dir) = {
                let chunk = frame.chunk.as_ref().expect("chunk");
                let index = frame.next;
                frame.next += 1;
                let entry = &chunk.names[index];
                let (name, is_dir) = match entry.strip_suffix('/') {
                    Some(name) => (name, true),
                    None => (entry.as_str(), false),
                };
                (index, name.to_owned(), is_dir)
            };
            frame.position.slot = index;
            self.stack.push(frame.position);
            if frame.replay && self.entries == MAX_ENTRIES {
                self.budget_stop();
                self.stack.pop();
                self.exit_frame(frame)?;
                return Ok(None);
            }
            if frame.replay {
                self.entries += 1;
            }
            let child =
                self.process_entry(&frame.dir, &frame.relative, frame.depth, &name, is_dir)?;
            if let Some((dir, relative, depth)) = child {
                return Ok(Some(self.enter_frame(dir, relative, depth, true)));
            }
            self.stack.pop();
            ensure!(self.resume.is_none() || self.stop, "stale cursor");
            if self.stop {
                self.exit_frame(frame)?;
                return Ok(None);
            }
        }
    }
}

struct WalkFrame {
    dir: PathBuf,
    relative: String,
    depth: usize,
    position: Position,
    chunk: Option<DirectoryEntries>,
    next: usize,
    replay: bool,
    pop_parent: bool,
    ignore_pushed: bool,
}
