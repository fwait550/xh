//! A continuation holds offsets into sorted directory chunks, never paths to open.
//! Rebuild each ancestor using the same chunk boundaries and all ordinary filters.
use super::{MAX_DEPTH, MAX_ENTRIES, Search, load_gitignore};
use crate::tools::files::directory_entries;
use anyhow::{Context, Result, ensure};
use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    os::unix::fs::MetadataExt,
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
        ensure!(encoded.len() <= 16 * 1024, "invalid cursor");
        let bytes = BASE64_URL_SAFE_NO_PAD
            .decode(encoded)
            .context("invalid cursor")?;
        let cursor: Self = serde_json::from_slice(&bytes).context("invalid cursor")?;
        ensure!(
            (1..=MAX_DEPTH + 1).contains(&cursor.stack.len())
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
    fn query_key(&self, root: &File) -> Result<u64> {
        // Detect accidental reuse after changing projects, filters or the search root.
        // Authorization always happens again when opening entries, even on resume.
        let meta = root.metadata()?;
        let mut key = DefaultHasher::new();
        (
            meta.dev(),
            meta.ino(),
            meta.mtime(),
            meta.mtime_nsec(),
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

    pub(super) fn walk_dir(&mut self, dir: &File, relative: &str, depth: usize) -> Result<()> {
        if depth == 0 {
            self.key = self.query_key(dir)?;
            if let Some(cursor) = &self.resume {
                ensure!(
                    cursor.query == self.key,
                    "search changed, restart without cursor"
                );
            }
        }
        let layer = if self.include_ignored {
            None
        } else {
            load_gitignore(dir, relative, self.profile)
        };
        if let Some(rules) = layer {
            self.ignores.push((depth, rules));
        }
        let result = self.walk_chunks(dir, relative, depth);
        if self
            .ignores
            .last()
            .is_some_and(|(level, _)| *level == depth)
        {
            self.ignores.pop();
        }
        result
    }

    fn walk_chunks(&mut self, dir: &File, relative: &str, depth: usize) -> Result<()> {
        let resume = self
            .resume
            .as_ref()
            .and_then(|c| c.stack.get(depth))
            .copied();
        let mut position = resume.unwrap_or_default();
        if self
            .resume
            .as_ref()
            .is_some_and(|c| c.stack.len() == depth + 1)
        {
            self.resume = None;
        }
        loop {
            let replay = position.size > 0;
            if !replay {
                position.size = MAX_ENTRIES.saturating_sub(self.entries);
                if position.size == 0 {
                    self.stack.push(position);
                    self.budget_stop();
                    self.stack.pop();
                    return Ok(());
                }
            }
            let Ok(chunk) = directory_entries(dir, position.start, position.size) else {
                self.skips.unreadable += 1;
                return Ok(());
            };
            if replay {
                ensure!(position.slot < chunk.names.len(), "stale cursor");
            } else {
                self.entries += chunk.scanned;
            }
            self.skips.unreadable += chunk.unreadable;
            for (index, entry) in chunk.names.iter().enumerate().skip(position.slot) {
                position.slot = index;
                self.stack.push(position);
                if replay && self.entries == MAX_ENTRIES {
                    self.budget_stop();
                } else {
                    if replay {
                        self.entries += 1;
                    }
                    let name = entry.strip_suffix('/');
                    self.process_entry(
                        dir,
                        relative,
                        depth,
                        name.unwrap_or(entry),
                        name.is_some(),
                    )?;
                    ensure!(self.resume.is_none() || self.stop, "stale cursor");
                }
                self.stack.pop();
                if self.stop {
                    return Ok(());
                }
            }
            if !chunk.truncated {
                return Ok(());
            }
            position = Position {
                start: position.start + chunk.scanned,
                ..Default::default()
            };
        }
    }
}
