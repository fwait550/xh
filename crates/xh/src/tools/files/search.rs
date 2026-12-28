//! Bounded file search for glob and grep.
use super::MAX_CONTEXT_LINES;
use anyhow::{Context, Result, bail, ensure};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::{Regex, RegexBuilder};
mod walk;
use std::{
    collections::VecDeque,
    ffi::OsStr,
    io::Read,
    ops::Range,
    path::{Component, Path, PathBuf},
};
use walk::{Cursor, Position};

const MAX_ENTRIES: usize = 20_000;
const MAX_FILES: usize = 2_000;
const MAX_SCAN_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PATTERN: usize = 4096;
const MAX_LINE: usize = 4 * 1024;
const MAX_IGNORE_FILE: u64 = 256 * 1024;
const DEFAULT_LIMIT: usize = super::MAX_LINES;
const ELLIPSIS: &str = "...";
const LINE_TRUNCATED: &str = " [line truncated]";

#[derive(Debug, Clone, Copy)]
pub(super) enum Query<'a> {
    Glob {
        pattern: &'a str,
    },
    Grep {
        pattern: &'a str,
        include: Option<&'a str>,
        context_lines: usize,
        case_insensitive: bool,
        regex: bool,
    },
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Options<'a> {
    pub include_ignored: bool,
    pub exclude: Option<&'a str>,
    pub mode: &'a str,
    pub offset: usize,
    pub limit: usize,
    pub cursor: Option<&'a str>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Self {
            include_ignored: false,
            exclude: None,
            mode: "matches",
            offset: 0,
            limit: DEFAULT_LIMIT,
            cursor: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
enum Mode {
    #[default]
    Matches,
    Files,
    Count,
}

fn parse_mode(glob: bool, mode: &str) -> Result<Mode> {
    if glob {
        match mode {
            "matches" => Ok(Mode::Matches),
            "count" => Ok(Mode::Count),
            other => bail!("unsupported glob mode '{other}'; expected matches or count"),
        }
    } else {
        match mode {
            "matches" => Ok(Mode::Matches),
            "files_with_matches" => Ok(Mode::Files),
            "count" => Ok(Mode::Count),
            other => bail!(
                "unsupported grep mode '{other}'; expected matches, files_with_matches or count"
            ),
        }
    }
}

struct GlobFilter {
    source: String,
    matcher: GlobSet,
    has_slash: bool,
}

impl GlobFilter {
    fn new(pattern: &str) -> Result<Self> {
        ensure!(!pattern.is_empty(), "empty glob pattern");
        ensure!(pattern.len() <= MAX_PATTERN, "glob pattern too long");
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .context("invalid glob pattern")?;
        let matcher = GlobSetBuilder::new()
            .add(glob)
            .build()
            .context("glob pattern too complex")?;
        Ok(Self {
            source: pattern.to_owned(),
            matcher,
            has_slash: pattern.contains('/'),
        })
    }

    fn is_match(&self, relative: &str, basename: &str) -> bool {
        if self.has_slash {
            self.matcher.is_match(relative)
        } else {
            self.matcher.is_match(basename)
        }
    }

    fn excludes(&self, relative: &str, basename: &str, is_dir: bool) -> bool {
        if self.is_match(relative, basename) {
            return true;
        }
        if is_dir && self.has_slash {
            let with_slash = format!("{relative}/");
            return self.matcher.is_match(with_slash);
        }
        false
    }
}

struct Grep {
    pattern: Regex,
    context_lines: usize,
}

fn format_line(path: &str, number: usize, line: &str, matched: Option<Range<usize>>) -> String {
    // Use grep's conventional separators so a model can distinguish context.
    let sep = if matched.is_some() { ':' } else { '-' };
    let prefix = format!("{path}{sep}{number}{sep}");
    if line.len() <= MAX_LINE {
        return prefix + line;
    }
    let range = matched.unwrap_or(0..0);
    let budget = MAX_LINE - LINE_TRUNCATED.len() - 2 * ELLIPSIS.len();
    // Center the first match, reusing spare space at either edge. For a match
    // larger than the entire budget, keep the beginning of that match.
    let left = budget.saturating_sub(range.len()) / 2;
    let start = line.ceil_char_boundary(range.start.saturating_sub(left).min(line.len() - budget));
    let end = line.floor_char_boundary(start + budget);
    let head = if start > 0 { ELLIPSIS } else { "" };
    let tail = if end < line.len() { ELLIPSIS } else { "" };
    format!("{prefix}{head}{}{tail}{LINE_TRUNCATED}", &line[start..end])
}

#[derive(Default)]
struct Results {
    text: String,
    lines_out: usize,
    seen: usize,
    matched_lines: usize,
    matched_files: usize,
    emitted: usize,
    clipped: bool,
    context_dropped: bool,
}

impl Results {
    fn from_cursor(cursor: Option<&Cursor>, mode: Mode) -> Self {
        let mut results = Self::default();
        if let Some(cursor) = cursor {
            results.seen = cursor.seen;
            // List previews count the actual page. Only count mode reports
            // totals for the whole scan, including earlier continuations.
            if mode == Mode::Count {
                results.matched_lines = cursor.lines;
                results.matched_files = cursor.files;
            }
        }
        results
    }

    fn try_push_line(&mut self, line: &str) -> bool {
        if self.lines_out >= super::MAX_LINES || self.text.len() + line.len() + 1 > super::MAX_TEXT
        {
            return false;
        }
        self.text.push_str(line);
        self.text.push('\n');
        self.lines_out += 1;
        true
    }

    fn try_push_context(&mut self, line: &str) -> bool {
        if self.try_push_line(line) {
            return true;
        }
        self.context_dropped = true;
        false
    }

    fn emit_match(
        &mut self,
        contexts: impl DoubleEndedIterator<Item = String>,
        matched: &str,
    ) -> bool {
        if self.lines_out >= super::MAX_LINES
            || self.text.len() + matched.len() + 1 > super::MAX_TEXT
        {
            return false;
        }
        let mut bytes = self.text.len() + matched.len() + 1;
        let lines = self.lines_out + 1;
        let mut kept = Vec::new();
        let mut dropped = false;
        // Reserve a complete match before taking context, nearest first.
        for context in contexts.rev() {
            if lines + kept.len() >= super::MAX_LINES || bytes + context.len() + 1 > super::MAX_TEXT
            {
                dropped = true;
                break;
            }
            bytes += context.len() + 1;
            kept.push(context);
        }
        for context in kept.iter().rev() {
            self.text.push_str(context);
            self.text.push('\n');
            self.lines_out += 1;
        }
        self.text.push_str(matched);
        self.text.push('\n');
        self.lines_out += 1;
        if dropped {
            self.context_dropped = true;
        }
        true
    }
}

#[derive(Default)]
struct Skips {
    binary: usize,
    oversized: usize,
    unreadable: usize,
}

impl Skips {
    fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.binary > 0 {
            parts.push(format!("{} binary", self.binary));
        }
        if self.oversized > 0 {
            parts.push(format!("{} oversized", self.oversized));
        }
        if self.unreadable > 0 {
            parts.push(format!("{} unreadable", self.unreadable));
        }
        (!parts.is_empty()).then(|| format!("[skipped: {}]", parts.join(", ")))
    }
}

fn load_gitignore(dir: &Path, relative: &str) -> Option<Gitignore> {
    let path = dir.join(".gitignore");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_IGNORE_FILE {
        return None;
    }
    let mut file = super::open_read(&path).ok()?;
    let mut data = Vec::new();
    file.by_ref()
        .take(MAX_IGNORE_FILE + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 > MAX_IGNORE_FILE {
        return None;
    }
    let text = String::from_utf8_lossy(&data);
    let root = if relative.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(relative)
    };
    let mut builder = GitignoreBuilder::new(root);
    for line in text.trim_start_matches('\u{feff}').lines() {
        // add_line accepts the contents of our already-verified descriptor.
        // The optional source path is only used for diagnostic messages.
        let _ = builder.add_line(None, line);
    }
    builder.build().ok()
}

#[derive(Default)]
struct Search {
    filter: Option<GlobFilter>,
    exclude: Option<GlobFilter>,
    grep: Option<Grep>,
    suggest_regex: bool,
    case_insensitive: bool,
    mode: Mode,
    offset: usize,
    limit: usize,
    display_root: String,
    display_url: Option<reqwest::Url>,
    include_ignored: bool,
    skipped_build_dirs: bool,
    skipped_ignored: bool,
    results: Results,
    ignores: Vec<(usize, Gitignore)>,
    stack: Vec<Position>,
    key: u64,
    scan_truncated: bool,
    stop: bool,
    next_offset: Option<usize>,
    checkpoint: Option<Cursor>,
    resume: Option<Cursor>,
    entries: usize,
    files: usize,
    scanned_bytes: u64,
    skips: Skips,
}

impl Search {
    fn display_path(&self, relative: &str) -> String {
        if let Some(base) = &self.display_url {
            let mut url = base.clone();
            // File URLs are hierarchical. Append each raw name as one URL
            // segment so characters such as #, ? and % stay in the filename.
            url.path_segments_mut()
                .expect("file URL")
                .pop_if_empty()
                .extend(relative.split('/'));
            let prefix = if self.display_root.starts_with('@') {
                "@"
            } else {
                ""
            };
            return format!("{prefix}{url}");
        }
        if self.display_root.is_empty() && needs_escape(relative) {
            return format!("./{relative}");
        }
        join_path(&self.display_root, relative)
    }

    fn matches(&self, relative: &str, name: &str) -> bool {
        self.filter
            .as_ref()
            .is_none_or(|filter| filter.is_match(relative, name))
    }

    fn is_ignored(&self, relative: &str, is_dir: bool) -> bool {
        if self.include_ignored {
            return false;
        }
        for (_, rules) in self.ignores.iter().rev() {
            match rules.matched(Path::new(relative), is_dir) {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => (),
            }
        }
        false
    }

    fn process_entry(
        &mut self,
        dir: &Path,
        relative: &str,
        depth: usize,
        name: &str,
        is_dir: bool,
    ) -> Result<Option<(PathBuf, String, usize)>> {
        let next_depth = depth + 1;
        let next_relative = if relative.is_empty() {
            name.to_owned()
        } else {
            format!("{relative}/{name}")
        };
        let display = self.display_path(&next_relative);
        if is_dir && ignored_dir(name) && !self.include_ignored {
            self.skipped_build_dirs = true;
            return Ok(None);
        }
        if self
            .exclude
            .as_ref()
            .is_some_and(|filter| filter.excludes(&next_relative, name, is_dir))
        {
            return Ok(None);
        }
        if self.is_ignored(&next_relative, is_dir) {
            self.skipped_ignored = true;
            return Ok(None);
        }
        if !is_dir && !self.matches(&next_relative, name) {
            return Ok(None);
        }
        let child = dir.join(name);
        if is_dir {
            Ok(Some((child, next_relative, next_depth)))
        } else {
            self.visit_file(&child, &display)?;
            Ok(None)
        }
    }

    fn visit_file(&mut self, path: &Path, display: &str) -> Result<()> {
        if self.grep.is_none() {
            self.emit_file(display, 0);
            return Ok(());
        }
        let file = match super::open_read(path) {
            Ok(file) => file,
            Err(_) => {
                self.skips.unreadable += 1;
                return Ok(());
            }
        };
        let meta = match file.metadata() {
            Ok(meta) => meta,
            Err(_) => {
                self.skips.unreadable += 1;
                return Ok(());
            }
        };
        if !meta.is_file() {
            return Ok(());
        }
        if meta.len() > super::MAX_FILE {
            self.skips.oversized += 1;
            return Ok(());
        }
        let remaining = MAX_SCAN_BYTES.saturating_sub(self.scanned_bytes);
        if self.files >= MAX_FILES || remaining == 0 || meta.len() > remaining {
            self.budget_stop();
            return Ok(());
        }
        self.files += 1;
        let mut data = Vec::new();
        let mut reader = file.take((super::MAX_FILE + 1).min(remaining + 1));
        if reader.read_to_end(&mut data).is_err() {
            self.skips.unreadable += 1;
            return Ok(());
        }
        self.scanned_bytes += data.len() as u64;
        if self.scanned_bytes > MAX_SCAN_BYTES {
            self.budget_stop();
            return Ok(());
        }
        if data.len() as u64 > super::MAX_FILE {
            self.skips.oversized += 1;
            return Ok(());
        }
        if data.contains(&0) {
            self.skips.binary += 1;
            return Ok(());
        }
        let Ok(text) = std::str::from_utf8(&data) else {
            self.skips.binary += 1;
            return Ok(());
        };
        let (pattern, context_lines) = {
            let grep = self.grep.as_ref().expect("grep query");
            (grep.pattern.clone(), grep.context_lines)
        };
        match self.mode {
            Mode::Matches => self.search_matches(&pattern, context_lines, text, display),
            Mode::Files | Mode::Count => {
                let count = text.lines().filter(|line| pattern.is_match(line)).count();
                if count != 0 {
                    self.emit_file(display, count);
                }
            }
        }
        Ok(())
    }

    fn page_full(&mut self, index: usize) {
        self.next_offset = Some(index);
        if self.mode == Mode::Count {
            self.checkpoint();
        } else {
            self.stop = true;
        }
    }

    fn limit(&self) -> usize {
        if self.limit == 0 {
            DEFAULT_LIMIT
        } else {
            self.limit
        }
    }

    // Only count mode needs to traverse all remaining files once a page fills.
    fn emit_file(&mut self, path: &str, lines: usize) {
        let index = self.results.seen;
        let totals_only = self.mode == Mode::Count && self.grep.is_none();
        if !totals_only && self.next_offset.is_none() && index >= self.offset {
            let record = if self.mode == Mode::Count {
                format!("{path}:{lines}")
            } else {
                path.to_owned()
            };
            if self.results.emitted == self.limit() || !self.results.try_push_line(&record) {
                self.page_full(index);
                if self.stop {
                    return;
                }
            } else {
                self.results.emitted += 1;
            }
        }
        self.results.seen += 1;
        if self.mode == Mode::Count || index >= self.offset {
            self.results.matched_lines += lines;
            self.results.matched_files += 1;
        }
    }

    fn search_matches(&mut self, pattern: &Regex, context_lines: usize, text: &str, path: &str) {
        let mut previous: VecDeque<(usize, &str)> = VecDeque::with_capacity(context_lines);
        let mut through = 0usize;
        let mut file_matched = false;
        for (index, line) in text.lines().enumerate() {
            if self.stop {
                return;
            }
            let number = index + 1;
            if let Some(matched) = pattern.find(line) {
                let unit = self.results.seen;
                self.results.seen += 1;
                if unit < self.offset {
                    previous.clear();
                    continue;
                }
                if self.results.emitted == self.limit() {
                    self.page_full(unit);
                    return;
                }
                self.results.clipped |= line.len() > MAX_LINE;
                let matched_line = format_line(path, number, line, Some(matched.range()));
                let mut contexts = Vec::with_capacity(previous.len());
                for (n, context) in previous.drain(..) {
                    self.results.clipped |= context.len() > MAX_LINE;
                    contexts.push(format_line(path, n, context, None));
                }
                if self.results.emit_match(contexts.into_iter(), &matched_line) {
                    self.results.emitted += 1;
                    if !file_matched {
                        file_matched = true;
                        self.results.matched_files += 1;
                    }
                    self.results.matched_lines += 1;
                    through = number + context_lines;
                } else {
                    self.page_full(unit);
                    return;
                }
            } else if number <= through {
                self.results.clipped |= line.len() > MAX_LINE;
                let context_line = format_line(path, number, line, None);
                self.results.try_push_context(&context_line);
            } else if context_lines > 0 {
                if previous.len() == context_lines {
                    previous.pop_front();
                }
                previous.push_back((number, line));
            }
        }
    }

    fn finish(mut self) -> super::Output {
        let is_glob = self.grep.is_none();
        let paginated = !(is_glob && self.mode == Mode::Count);
        if paginated
            && self.next_offset.is_none()
            && self.scan_truncated
            && self.checkpoint.is_some()
        {
            self.next_offset = Some(self.offset.max(self.results.seen));
        }
        let mut out = std::mem::take(&mut self.results.text);
        if self.mode == Mode::Count {
            let label = if self.scan_truncated {
                "partial"
            } else {
                "total"
            };
            if is_glob {
                out.push_str(&format!(
                    "[{label}: {} files]\n",
                    self.results.matched_files
                ));
            } else {
                out.push_str(&format!(
                    "[{label}: {} matches in {} files]\n",
                    self.results.matched_lines, self.results.matched_files
                ));
            }
        } else if out.is_empty() {
            out.push_str("[no matches]\n");
            if self.suggest_regex && !self.scan_truncated {
                out.push_str("[literal search: use regex=true if | means alternatives]\n");
            }
            if self.skipped_ignored {
                out.push_str("[paths skipped by .gitignore, retry with include_ignored=true]\n");
            }
            if self.skipped_build_dirs {
                out.push_str(
                    "[build or cache directories skipped, retry with include_ignored=true]\n",
                );
            }
        }
        if self.scan_truncated {
            out.push_str("[scan truncated, partial results]\n");
        }
        if let Some(offset) = self.next_offset {
            out.push_str(&format!("[next_offset: {offset}]\n"));
        }
        if self.scan_truncated
            && let Some(cursor) = &self.checkpoint
        {
            out.push_str(&format!("[next_cursor: {}]\n", cursor.encode()));
        }
        if let Some(summary) = self.skips.summary() {
            out.push_str(&summary);
            out.push('\n');
        }
        let truncated = self.scan_truncated
            || self.results.clipped
            || self.results.context_dropped
            || self.next_offset.is_some();
        let (files, lines) = if is_glob {
            (self.results.matched_files, self.results.matched_files)
        } else {
            (self.results.matched_files, self.results.matched_lines)
        };
        super::Output::Annotated(
            out,
            crate::detail::Preview::Search {
                files,
                lines,
                truncated,
            },
        )
    }
}

pub(super) fn run(
    root: &Path,
    path: &str,
    query: Query<'_>,
    options: Options<'_>,
) -> Result<super::Output> {
    let display_root = display_root(path);
    let raw = path.strip_prefix('@').unwrap_or(path);
    let display_url = raw
        .starts_with("file://")
        .then(|| reqwest::Url::parse(raw))
        .transpose()?;
    let meta = std::fs::metadata(root)?;
    ensure!(meta.is_dir() || meta.is_file(), "not a file or directory");
    let is_glob = matches!(query, Query::Glob { .. });
    let mode = parse_mode(is_glob, options.mode)?;
    let (filter, grep) = match query {
        Query::Glob { pattern } => (Some(GlobFilter::new(pattern)?), None),
        Query::Grep {
            pattern,
            include,
            context_lines,
            case_insensitive,
            regex,
        } => {
            ensure!(
                context_lines <= MAX_CONTEXT_LINES,
                "context_lines must be between 0 and {MAX_CONTEXT_LINES}"
            );
            ensure!(
                !pattern.is_empty() && pattern.len() <= MAX_PATTERN,
                "expected a search pattern of 1 to {MAX_PATTERN} bytes"
            );
            ensure!(
                !pattern.contains(['\r', '\n']),
                "grep searches a single line at a time"
            );
            let source = if regex {
                pattern.to_owned()
            } else {
                regex::escape(pattern)
            };
            let pattern = RegexBuilder::new(&source)
                .case_insensitive(case_insensitive)
                .size_limit(2 * 1024 * 1024)
                .build()
                .context("invalid or too complex regular expression")?;
            (
                include.map(GlobFilter::new).transpose()?,
                Some(Grep {
                    pattern,
                    context_lines,
                }),
            )
        }
    };
    let exclude = options.exclude.map(GlobFilter::new).transpose()?;
    ensure!(
        (1..=DEFAULT_LIMIT).contains(&options.limit),
        "limit must be between 1 and {DEFAULT_LIMIT}"
    );
    let resume = options.cursor.map(Cursor::decode).transpose()?;
    ensure!(meta.is_dir() || resume.is_none(), "invalid cursor");
    let offset = options.offset.max(resume.as_ref().map_or(0, |c| c.seen));
    let results = Results::from_cursor(resume.as_ref(), mode);
    let mut search = Search {
        filter,
        exclude,
        grep,
        suggest_regex: offset == 0
            && options.cursor.is_none()
            && matches!(query, Query::Grep { pattern, regex: false, .. } if pattern.contains('|')),
        case_insensitive: matches!(
            query,
            Query::Grep {
                case_insensitive: true,
                ..
            }
        ),
        mode,
        offset,
        limit: options.limit,
        display_root,
        display_url,
        include_ignored: options.include_ignored,
        results,
        resume,
        ..Search::default()
    };
    if meta.is_dir() {
        search.walk_dir(root, "", 0)?;
    } else if let Some(name) = root.file_name().and_then(OsStr::to_str)
        && search.matches(name, name)
        && !search
            .exclude
            .as_ref()
            .is_some_and(|f| f.excludes(name, name, false))
    {
        let display = std::mem::take(&mut search.display_root);
        search.visit_file(root, &display)?;
    }
    Ok(search.finish())
}

fn ignored_dir(name: &str) -> bool {
    matches!(
        name,
        "target"
            | "node_modules"
            | "dist"
            | "build"
            | "out"
            | "coverage"
            | "__pycache__"
            | ".venv"
            | "venv"
            | ".cache"
            | ".next"
            | ".nuxt"
            | ".pytest_cache"
            | ".mypy_cache"
            | ".ruff_cache"
            | ".gradle"
    )
}

fn display_root(path: &str) -> String {
    // Normalizing the marker together with the path can change its meaning,
    // for example @./~ is a literal directory while @~ expands to home.
    if path.starts_with('@') || path.starts_with("file://") {
        return path.to_owned();
    }
    fn os_str(value: &OsStr) -> String {
        #[cfg(windows)]
        {
            value.to_string_lossy().replace('\\', "/")
        }
        #[cfg(not(windows))]
        {
            value.to_string_lossy().into_owned()
        }
    }

    fn push(out: &mut String, part: &str) {
        if !out.is_empty() && !out.ends_with('/') {
            out.push('/');
        }
        out.push_str(part);
    }

    let mut root = String::new();
    for component in Path::new(path).components() {
        match component {
            Component::CurDir => (),
            Component::ParentDir => push(&mut root, ".."),
            Component::Normal(name) => push(&mut root, &os_str(name)),
            Component::RootDir => {
                if !root.ends_with('/') {
                    root.push('/');
                }
            }
            Component::Prefix(prefix) => root.push_str(&os_str(prefix.as_os_str())),
        }
    }
    if needs_escape(&root) && !Path::new(path).starts_with("~") {
        format!("./{root}")
    } else {
        root
    }
}

fn needs_escape(display: &str) -> bool {
    display.starts_with('@')
        || display == "~"
        || display.starts_with("~/")
        || display.starts_with("file://")
}

fn join_path(root: &str, relative: &str) -> String {
    if root.is_empty() {
        relative.to_owned()
    } else if root.ends_with('/') {
        format!("{root}{relative}")
    } else {
        format!("{root}/{relative}")
    }
}

#[cfg(all(test, unix))]
mod tests;
