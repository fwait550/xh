//! Bounded line-level previews for real edit writes.
//!
//! Inputs are already validated by the editor. This module only computes a
//! volatile preview: it never decides permissions, paths, or write success.
use crate::detail::{EditDiff, EditHunk, EditLine, EditLineKind};

const CONTEXT: usize = 3;
const MAX_HUNKS: usize = 16;
const MAX_LINES: usize = 120;
const MAX_LINE_BYTES: usize = 240;
const MAX_DIFF_BYTES: usize = 32 * 1024;
const MAX_INPUT_LINES: usize = 20_000;
const MAX_EDIT_DISTANCE: usize = 512;

const SAME: u8 = 0;
const ADDED: u8 = 1;
const REMOVED: u8 = 2;

/// Build a preview from the captured before text and the content about to be
/// written. `created` means no previous file existed. `None` means the before
/// content could not be read safely or the bounded diff budget was exceeded.
pub(super) fn build(created: bool, before: Option<&str>, after: &str) -> Option<EditDiff> {
    if created {
        return Some(created_diff(after));
    }
    let before = before?;
    diff(before, after)
}

fn empty() -> EditDiff {
    EditDiff {
        added: 0,
        removed: 0,
        truncated: false,
        hunks: Vec::new(),
    }
}

fn created_diff(after: &str) -> EditDiff {
    let total = after.lines().count();
    let mut diff = EditDiff {
        added: total,
        removed: 0,
        truncated: false,
        hunks: Vec::new(),
    };
    if total == 0 {
        return diff;
    }
    let mut hunk = EditHunk {
        old_start: 0,
        new_start: 1,
        lines: Vec::new(),
    };
    let mut bytes = 64usize; // base + one hunk
    for (index, line) in after.lines().enumerate() {
        if index >= MAX_LINES {
            diff.truncated = true;
            break;
        }
        let (text, clipped) = clip(line);
        diff.truncated |= clipped;
        let cost = 32 + text.len();
        if bytes + cost > MAX_DIFF_BYTES {
            diff.truncated = true;
            break;
        }
        bytes += cost;
        hunk.lines.push(EditLine {
            kind: EditLineKind::Added,
            old_line: None,
            new_line: Some(index + 1),
            text,
        });
    }
    if hunk.lines.len() < total {
        diff.truncated = true;
    }
    if !hunk.lines.is_empty() {
        diff.hunks.push(hunk);
    }
    diff
}

fn diff(before: &str, after: &str) -> Option<EditDiff> {
    if before == after {
        return Some(empty());
    }
    let old_count = before.lines().count();
    let new_count = after.lines().count();
    if old_count == 0 && new_count == 0 {
        return Some(empty());
    }
    if old_count > MAX_INPUT_LINES || new_count > MAX_INPUT_LINES {
        return None;
    }
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();
    let (mut prefix, mut suffix) = (0, 0);
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    while suffix < old_lines.len() - prefix
        && suffix < new_lines.len() - prefix
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];
    let mut ops = Vec::with_capacity(old_lines.len() + new_lines.len());
    ops.extend(std::iter::repeat_n(SAME, prefix));
    if old_mid.is_empty() {
        ops.extend(std::iter::repeat_n(ADDED, new_mid.len()));
    } else if new_mid.is_empty() {
        ops.extend(std::iter::repeat_n(REMOVED, old_mid.len()));
    } else {
        ops.extend(myers(old_mid, new_mid)?);
    }
    ops.extend(std::iter::repeat_n(SAME, suffix));
    debug_assert_eq!(
        ops.iter().filter(|&&op| op != ADDED).count(),
        old_lines.len()
    );
    debug_assert_eq!(
        ops.iter().filter(|&&op| op != REMOVED).count(),
        new_lines.len()
    );
    let added = ops.iter().filter(|&&op| op == ADDED).count();
    let removed = ops.iter().filter(|&&op| op == REMOVED).count();
    let changes: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(index, &op)| (op != SAME).then_some(index))
        .collect();
    if changes.is_empty() {
        // The bytes changed but lines() stripped the difference (CRLF or
        // final newline). Do not claim an unchanged file in this case.
        return None;
    }
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for index in changes {
        let start = index.saturating_sub(CONTEXT);
        let end = (index + CONTEXT + 1).min(ops.len());
        if let Some(last) = ranges.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            ranges.push((start, end));
        }
    }
    let mut diff = EditDiff {
        added,
        removed,
        truncated: false,
        hunks: Vec::new(),
    };
    let mut bytes = 32usize;
    let mut total_lines = 0usize;
    let mut range = 0usize;
    let (mut old_no, mut new_no) = (1usize, 1usize);
    for (index, &op) in ops.iter().enumerate() {
        while range < ranges.len() && index >= ranges[range].1 {
            range += 1;
        }
        if range >= ranges.len() {
            break;
        }
        let (start, end) = ranges[range];
        let old_line = matches!(op, SAME | REMOVED).then_some(old_no);
        let new_line = matches!(op, SAME | ADDED).then_some(new_no);
        if index >= start && index < end {
            if total_lines >= MAX_LINES {
                diff.truncated = true;
                break;
            }
            let starting_hunk = diff.hunks.len() == range;
            if starting_hunk && range >= MAX_HUNKS {
                diff.truncated = true;
                break;
            }
            let raw = match op {
                SAME | REMOVED => old_lines[old_no - 1],
                ADDED => new_lines[new_no - 1],
                _ => unreachable!(),
            };
            let (text, clipped) = clip(raw);
            let hunk_cost = if starting_hunk { 32 } else { 0 };
            let line_cost = 32 + text.len();
            if bytes + hunk_cost + line_cost > MAX_DIFF_BYTES {
                diff.truncated = true;
                break;
            }
            diff.truncated |= clipped;
            if starting_hunk {
                bytes += 32;
                diff.hunks.push(EditHunk {
                    old_start: 0,
                    new_start: 0,
                    lines: Vec::new(),
                });
            }
            bytes += line_cost;
            total_lines += 1;
            let hunk = diff.hunks.last_mut().expect("hunk started");
            if hunk.old_start == 0 && old_line.is_some() {
                hunk.old_start = old_no;
            }
            if hunk.new_start == 0 && new_line.is_some() {
                hunk.new_start = new_no;
            }
            hunk.lines.push(EditLine {
                kind: match op {
                    SAME => EditLineKind::Context,
                    ADDED => EditLineKind::Added,
                    REMOVED => EditLineKind::Removed,
                    _ => unreachable!(),
                },
                old_line,
                new_line,
                text,
            });
        }
        match op {
            SAME => {
                old_no += 1;
                new_no += 1;
            }
            ADDED => new_no += 1,
            REMOVED => old_no += 1,
            _ => unreachable!(),
        }
    }
    debug_assert_eq!(diff.bytes(), bytes);
    Some(diff)
}

fn clip(line: &str) -> (String, bool) {
    if line.len() <= MAX_LINE_BYTES {
        return (line.to_owned(), false);
    }
    let end = line.floor_char_boundary(MAX_LINE_BYTES);
    (line[..end].to_owned(), true)
}

fn myers(old: &[&str], new: &[&str]) -> Option<Vec<u8>> {
    let n = old.len() as isize;
    let m = new.len() as isize;
    let max = (n + m) as usize;
    let limit = max.min(MAX_EDIT_DISTANCE);
    let offset = limit as isize + 1;
    let mut v = vec![0isize; 2 * limit + 3];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut found = None;
    for d in 0..=limit {
        let d_i = d as isize;
        trace.push(v[limit + 1 - d..=limit + 1 + d].to_vec());
        let mut k = -d_i;
        while k <= d_i {
            let index = (k + offset) as usize;
            let mut x = if k == -d_i || (k != d_i && v[index - 1] < v[index + 1]) {
                v[index + 1]
            } else {
                v[index - 1] + 1
            };
            let mut y = x - k;
            while x < n && y < m && old[x as usize] == new[y as usize] {
                x += 1;
                y += 1;
            }
            v[index] = x;
            if x >= n && y >= m {
                found = Some(d);
                break;
            }
            k += 2;
        }
        if found.is_some() {
            break;
        }
    }
    let distance = found?;
    let mut x = n;
    let mut y = m;
    let mut reverse = Vec::with_capacity(max);
    for d in (0..=distance).rev() {
        let snapshot = &trace[d];
        let d_i = d as isize;
        let k = x - y;
        let get = |key: isize| {
            if key < -d_i || key > d_i {
                0
            } else {
                snapshot[(key + d_i) as usize]
            }
        };
        let prev_k = if k == -d_i || (k != d_i && get(k - 1) < get(k + 1)) {
            k + 1
        } else {
            k - 1
        };
        let prev_x = get(prev_k);
        let prev_y = prev_x - prev_k;
        while x > prev_x && y > prev_y {
            reverse.push(SAME);
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if x == prev_x {
                reverse.push(ADDED);
                y -= 1;
            } else {
                reverse.push(REMOVED);
                x -= 1;
            }
        }
    }
    debug_assert_eq!((x, y), (0, 0));
    reverse.reverse();
    Some(reverse)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(diff: &EditDiff) -> Vec<(EditLineKind, Option<usize>, Option<usize>, &str)> {
        diff.hunks
            .iter()
            .flat_map(|hunk| {
                hunk.lines
                    .iter()
                    .map(|line| (line.kind, line.old_line, line.new_line, line.text.as_str()))
            })
            .collect()
    }

    fn apply(old: &str, diff: &EditDiff) -> String {
        let old: Vec<&str> = old.lines().collect();
        let mut out = Vec::new();
        let mut index = 0usize;
        for hunk in &diff.hunks {
            if hunk.old_start > 0 {
                let target = hunk.old_start - 1;
                while index < target {
                    out.push(old[index]);
                    index += 1;
                }
            }
            for line in &hunk.lines {
                match line.kind {
                    EditLineKind::Context => {
                        assert_eq!(line.old_line, Some(index + 1));
                        assert_eq!(old[index], line.text);
                        out.push(old[index]);
                        index += 1;
                    }
                    EditLineKind::Removed => {
                        assert_eq!(line.old_line, Some(index + 1));
                        assert_eq!(old[index], line.text);
                        index += 1;
                    }
                    EditLineKind::Added => {
                        assert_eq!(line.new_line, Some(out.len() + 1));
                        out.push(&line.text);
                    }
                }
            }
        }
        while index < old.len() {
            out.push(old[index]);
            index += 1;
        }
        out.join("\n")
    }

    #[test]
    fn keeps_line_numbers_context_and_multiple_hunks() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n";
        let new = "1\nTWO\n3\n4\n5\n6\n7\n8\n9\nTEN\n11\n12\n";
        let diff = build(false, Some(old), new).unwrap();
        assert_eq!((diff.added, diff.removed, diff.truncated), (2, 2, false));
        assert_eq!(diff.hunks.len(), 2);
        assert_eq!((diff.hunks[0].old_start, diff.hunks[0].new_start), (1, 1));
        assert_eq!((diff.hunks[1].old_start, diff.hunks[1].new_start), (7, 7));
        assert_eq!(
            lines(&diff)[..6],
            [
                (EditLineKind::Context, Some(1), Some(1), "1"),
                (EditLineKind::Removed, Some(2), None, "2"),
                (EditLineKind::Added, None, Some(2), "TWO"),
                (EditLineKind::Context, Some(3), Some(3), "3"),
                (EditLineKind::Context, Some(4), Some(4), "4"),
                (EditLineKind::Context, Some(5), Some(5), "5"),
            ]
        );
        assert_eq!(apply(old, &diff), new.trim_end_matches('\n'));
    }

    #[test]
    fn created_files_show_added_lines_and_bounds() {
        let diff = build(true, None, "one\ntwo\n").unwrap();
        assert_eq!((diff.added, diff.removed, diff.truncated), (2, 0, false));
        assert_eq!(diff.hunks.len(), 1);
        assert_eq!((diff.hunks[0].old_start, diff.hunks[0].new_start), (0, 1));
        assert_eq!(
            lines(&diff),
            [
                (EditLineKind::Added, None, Some(1), "one"),
                (EditLineKind::Added, None, Some(2), "two"),
            ]
        );
        let empty = build(true, None, "").unwrap();
        assert_eq!((empty.added, empty.removed), (0, 0));
        assert!(empty.hunks.is_empty());

        let many = (1..=200)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let capped = build(true, None, &many).unwrap();
        assert_eq!(capped.added, 200);
        assert!(capped.truncated);
        assert_eq!(capped.hunks[0].lines.len(), MAX_LINES);

        let long = "x".repeat(1000);
        let clipped = build(true, None, &long).unwrap();
        assert!(clipped.truncated);
        assert_eq!(clipped.hunks[0].lines[0].text.len(), MAX_LINE_BYTES);
    }

    #[test]
    fn deletions_and_unchanged_files_are_accurate() {
        assert!(build(false, Some("a"), "a\n").is_none());
        assert!(build(false, Some("a\r\n"), "a\n").is_none());
        let diff = build(false, Some("a\nb\n"), "a\n").unwrap();
        assert_eq!((diff.added, diff.removed, diff.truncated), (0, 1, false));
        assert_eq!(
            lines(&diff),
            [
                (EditLineKind::Context, Some(1), Some(1), "a"),
                (EditLineKind::Removed, Some(2), None, "b"),
            ]
        );
        let removed = build(false, Some("a\nb\n"), "").unwrap();
        assert_eq!((removed.added, removed.removed), (0, 2));
        assert_eq!(
            (removed.hunks[0].old_start, removed.hunks[0].new_start),
            (1, 0)
        );
        let from_empty = build(false, Some(""), "a\nb\n").unwrap();
        assert_eq!((from_empty.added, from_empty.removed), (2, 0));
        assert_eq!(
            (from_empty.hunks[0].old_start, from_empty.hunks[0].new_start),
            (0, 1)
        );
        let same = build(false, Some("a\nb\n"), "a\nb\n").unwrap();
        assert_eq!((same.added, same.removed), (0, 0));
        assert!(same.hunks.is_empty());
    }

    #[test]
    fn caps_hunks_and_degrades_when_budget_is_exceeded() {
        let old: String = (1..=200).map(|i| format!("line{i}\n")).collect();
        let new: String = (1..=200)
            .map(|i| {
                if i % 10 == 0 {
                    format!("changed{i}\n")
                } else {
                    format!("line{i}\n")
                }
            })
            .collect();
        let diff = build(false, Some(&old), &new).unwrap();
        assert_eq!((diff.added, diff.removed), (20, 20));
        assert!(!diff.hunks.is_empty() && diff.hunks.len() <= MAX_HUNKS);
        assert!(diff.truncated);
        assert!(
            diff.hunks
                .iter()
                .map(|hunk| hunk.lines.len())
                .sum::<usize>()
                <= MAX_LINES
        );
        assert!(diff.bytes() <= MAX_DIFF_BYTES);

        let huge: String = (1..=MAX_INPUT_LINES + 1)
            .map(|i| format!("l{i}\n"))
            .collect();
        assert!(build(false, Some(&huge), "x\n").is_none());
        assert!(build(false, None, "x\n").is_none());
        let left: String = (0..600).map(|i| format!("a{i}\n")).collect();
        let right: String = (0..600).map(|i| format!("b{i}\n")).collect();
        assert!(build(false, Some(&left), &right).is_none());
    }

    #[test]
    fn myers_matches_reconstruction_for_small_cases() {
        let cases = [
            ("a\nb\nc\n", "a\nx\nc\n"),
            ("a\nb\n", "a\nb\nc\n"),
            ("a\nb\nc\n", "b\n"),
            ("a\nb\nc\nd\n", "a\nc\nd\ne\n"),
            ("x\ny\n", "y\nx\n"),
        ];
        for (old, new) in cases {
            let diff = build(false, Some(old), new).unwrap();
            assert_eq!(apply(old, &diff), new.trim_end_matches('\n'));
            assert!(diff.hunks.len() <= MAX_HUNKS);
            assert!(diff.hunks.iter().all(|hunk| hunk.lines.len() <= MAX_LINES));
            assert!(diff.bytes() <= MAX_DIFF_BYTES);
        }
    }

    #[test]
    fn myers_matches_lcs_counts_on_small_sequences() {
        fn lcs(old: &[&str], new: &[&str]) -> usize {
            let mut table = vec![vec![0usize; new.len() + 1]; old.len() + 1];
            for i in 0..old.len() {
                for j in 0..new.len() {
                    table[i + 1][j + 1] = if old[i] == new[j] {
                        table[i][j] + 1
                    } else {
                        table[i][j + 1].max(table[i + 1][j])
                    };
                }
            }
            table[old.len()][new.len()]
        }
        let mut seed = 0x1234_5678u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as usize
        };
        let alphabet = ["a", "b", "c", "d", "e"];
        for _ in 0..120 {
            let old_len = next() % 13;
            let new_len = next() % 13;
            let old_lines: Vec<&str> = (0..old_len)
                .map(|_| alphabet[next() % alphabet.len()])
                .collect();
            let new_lines: Vec<&str> = (0..new_len)
                .map(|_| alphabet[next() % alphabet.len()])
                .collect();
            let old = old_lines.join("\n");
            let new = new_lines.join("\n");
            let diff = build(false, Some(&old), &new).unwrap();
            let common = lcs(&old_lines, &new_lines);
            assert_eq!(diff.removed, old_lines.len() - common, "{old:?} -> {new:?}");
            assert_eq!(diff.added, new_lines.len() - common, "{old:?} -> {new:?}");
            assert_eq!(apply(&old, &diff), new, "{old:?} -> {new:?}");
        }
    }
}
