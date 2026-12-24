//! Apply exact local replacements to file text.
//!
//! Every edit is matched against the original text before any replacement is
//! applied. Pure CRLF files accept the LF form returned by `read`, while mixed
//! line endings are never normalized.
use anyhow::{Context, bail, ensure};
use serde::Deserialize;
use std::borrow::Cow;

pub(super) const MAX_EDITS: usize = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Replacement {
    pub old_string: String,
    pub new_string: String,
    #[serde(default)]
    pub replace_all: bool,
}

pub(super) fn apply(before: &str, edits: &[Replacement]) -> anyhow::Result<String> {
    apply_in(before, 0..before.len(), edits)
}

pub(super) fn apply_in(
    before: &str,
    range: std::ops::Range<usize>,
    edits: &[Replacement],
) -> anyhow::Result<String> {
    ensure!(!edits.is_empty(), "at least one replacement is required");
    ensure!(
        edits.len() <= MAX_EDITS,
        "at most {MAX_EDITS} replacements are allowed"
    );
    ensure!(!before.contains('\0'), "file contains NUL");
    let limit = super::MAX_FILE as usize;
    ensure!(before.len() <= limit, "file exceeds 1 MiB");
    let scope = before.get(range.clone()).context("invalid edit_range")?;
    let crlf = is_pure_crlf(before);
    // One byte per source byte instead of allocating a range for each match.
    // Zero marks untouched bytes, 1..=100 identifies the owning replacement.
    let mut owners = vec![0u8; scope.len()];
    let mut changes = Vec::with_capacity(edits.len());
    let mut retained = before.len();
    let mut inserted = 0;

    for (index, edit) in edits.iter().enumerate() {
        let number = index + 1;
        ensure!(
            !edit.old_string.is_empty(),
            "edit {number}: old_string is empty"
        );
        crate::provider::ensure_not_compacted_placeholder("old_string", &edit.old_string)
            .map_err(|err| anyhow::anyhow!("edit {number}: {err}"))?;
        crate::provider::ensure_not_compacted_placeholder("new_string", &edit.new_string)
            .map_err(|err| anyhow::anyhow!("edit {number}: {err}"))?;
        ensure!(
            !edit.old_string.contains('\0') && !edit.new_string.contains('\0'),
            "edit {number}: NUL is not allowed"
        );
        ensure!(
            edit.new_string.len() <= limit,
            "edit {number}: result exceeds 1 MiB"
        );
        let old = adapt_newlines(&edit.old_string, crlf);
        let new = adapt_newlines(&edit.new_string, crlf);
        ensure!(old != new, "edit {number}: replacement makes no change");
        let mut matches = scope.match_indices(old.as_ref()).peekable();
        let Some(&(start, _)) = matches.peek() else {
            bail!(
                "edit {number}: old_string was not found. Read the file again and match exact text"
            );
        };
        if !edit.replace_all {
            // Start one character later so overlapping occurrences also count.
            let next = scope.ceil_char_boundary(start + 1);
            ensure!(
                !scope[next..].contains(old.as_ref()),
                "edit {number}: old_string is not unique. Include more context or set replace_all"
            );
        }
        for (start, matched) in matches {
            let span = &mut owners[start..start + matched.len()];
            if let Some(previous) = span.iter().find(|&&owner| owner != 0) {
                bail!("edit {number}: range overlaps edit {previous}");
            }
            span.fill(number as u8);
            retained -= matched.len();
            inserted += new.len();
            ensure!(inserted <= limit, "edit {number}: result exceeds 1 MiB");
        }
        changes.push((old.len(), new));
    }
    ensure!(retained + inserted <= limit, "result exceeds 1 MiB");
    let mut out = String::with_capacity(retained + inserted);
    let mut last = 0;
    for (offset, owner) in owners.into_iter().enumerate() {
        let start = range.start + offset;
        if owner == 0 || start < last {
            continue;
        }
        let (length, new) = &changes[usize::from(owner) - 1];
        out.push_str(&before[last..start]);
        out.push_str(new);
        last = start + length;
    }
    out.push_str(&before[last..]);
    ensure!(
        out != before,
        "edits 1-{}: result makes no change",
        edits.len()
    );
    Ok(out)
}

fn adapt_newlines(text: &str, crlf: bool) -> Cow<'_, str> {
    if !crlf {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut needs_crlf = false;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == b'\n' && (index == 0 || bytes[index - 1] != b'\r') {
            needs_crlf = true;
            break;
        }
    }
    if !needs_crlf {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut after_cr = false;
    for ch in text.chars() {
        if ch == '\n' && !after_cr {
            out.push('\r');
        }
        out.push(ch);
        after_cr = ch == '\r';
    }
    Cow::Owned(out)
}

pub(super) fn is_pure_crlf(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut saw_crlf = false;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                if index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
                    saw_crlf = true;
                    index += 2;
                } else {
                    return false;
                }
            }
            b'\n' => return false,
            _ => index += 1,
        }
    }
    saw_crlf
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(old: &str, new: &str) -> Replacement {
        Replacement {
            old_string: old.to_owned(),
            new_string: new.to_owned(),
            replace_all: false,
        }
    }

    fn edit_all(old: &str, new: &str) -> Replacement {
        Replacement {
            old_string: old.to_owned(),
            new_string: new.to_owned(),
            replace_all: true,
        }
    }

    fn error(before: &str, edits: &[Replacement]) -> String {
        match apply(before, edits) {
            Ok(out) => panic!("expected error, got {out:?}"),
            Err(err) => err.to_string(),
        }
    }

    #[test]
    fn replacement_deserializes_with_default_and_rejects_unknown_fields() {
        let parsed: Replacement =
            serde_json::from_str(r#"{"old_string":"a","new_string":"b"}"#).unwrap();
        assert_eq!(parsed.old_string, "a");
        assert_eq!(parsed.new_string, "b");
        assert!(!parsed.replace_all);
        let parsed: Replacement =
            serde_json::from_str(r#"{"old_string":"a","new_string":"","replace_all":true}"#)
                .unwrap();
        assert!(parsed.replace_all);
        assert!(
            serde_json::from_str::<Replacement>(r#"{"old_string":"a","new_string":"b","extra":1}"#)
                .is_err()
        );
    }

    #[test]
    fn applies_disjoint_edits_against_the_original_text() -> anyhow::Result<()> {
        let edits = [edit("a", "b"), edit("b", "c")];
        assert_eq!(apply("ab", &edits)?, "bc");
        assert_eq!(apply("abcd", &[edit("cd", "XY"), edit("ab", "Z")])?, "ZXY");
        let err = error("a", &[edit("a", "b"), edit("b", "c")]);
        assert!(err.contains("edit 2"), "{err}");
        assert!(err.contains("not found"), "{err}");
        Ok(())
    }

    #[test]
    fn default_matching_requires_a_single_unique_match() -> anyhow::Result<()> {
        let err = error("aaa", &[edit("aa", "b")]);
        assert!(err.contains("edit 1"), "{err}");
        assert!(err.contains("not unique"), "{err}");
        assert!(err.contains("more context"), "{err}");
        assert_eq!(apply("aaa", &[edit_all("aa", "b")])?, "ba");
        assert_eq!(apply("aaaa", &[edit_all("aa", "b")])?, "bb");
        let err = error("ééé", &[edit("éé", "x")]);
        assert!(err.contains("not unique"), "{err}");
        assert_eq!(apply("aaa", &[edit("aaa", "b")])?, "b");
        let err = error("ab ab", &[edit("ab", "x")]);
        assert!(err.contains("not unique"), "{err}");
        Ok(())
    }

    #[test]
    fn rejects_empty_nul_unmatched_and_unchanged_edits_without_echoing() -> anyhow::Result<()> {
        let secret = "private-file-content-多";
        let cases = [
            (edit("", "x"), "empty", "keep"),
            (edit("a\0b", "x"), "NUL", "keep"),
            (edit("a", "x\0"), "NUL", "keep"),
            (edit(secret, "x"), "not found", "keep"),
            (edit(secret, secret), "no change", secret),
        ];
        for (replacement, needle, before) in cases {
            let err = error(before, &[replacement]);
            assert!(err.contains("edit 1"), "{err}");
            assert!(err.contains(needle), "{err}");
            assert!(!err.contains(secret), "{err}");
        }
        let err = error("a\0b", &[edit("a", "b")]);
        assert!(err.contains("NUL"), "{err}");
        Ok(())
    }

    #[test]
    fn rejects_overlaps_but_allows_touching_ranges() -> anyhow::Result<()> {
        let err = error("abcd", &[edit("abc", "X"), edit("bcd", "Y")]);
        assert!(err.contains("edit 2"), "{err}");
        assert!(err.contains("overlaps edit 1"), "{err}");
        let err = error("abab", &[edit_all("ab", "X"), edit("ba", "Y")]);
        assert!(err.contains("overlaps edit"), "{err}");
        let err = error("abc", &[edit("ab", "X"), edit("ab", "Y")]);
        assert!(err.contains("overlaps"), "{err}");
        assert_eq!(apply("abcd", &[edit("ab", "X"), edit("cd", "Y")])?, "XY");
        assert_eq!(apply("abcd", &[edit("cd", "Y"), edit("ab", "X")])?, "XY");
        Ok(())
    }

    #[test]
    fn adapts_lf_input_for_pure_crlf_files_and_preserves_endings() -> anyhow::Result<()> {
        let crlf = "one\r\ntwo\r\nthree\r\n";
        assert_eq!(
            apply(crlf, &[edit("one\ntwo", "ONE\nTWO")])?,
            "ONE\r\nTWO\r\nthree\r\n"
        );
        assert_eq!(
            apply(crlf, &[edit("one\r\ntwo", "ONE\r\nTWO")])?,
            "ONE\r\nTWO\r\nthree\r\n"
        );
        assert_eq!(apply("one\r\ntwo", &[edit("two", "TWO")])?, "one\r\nTWO");
        assert_eq!(
            apply("第一行\r\n第二行\r\n", &[edit("第一行\n第二行", "替换")])?,
            "替换\r\n"
        );
        assert_eq!(apply("a\r\nb\r\n", &[edit("a\n", "")])?, "b\r\n");
        assert_eq!(apply("a\r\nb", &[edit("a", "X\nY")])?, "X\r\nY\r\nb");
        let err = error("a\r\nb", &[edit("a\nb", "a\r\nb")]);
        assert!(err.contains("edit 1"), "{err}");
        assert!(err.contains("no change"), "{err}");
        Ok(())
    }

    #[test]
    fn mixed_line_endings_and_utf8_are_matched_exactly() -> anyhow::Result<()> {
        let mixed = "a\r\nb\nc\r\n";
        let err = error(mixed, &[edit("a\nb", "x")]);
        assert!(err.contains("edit 1"), "{err}");
        assert!(err.contains("not found"), "{err}");
        assert_eq!(
            apply(mixed, &[edit("b\nc\r\n", "B\nC\r\n")])?,
            "a\r\nB\nC\r\n"
        );
        let err = error("a\rb\r\n", &[edit("a\nb", "x")]);
        assert!(err.contains("not found"), "{err}");
        assert_eq!(
            apply("héllo\n世界\n\n", &[edit("世界", "🙂")])?,
            "héllo\n🙂\n\n"
        );
        assert_eq!(apply("héllo\n世界", &[edit("世界", "🙂")])?, "héllo\n🙂");
        Ok(())
    }

    #[test]
    fn enforces_the_one_mebibyte_result_limit() -> anyhow::Result<()> {
        let limit = super::super::MAX_FILE as usize;
        let full = "a".repeat(limit);
        assert_eq!(apply(&full, &[edit_all("a", "b")])?, "b".repeat(limit));
        let err = error(&full, &[edit_all("a", "aa")]);
        assert!(err.contains("edit 1"), "{err}");
        assert!(err.contains("exceeds 1 MiB"), "{err}");
        let err = error("a", &[edit("a", &"x".repeat(limit + 1))]);
        assert!(err.contains("edit 1"), "{err}");
        assert!(err.contains("exceeds 1 MiB"), "{err}");
        Ok(())
    }

    #[test]
    fn enforces_the_edit_count_bounds() -> anyhow::Result<()> {
        let err = error("x", &[]);
        assert!(err.contains("at least one"), "{err}");
        let many: Vec<Replacement> = (0..101).map(|i| edit(&format!("{i:02}"), "x")).collect();
        let err = error("x", &many);
        assert!(err.contains("100"), "{err}");

        let before = (0..100)
            .map(|i| format!("{i:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        let edits: Vec<Replacement> = (0..100)
            .map(|i| edit(&format!("{i:02}"), &format!("<{i:02}>")))
            .collect();
        let expected = (0..100)
            .map(|i| format!("<{i:02}>"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(apply(&before, &edits)?, expected);
        Ok(())
    }

    #[test]
    fn rejects_a_combined_result_identical_to_the_original() {
        let err = error("ab", &[edit("a", ""), edit("b", "ab")]);
        assert!(err.contains("no change"), "{err}");
    }

    #[test]
    fn rejects_compacted_placeholders_in_old_and_new_strings() {
        let err = error(
            "before",
            &[edit(
                "[xh compacted old_string: 20000 bytes, 10 lines]",
                "after",
            )],
        );
        assert!(err.contains("edit 1"), "{err}");
        assert!(
            err.contains("refused compacted placeholder in old_string"),
            "{err}"
        );

        let err = error(
            "before",
            &[edit(
                "before",
                "[xh compacted new_string: 20000 bytes, 10 lines]",
            )],
        );
        assert!(err.contains("edit 1"), "{err}");
        assert!(
            err.contains("refused compacted placeholder in new_string"),
            "{err}"
        );
    }
}
