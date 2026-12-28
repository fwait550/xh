use super::*;
use crate::protocol::{ToolMode, Workspace};
use std::os::unix::fs::symlink;

fn resolve_path(root: &Path, path: &str) -> Result<PathBuf> {
    let ws = Workspace::at(root.canonicalize()?, ToolMode::Read)?;
    super::super::paths::resolve(&ws, path)
}

fn text(output: super::super::Output) -> String {
    match output {
        super::super::Output::Annotated(text, crate::detail::Preview::Search { .. }) => text,
        other => panic!("expected text, got {other:?}"),
    }
}

fn preview(output: &super::super::Output) -> (usize, usize, bool) {
    match output {
        super::super::Output::Annotated(
            _,
            crate::detail::Preview::Search {
                files,
                lines,
                truncated,
            },
        ) => (*files, *lines, *truncated),
        other => panic!("expected search preview, got {other:?}"),
    }
}

fn opts() -> Options<'static> {
    Options::default()
}

fn ignored_opts() -> Options<'static> {
    Options {
        include_ignored: true,
        ..Options::default()
    }
}

fn glob_with(
    root: &Path,
    path: &str,
    pattern: &str,
    options: Options<'_>,
) -> Result<super::super::Output> {
    run(root, path, Query::Glob { pattern }, options)
}

fn glob(root: &Path, path: &str, pattern: &str) -> Result<String> {
    Ok(text(glob_with(root, path, pattern, opts())?))
}

fn grep_with(
    root: &Path,
    path: &str,
    query: Query<'_>,
    options: Options<'_>,
) -> Result<super::super::Output> {
    run(root, path, query, options)
}

fn grep(root: &Path, path: &str, query: Query<'_>) -> Result<String> {
    Ok(text(grep_with(root, path, query, opts())?))
}

fn grep_ignored(root: &Path, path: &str, query: Query<'_>) -> Result<String> {
    Ok(text(grep_with(root, path, query, ignored_opts())?))
}

fn query(pattern: &str) -> Query<'_> {
    Query::Grep {
        pattern,
        include: None,
        context_lines: 0,
        case_insensitive: false,
        regex: false,
    }
}

fn next_offset(output: &str) -> Option<usize> {
    output.lines().find_map(|line| {
        let rest = line.strip_prefix("[next_offset: ")?;
        rest.strip_suffix(']')?.parse().ok()
    })
}

fn next_cursor(output: &str) -> Option<&str> {
    output.lines().find_map(|line| {
        let rest = line.strip_prefix("[next_cursor: ")?;
        rest.strip_suffix(']')
    })
}

#[test]
fn glob_matches_basenames_recursively_in_stable_order() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    for dir in ["src/a", ".hidden", "target", "node_modules", "docs"] {
        std::fs::create_dir_all(path.join(dir))?;
    }
    std::fs::write(path.join("main.rs"), "")?;
    std::fs::write(path.join("src/lib.rs"), "")?;
    std::fs::write(path.join("src/a.rs"), "")?;
    std::fs::write(path.join("src/a/x.rs"), "")?;
    std::fs::write(path.join(".hidden/y.rs"), "")?;
    std::fs::write(path.join("target/gen.rs"), "")?;
    std::fs::write(path.join("node_modules/dep.rs"), "")?;
    std::fs::write(path.join("docs/readme.md"), "")?;
    std::fs::write(path.join("hard_source"), "x")?;
    std::fs::hard_link(path.join("hard_source"), path.join("hard.rs"))?;
    symlink(path.join("main.rs"), path.join("sym.rs"))?;
    let root = path.to_path_buf();

    let expected = ".hidden/y.rs\nhard.rs\nmain.rs\nsrc/a.rs\nsrc/a/x.rs\nsrc/lib.rs\n";
    assert_eq!(glob(&root, ".", "*.rs")?, expected);
    assert_eq!(glob(&root, ".", "**/*.rs")?, expected);
    assert_eq!(glob(&root, ".", "src/*.rs")?, "src/a.rs\nsrc/lib.rs\n");
    let target = path.join("target");
    assert_eq!(glob(&target, "target", "*.rs")?, "target/gen.rs\n");
    let file = path.join("main.rs");
    assert_eq!(glob(&file, "main.rs", "*.rs")?, "main.rs\n");
    Ok(())
}

#[test]
fn explicit_symlink_roots_are_searched_and_nested_symlinks_are_not_followed() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::create_dir(path.join("real"))?;
    std::fs::write(path.join("real/ok.txt"), "needle\n")?;
    symlink(path.join("real/ok.txt"), path.join("real/nested-file.txt"))?;
    symlink(path.join("real"), path.join("real/nested-dir"))?;
    let dir_link = path.join("dir-link");
    symlink(path.join("real"), &dir_link)?;
    let file_link = path.join("file-link.txt");
    symlink(path.join("real/ok.txt"), &file_link)?;
    let needle = query("needle");
    assert_eq!(grep(&dir_link, ".", needle)?, "ok.txt:1:needle\n");
    assert_eq!(
        grep(&file_link, "file-link.txt", needle)?,
        "file-link.txt:1:needle\n"
    );
    assert_eq!(
        text(run(&dir_link, "./", needle, opts())?),
        "ok.txt:1:needle\n"
    );
    Ok(())
}

#[test]
fn scan_limits_preserve_the_results_already_found() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for file in ["a", "b", "c"] {
        std::fs::write(tmp.path().join(file), "hit\n")?;
    }
    let root = tmp.path().to_path_buf();
    let mut search = Search {
        entries: MAX_ENTRIES - 2,
        ..Default::default()
    };
    search.walk_dir(&root, "", 0)?;
    assert_eq!(search.results.matched_files, 2);
    let out = text(search.finish());
    let result_lines: Vec<_> = out.lines().filter(|line| !line.starts_with('[')).collect();
    assert_eq!(result_lines.len(), 2);
    assert!(out.contains("[scan truncated, partial results]\n"));
    assert!(out.contains("[next_offset: 2]\n"));
    assert!(next_cursor(&out).is_some());
    let pattern = Regex::new("hit")?;
    for (files, scanned_bytes) in [(MAX_FILES - 1, 0), (0, MAX_SCAN_BYTES - 5)] {
        let mut search = Search {
            grep: Some(Grep {
                pattern: pattern.clone(),
                context_lines: 0,
            }),
            files,
            scanned_bytes,
            ..Default::default()
        };
        search.walk_dir(&root, "", 0)?;
        let out = text(search.finish());
        assert!(out.starts_with("a:1:hit\n"), "{out}");
        assert!(out.contains("[scan truncated, partial results]\n"), "{out}");
        assert_eq!(next_offset(&out), Some(1), "{out}");
        assert!(next_cursor(&out).is_some(), "{out}");
    }
    Ok(())
}

#[test]
fn overlapping_context_emits_each_line_once_and_counts_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    std::fs::write(tmp.path().join("a:b"), "a\nhit\nmiddle\nhit\nhit\nz\nend\n")?;
    let root = tmp.path().to_path_buf();
    let output = grep_with(
        &root,
        ".",
        Query::Grep {
            pattern: "hit",
            include: Some("a:b"),
            context_lines: 1,
            case_insensitive: false,
            regex: false,
        },
        opts(),
    )?;
    assert_eq!((preview(&output).0, preview(&output).1), (1, 3));
    assert_eq!(
        text(output),
        "a:b-1-a\na:b:2:hit\na:b-3-middle\na:b:4:hit\na:b:5:hit\na:b-6-z\n"
    );
    Ok(())
}

#[test]
fn glob_truncates_large_result_sets() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for i in 0..(super::super::MAX_LINES + 5) {
        std::fs::write(tmp.path().join(format!("f{i:03}.txt")), "")?;
    }
    let root = tmp.path().to_path_buf();
    let output = glob(&root, ".", "*.txt")?;
    assert_eq!(
        output,
        format!(
            "{}\n[next_offset: {}]\n",
            (0..super::super::MAX_LINES)
                .map(|i| format!("f{i:03}.txt"))
                .collect::<Vec<_>>()
                .join("\n"),
            super::super::MAX_LINES
        )
    );
    Ok(())
}

#[test]
fn missing_literal_alternatives_suggest_regex_without_changing_matches() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("sample.txt");
    std::fs::write(&path, "alpha\nbeta\nx|y\n")?;
    let search = |pattern| grep(&path, "sample.txt", query(pattern));
    let miss = search("alpha|beta")?;
    assert!(miss.starts_with("[no matches]\n"));
    assert!(miss.contains("regex=true"));
    assert_eq!(search("x|y")?, "sample.txt:3:x|y\n");
    let past_end = grep_with(
        &path,
        "sample.txt",
        query("x|y"),
        Options {
            offset: 1,
            ..opts()
        },
    )?;
    assert_eq!(text(past_end), "[no matches]\n");
    assert_eq!(search("missing")?, "[no matches]\n");
    let regex = Query::Grep {
        pattern: "missing|absent",
        include: None,
        context_lines: 0,
        case_insensitive: false,
        regex: true,
    };
    assert_eq!(grep(&path, "sample.txt", regex)?, "[no matches]\n");
    Ok(())
}

#[test]
fn grep_supports_literals_regex_case_include_and_context() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::create_dir_all(path.join("src"))?;
    std::fs::create_dir_all(path.join("docs"))?;
    std::fs::write(
        path.join("src/lib.rs"),
        "fn alpha() {}\nlet Beta = 1;\nlet gamma = 2;\n",
    )?;
    std::fs::write(path.join("src/main.rs"), "fn beta() {}\n")?;
    std::fs::write(path.join("docs/note.txt"), "alpha in docs\n")?;
    std::fs::write(path.join("ctx.txt"), "one\ntwo\nthree match\nfour\nfive\n")?;
    std::fs::write(path.join(".env"), "alpha secret\n")?;
    let root = path.to_path_buf();

    let literal = Query::Grep {
        pattern: "alpha",
        include: None,
        context_lines: 0,
        case_insensitive: false,
        regex: false,
    };
    assert_eq!(
        grep(&root, ".", literal)?,
        ".env:1:alpha secret\ndocs/note.txt:1:alpha in docs\nsrc/lib.rs:1:fn alpha() {}\n"
    );
    let insensitive = Query::Grep {
        pattern: "BETA",
        include: None,
        context_lines: 0,
        case_insensitive: true,
        regex: false,
    };
    assert_eq!(
        grep(&root, ".", insensitive)?,
        "src/lib.rs:2:let Beta = 1;\nsrc/main.rs:1:fn beta() {}\n"
    );
    let regex = Query::Grep {
        pattern: r"^let [A-Za-z]+ = [0-9];$",
        include: Some("*.rs"),
        context_lines: 0,
        case_insensitive: false,
        regex: true,
    };
    assert_eq!(
        grep(&root, ".", regex)?,
        "src/lib.rs:2:let Beta = 1;\nsrc/lib.rs:3:let gamma = 2;\n"
    );
    let included = Query::Grep {
        pattern: "beta",
        include: Some("src/*.rs"),
        context_lines: 0,
        case_insensitive: true,
        regex: false,
    };
    assert_eq!(
        grep(&root, ".", included)?,
        "src/lib.rs:2:let Beta = 1;\nsrc/main.rs:1:fn beta() {}\n"
    );
    let context = Query::Grep {
        pattern: "match",
        include: Some("ctx.txt"),
        context_lines: 1,
        case_insensitive: false,
        regex: false,
    };
    assert_eq!(
        grep(&root, ".", context)?,
        "ctx.txt-2-two\nctx.txt:3:three match\nctx.txt-4-four\n"
    );
    let src = path.join("src");
    assert_eq!(grep(&src, "src", literal)?, "src/lib.rs:1:fn alpha() {}\n");
    let file = path.join("src/lib.rs");
    assert_eq!(
        grep(&file, "src/lib.rs", literal)?,
        "src/lib.rs:1:fn alpha() {}\n"
    );
    assert!(
        run(
            &root,
            ".",
            Query::Grep {
                pattern: "alpha",
                include: None,
                context_lines: 6,
                case_insensitive: false,
                regex: false,
            },
            opts()
        )
        .is_err()
    );
    assert!(
        run(
            &root,
            ".",
            Query::Grep {
                pattern: "(",
                include: None,
                context_lines: 0,
                case_insensitive: false,
                regex: true,
            },
            opts()
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn grep_skips_binary_oversized_and_symlink_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::create_dir_all(path.join("real"))?;
    std::fs::write(path.join("ok.txt"), "needle\n")?;
    std::fs::write(path.join("bin.txt"), b"needle\0binary")?;
    std::fs::write(path.join("latin.txt"), b"needle\xff")?;
    std::fs::write(
        path.join("big.txt"),
        vec![b'n'; super::super::MAX_FILE as usize + 1],
    )?;
    std::fs::write(path.join("real/a.txt"), "needle\n")?;
    std::fs::write(path.join("hard_source"), "needle\n")?;
    std::fs::hard_link(path.join("hard_source"), path.join("hard.txt"))?;
    symlink(path.join("real/a.txt"), path.join("sym.txt"))?;
    symlink(path.join("real"), path.join("link"))?;
    let root = path.to_path_buf();
    assert_eq!(
        grep(&root, ".", query("needle"))?,
        "hard.txt:1:needle\nhard_source:1:needle\nok.txt:1:needle\nreal/a.txt:1:needle\n[skipped: 2 binary, 1 oversized]\n"
    );
    Ok(())
}

#[test]
fn grep_truncates_output_at_line_limit() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let many: String = (1..=super::super::MAX_LINES + 5)
        .map(|i| format!("hit {i}\n"))
        .collect();
    std::fs::write(tmp.path().join("many.txt"), many)?;
    let root = tmp.path().to_path_buf();
    let output = grep(&root, ".", query("hit"))?;
    assert_eq!(
        output,
        format!(
            "{}\n[next_offset: {}]\n",
            (1..=super::super::MAX_LINES)
                .map(|i| format!("many.txt:{i}:hit {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            super::super::MAX_LINES
        )
    );
    Ok(())
}

#[test]
fn nested_paths_are_searched_and_relative_prefixes_are_preserved() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::create_dir(path.join("private"))?;
    std::fs::write(path.join("private/secret.txt"), "needle secret\n")?;
    std::fs::write(path.join("public.txt"), "needle public\n")?;
    let root = path.to_path_buf();
    let needle = query("needle");
    assert_eq!(
        grep(&root, ".", needle)?,
        "private/secret.txt:1:needle secret\npublic.txt:1:needle public\n"
    );
    assert_eq!(
        text(run(&root, "../workspace", needle, opts())?),
        "../workspace/private/secret.txt:1:needle secret\n../workspace/public.txt:1:needle public\n"
    );
    let url = reqwest::Url::from_file_path(path.join("public.txt")).unwrap();
    assert_eq!(
        grep(&path.join("public.txt"), url.as_str(), needle)?,
        format!("{url}:1:needle public\n")
    );
    assert_eq!(
        text(run(&root, "~/workspace", needle, ignored_opts())?),
        "~/workspace/private/secret.txt:1:needle secret\n~/workspace/public.txt:1:needle public\n"
    );
    Ok(())
}

#[test]
fn search_enters_proc_sys_dev_and_deep_directories() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    for dir in ["proc", "sys", "dev", "etc"] {
        std::fs::create_dir(path.join(dir))?;
    }
    std::fs::write(path.join("proc/x"), "needle\n")?;
    std::fs::write(path.join("etc/ok"), "needle\n")?;
    let root = path.to_path_buf();
    let needle = query("needle");
    assert_eq!(
        grep(&root, "/", needle)?,
        "/etc/ok:1:needle\n/proc/x:1:needle\n"
    );
    assert_eq!(
        grep_ignored(&root, "/", needle)?,
        "/etc/ok:1:needle\n/proc/x:1:needle\n"
    );

    let deep = tempfile::tempdir()?;
    let mut dir = deep.path().to_path_buf();
    for _ in 0..65 {
        dir.push("d");
        std::fs::create_dir(&dir)?;
    }
    std::fs::write(dir.join("deep.txt"), "needle\n")?;
    let deep_root = deep.path().to_path_buf();
    let relative = format!("{}deep.txt", "d/".repeat(65));
    assert_eq!(
        grep(&deep_root, ".", needle)?,
        format!("{relative}:1:needle\n")
    );

    Ok(())
}

// Exercise the explicit stack on a filesystem with a 4096-byte PATH_MAX.
#[cfg(target_os = "linux")]
#[test]
fn deep_search_paginates_without_call_stack_recursion() -> Result<()> {
    let needle = query("needle");
    let stack = tempfile::tempdir()?;
    let mut dir = stack.path().to_path_buf();
    let mut relative = String::new();
    for _ in 0..1_500 {
        dir.push("d");
        std::fs::create_dir(&dir)?;
        relative.push_str("d/");
    }
    std::fs::write(dir.join("a.txt"), "needle a\n")?;
    std::fs::write(dir.join("b.txt"), "needle b\n")?;
    std::fs::write(stack.path().join("z.txt"), "needle z\n")?;
    let stack_root = stack.path().to_path_buf();
    let a = format!("{relative}a.txt:1:needle a");
    let b = format!("{relative}b.txt:1:needle b");
    assert_eq!(
        grep(&stack_root, ".", needle)?,
        format!("{a}\n{b}\nz.txt:1:needle z\n")
    );
    let page = grep_with(
        &stack_root,
        ".",
        needle,
        Options {
            offset: 1,
            limit: 1,
            ..opts()
        },
    )?;
    assert_eq!(text(page), format!("{b}\n[next_offset: 2]\n"));
    Ok(())
}

#[test]
fn grep_keeps_matches_near_the_end_of_long_lines_and_limits_them() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    let long = format!("{}needleNearEnd{}", "a".repeat(60_000), "b".repeat(5_000));
    std::fs::write(path.join("long.txt"), format!("{long}\nneedle normal\n"))?;
    let root = path.to_path_buf();
    let output = grep(&root, ".", query("needle"))?;
    let lines: Vec<_> = output.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("long.txt:1:..."));
    assert!(lines[0].contains("needleNearEnd"));
    assert!(lines[0].ends_with("... [line truncated]"));
    assert!(lines[0].len() <= MAX_LINE + "long.txt:1:".len());
    assert_eq!(lines[1], "long.txt:2:needle normal");

    let long_match = Query::Grep {
        pattern: "a{100}",
        include: Some("long.txt"),
        context_lines: 0,
        case_insensitive: false,
        regex: true,
    };
    let output = grep(&root, ".", long_match)?;
    let line = output.lines().next().unwrap();
    assert!(line.starts_with("long.txt:1:aaa"));
    assert!(line.ends_with("... [line truncated]"));
    assert!(line.len() <= MAX_LINE + "long.txt:1:".len());

    let utf8 = format!("{}命中{}", "多字节".repeat(2_000), "字".repeat(1_000));
    std::fs::write(path.join("utf8.txt"), format!("{utf8}\n"))?;
    let output = grep(
        &root,
        ".",
        Query::Grep {
            pattern: "命中",
            include: Some("utf8.txt"),
            context_lines: 0,
            case_insensitive: false,
            regex: false,
        },
    )?;
    assert!(output.starts_with("utf8.txt:1:..."));
    assert!(output.contains("命中"));
    assert!(output.contains("... [line truncated]"));
    assert!(output.lines().next().unwrap().len() <= MAX_LINE + "utf8.txt:1:".len());
    Ok(())
}

#[test]
fn grep_limits_long_context_lines_without_hiding_the_match() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::write(
        path.join("ctx.txt"),
        format!("{}\nhit line\n", "c".repeat(60_000)),
    )?;
    let root = path.to_path_buf();
    let output = grep(
        &root,
        ".",
        Query::Grep {
            pattern: "hit",
            include: None,
            context_lines: 1,
            case_insensitive: false,
            regex: false,
        },
    )?;
    let lines: Vec<_> = output.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("ctx.txt-1-c"));
    assert!(lines[0].ends_with("... [line truncated]"));
    assert!(lines[0].len() <= MAX_LINE + "ctx.txt-1-".len());
    assert_eq!(lines[1], "ctx.txt:2:hit line");
    assert!(!output.contains("[output truncated]"));
    Ok(())
}

#[test]
fn context_does_not_consume_room_reserved_for_the_match() -> Result<()> {
    let pattern = Regex::new("hit")?;
    let mut search = Search {
        results: Results {
            text: format!("{}\n", "x".repeat(super::super::MAX_TEXT - 2_000)),
            lines_out: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    search.search_matches(&pattern, 1, &format!("{}\nhit\n", "c".repeat(5_000)), "a");
    assert!(search.results.text.ends_with("a:2:hit\n"));
    assert!(search.results.context_dropped);
    assert_eq!(
        (
            search.results.matched_files,
            search.results.matched_lines,
            search.results.emitted
        ),
        (1, 1, 1)
    );
    // Never show a partial line that ends before its actual match.
    let mut almost_full = Search {
        results: Results {
            text: "x".repeat(super::super::MAX_TEXT - 20),
            ..Default::default()
        },
        ..Default::default()
    };
    almost_full.search_matches(&pattern, 0, "not a short line at all hit", "other");
    assert_eq!(almost_full.next_offset, Some(0));
    assert!(almost_full.stop);
    assert!(!almost_full.results.text.contains("other"));
    assert_eq!(almost_full.results.emitted, 0);
    let mut last_row = Search {
        results: Results {
            lines_out: super::super::MAX_LINES - 1,
            ..Default::default()
        },
        ..Default::default()
    };
    last_row.search_matches(&pattern, 1, "context\nhit", "row");
    assert!(last_row.results.context_dropped);
    assert_eq!(last_row.results.text, "row:2:hit\n");
    assert_eq!(
        (
            last_row.results.matched_files,
            last_row.results.matched_lines,
            last_row.results.emitted
        ),
        (1, 1, 1)
    );
    Ok(())
}

#[test]
fn include_ignored_searches_build_and_cache_directories() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::create_dir_all(path.join("build/gen"))?;
    std::fs::create_dir_all(path.join("target"))?;
    std::fs::write(path.join("build/gen/a.rs"), "needle in build\n")?;
    std::fs::write(path.join("target/t.rs"), "needle in target\n")?;
    std::fs::write(path.join("src.rs"), "")?;
    let root = path.to_path_buf();
    let hint =
        "[no matches]\n[build or cache directories skipped, retry with include_ignored=true]\n";
    assert_eq!(glob(&root, ".", "build/**")?, hint);
    assert_eq!(
        text(glob_with(&root, ".", "build/**", ignored_opts())?),
        "build/gen/a.rs\n"
    );
    let included = Query::Grep {
        pattern: "needle",
        include: Some("build/**"),
        context_lines: 0,
        case_insensitive: false,
        regex: false,
    };
    assert_eq!(grep(&root, ".", included)?, hint);
    assert_eq!(
        grep_ignored(&root, ".", included)?,
        "build/gen/a.rs:1:needle in build\n"
    );
    assert_eq!(
        grep_ignored(&root, ".", query("needle"))?,
        "build/gen/a.rs:1:needle in build\ntarget/t.rs:1:needle in target\n"
    );
    Ok(())
}

#[test]
fn pagination_offsets_and_modes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    let names = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"];
    for name in names {
        std::fs::write(path.join(name), format!("needle {name}\nsecond {name}\n"))?;
    }
    let root = path.to_path_buf();
    let paths: Vec<_> = names.iter().map(|name| (*name).to_owned()).collect();
    let grep_lines: Vec<_> = names
        .iter()
        .map(|name| format!("{name}:1:needle {name}"))
        .collect();

    let first = glob(&root, ".", "*.txt")?;
    assert_eq!(first.lines().collect::<Vec<_>>(), paths);
    let page = glob_with(
        &root,
        ".",
        "*.txt",
        Options {
            offset: 2,
            limit: 2,
            ..opts()
        },
    )?;
    assert_eq!(text(page), "c.txt\nd.txt\n[next_offset: 4]\n");
    let last = glob_with(
        &root,
        ".",
        "*.txt",
        Options {
            offset: 4,
            limit: 2,
            ..opts()
        },
    )?;
    assert_eq!(text(last), "e.txt\n");
    let past = glob_with(
        &root,
        ".",
        "*.txt",
        Options {
            offset: 10,
            limit: 2,
            ..opts()
        },
    )?;
    assert_eq!(text(past), "[no matches]\n");
    let count = glob_with(
        &root,
        ".",
        "*.txt",
        Options {
            mode: "count",
            ..opts()
        },
    )?;
    assert_eq!(text(count), "[total: 5 files]\n");

    assert_eq!(
        grep(&root, ".", query("needle"))?,
        format!("{}\n", grep_lines.join("\n"))
    );
    let page = grep_with(
        &root,
        ".",
        query("needle"),
        Options {
            offset: 1,
            limit: 2,
            ..opts()
        },
    )?;
    assert_eq!(
        text(page),
        format!("{}\n{}\n[next_offset: 3]\n", grep_lines[1], grep_lines[2])
    );
    let last = grep_with(
        &root,
        ".",
        query("needle"),
        Options {
            offset: 3,
            limit: 2,
            ..opts()
        },
    )?;
    assert_eq!(
        text(last),
        format!("{}\n{}\n", grep_lines[3], grep_lines[4])
    );
    let files = grep_with(
        &root,
        ".",
        query("needle"),
        Options {
            mode: "files_with_matches",
            ..opts()
        },
    )?;
    assert_eq!(text(files), format!("{}\n", paths.join("\n")));
    let files_page = grep_with(
        &root,
        ".",
        query("needle"),
        Options {
            mode: "files_with_matches",
            offset: 1,
            limit: 2,
            ..opts()
        },
    )?;
    assert_eq!(text(files_page), "b.txt\nc.txt\n[next_offset: 3]\n");
    let count = grep_with(
        &root,
        ".",
        query("needle"),
        Options {
            mode: "count",
            ..opts()
        },
    )?;
    assert_eq!(
        text(count),
        format!(
            "{}\n[total: 5 matches in 5 files]\n",
            paths
                .iter()
                .map(|path| format!("{path}:1"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    );
    assert!(
        glob_with(
            &root,
            ".",
            "*.txt",
            Options {
                mode: "files_with_matches",
                ..opts()
            }
        )
        .is_err()
    );
    assert!(
        grep_with(
            &root,
            ".",
            query("needle"),
            Options {
                mode: "bogus",
                ..opts()
            }
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn pagination_long_lines_and_context_do_not_consume_match_slots() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    let long = format!("{}hit{}", "x".repeat(6_000), "y".repeat(100));
    std::fs::write(
        path.join("long.txt"),
        format!("{long}\nno\nhit\nmid\nhit\n"),
    )?;
    let root = path.to_path_buf();
    let hit = Query::Grep {
        pattern: "hit",
        include: None,
        context_lines: 1,
        case_insensitive: false,
        regex: false,
    };
    let first = text(grep_with(&root, ".", hit, Options { limit: 1, ..opts() })?);
    assert!(first.lines().any(|line| line.starts_with("long.txt:1:...")));
    assert!(first.lines().any(|line| line == "long.txt-2-no"));
    assert_eq!(next_offset(&first), Some(1));
    let second = text(grep_with(
        &root,
        ".",
        hit,
        Options {
            offset: 1,
            limit: 1,
            ..opts()
        },
    )?);
    assert!(second.lines().any(|line| line == "long.txt:3:hit"));
    assert_eq!(next_offset(&second), Some(2));
    let third = text(grep_with(
        &root,
        ".",
        hit,
        Options {
            offset: 2,
            limit: 1,
            ..opts()
        },
    )?);
    assert!(third.lines().any(|line| line == "long.txt:5:hit"));
    assert_eq!(next_offset(&third), None);
    Ok(())
}

#[test]
fn count_mode_pages_files_but_reports_full_scanned_totals() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::write(path.join("a.txt"), "hit\nhit\n")?;
    std::fs::write(path.join("b.txt"), "hit\n")?;
    std::fs::write(path.join("c.txt"), "hit\nhit\nhit\n")?;
    let root = path.to_path_buf();
    let out = text(grep_with(
        &root,
        ".",
        query("hit"),
        Options {
            mode: "count",
            offset: 1,
            limit: 1,
            ..opts()
        },
    )?);
    assert_eq!(
        out,
        "b.txt:1\n[total: 6 matches in 3 files]\n[next_offset: 2]\n"
    );
    Ok(())
}

#[test]
fn gitignore_layers_negation_include_ignored_and_exclude() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::create_dir_all(path.join("ignored"))?;
    std::fs::create_dir_all(path.join("other"))?;
    std::fs::create_dir_all(path.join("sub"))?;
    std::fs::write(path.join(".gitignore"), "*.log\nignored/\n")?;
    std::fs::write(path.join("sub/.gitignore"), "local.txt\n!keep.log\n")?;
    std::fs::write(path.join("keep.txt"), "rule-needle keep\n")?;
    std::fs::write(path.join("drop.log"), "rule-needle drop\n")?;
    std::fs::write(path.join("ignored/inside.txt"), "rule-needle ignored\n")?;
    std::fs::write(path.join("other/local.txt"), "rule-needle other\n")?;
    std::fs::write(path.join("sub/local.txt"), "rule-needle nested-local\n")?;
    std::fs::write(path.join("sub/keep.txt"), "rule-needle nested-keep\n")?;
    std::fs::write(path.join("sub/keep.log"), "rule-needle nested-negated\n")?;
    std::fs::write(path.join(".env"), "rule-needle env\n")?;
    let root = path.to_path_buf();

    let default = grep(&root, ".", query("rule-needle"))?;
    for present in [
        ".env",
        "keep.txt",
        "other/local.txt",
        "sub/keep.txt",
        "sub/keep.log",
    ] {
        assert!(default.contains(present), "{default}");
    }
    for absent in ["drop.log", "ignored/inside.txt", "sub/local.txt"] {
        assert!(!default.contains(absent), "{default}");
    }
    let ignored = grep_ignored(&root, ".", query("rule-needle"))?;
    for present in [
        ".env",
        "keep.txt",
        "drop.log",
        "ignored/inside.txt",
        "other/local.txt",
        "sub/local.txt",
        "sub/keep.txt",
        "sub/keep.log",
    ] {
        assert!(ignored.contains(present), "{ignored}");
    }
    assert_eq!(
        glob(&root, ".", "*.txt")?,
        "keep.txt\nother/local.txt\nsub/keep.txt\n"
    );
    assert_eq!(
        text(glob_with(&root, ".", "*.txt", ignored_opts())?),
        "ignored/inside.txt\nkeep.txt\nother/local.txt\nsub/keep.txt\nsub/local.txt\n"
    );
    let excluded = text(grep_with(
        &root,
        ".",
        query("rule-needle"),
        Options {
            exclude: Some("*.txt"),
            ..opts()
        },
    )?);
    assert!(!excluded.contains("keep.txt"));
    assert!(!excluded.contains("other/local.txt"));
    assert!(!excluded.contains("sub/local.txt"));
    assert!(!excluded.contains("drop.log"));
    assert!(excluded.contains("sub/keep.log:1:rule-needle"));
    let excluded_log = grep_with(
        &root,
        ".",
        query("rule-needle"),
        Options {
            include_ignored: true,
            exclude: Some("*.log"),
            ..opts()
        },
    )?;
    let excluded_log = text(excluded_log);
    assert!(!excluded_log.contains("drop.log"));
    assert!(!excluded_log.contains("keep.log"));
    for present in ["keep.txt", "ignored/inside.txt", "sub/local.txt"] {
        assert!(excluded_log.contains(present));
    }
    assert_eq!(
        text(glob_with(
            &root,
            ".",
            "*.txt",
            Options {
                exclude: Some("keep.txt"),
                ..opts()
            }
        )?),
        "other/local.txt\n"
    );
    assert_eq!(
        text(glob_with(
            &root,
            ".",
            "*.txt",
            Options {
                exclude: Some("other/*"),
                ..opts()
            }
        )?),
        "keep.txt\nsub/keep.txt\n"
    );
    Ok(())
}

#[test]
fn gitignore_does_not_follow_symlinks() -> Result<()> {
    let outer = tempfile::tempdir()?;
    let ignored_target = outer.path().join("ignore");
    std::fs::write(&ignored_target, "private.txt\n")?;
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::write(path.join("private.txt"), "rule-needle visible\n")?;
    symlink(&ignored_target, path.join(".gitignore"))?;
    let root = path.to_path_buf();
    assert_eq!(
        grep(&root, ".", query("rule-needle"))?,
        "private.txt:1:rule-needle visible\n"
    );
    Ok(())
}

#[test]
fn budget_cursor_resumes_entries_files_bytes_and_counts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(tmp.path().join(name), "hit\n")?;
    }
    let root = tmp.path().to_path_buf();
    let pattern = Regex::new("hit")?;

    let mut entries = Search {
        grep: Some(Grep {
            pattern: pattern.clone(),
            context_lines: 0,
        }),
        entries: MAX_ENTRIES - 2,
        ..Default::default()
    };
    entries.walk_dir(&root, "", 0)?;
    let first = text(entries.finish());
    let first_lines: Vec<_> = first
        .lines()
        .filter(|line| !line.starts_with('['))
        .map(str::to_owned)
        .collect();
    assert_eq!(first_lines.len(), 2, "{first}");
    assert_eq!(next_offset(&first), Some(2));
    let token = next_cursor(&first).context("missing cursor")?.to_owned();
    let resumed = grep_with(
        &root,
        ".",
        query("hit"),
        Options {
            offset: 2,
            cursor: Some(&token),
            ..opts()
        },
    )?;
    let mut combined = first_lines;
    combined.extend(text(resumed).lines().map(str::to_owned));
    combined.sort();
    assert_eq!(
        combined,
        [
            "a.txt:1:hit".to_owned(),
            "b.txt:1:hit".to_owned(),
            "c.txt:1:hit".to_owned(),
        ]
    );

    let mut files = Search {
        grep: Some(Grep {
            pattern: pattern.clone(),
            context_lines: 0,
        }),
        files: MAX_FILES - 1,
        ..Default::default()
    };
    files.walk_dir(&root, "", 0)?;
    let first = text(files.finish());
    assert_eq!(next_offset(&first), Some(1));
    let token = next_cursor(&first).context("missing cursor")?.to_owned();
    let resumed = grep_with(
        &root,
        ".",
        query("hit"),
        Options {
            offset: 1,
            cursor: Some(&token),
            ..opts()
        },
    )?;
    assert_eq!(text(resumed), "b.txt:1:hit\nc.txt:1:hit\n");

    let mut bytes = Search {
        grep: Some(Grep {
            pattern: pattern.clone(),
            context_lines: 0,
        }),
        scanned_bytes: MAX_SCAN_BYTES - 5,
        ..Default::default()
    };
    bytes.walk_dir(&root, "", 0)?;
    let first = text(bytes.finish());
    assert_eq!(next_offset(&first), Some(1));
    let token = next_cursor(&first).context("missing cursor")?.to_owned();
    let resumed = grep_with(
        &root,
        ".",
        query("hit"),
        Options {
            offset: 1,
            cursor: Some(&token),
            ..opts()
        },
    )?;
    assert_eq!(text(resumed), "b.txt:1:hit\nc.txt:1:hit\n");

    let mut count = Search {
        grep: Some(Grep {
            pattern: pattern.clone(),
            context_lines: 0,
        }),
        mode: Mode::Count,
        files: MAX_FILES - 1,
        ..Default::default()
    };
    count.walk_dir(&root, "", 0)?;
    let first = text(count.finish());
    assert!(
        first.contains("[partial: 1 matches in 1 files]\n"),
        "{first}"
    );
    assert_eq!(next_offset(&first), Some(1));
    let token = next_cursor(&first).context("missing cursor")?.to_owned();
    let resumed = grep_with(
        &root,
        ".",
        query("hit"),
        Options {
            mode: "count",
            offset: 1,
            cursor: Some(&token),
            ..opts()
        },
    )?;
    assert_eq!(
        text(resumed),
        "b.txt:1\nc.txt:1\n[total: 3 matches in 3 files]\n"
    );

    let mut glob_count = Search {
        filter: Some(GlobFilter::new("*.txt")?),
        mode: Mode::Count,
        entries: MAX_ENTRIES - 2,
        ..Default::default()
    };
    glob_count.walk_dir(&root, "", 0)?;
    let first = text(glob_count.finish());
    assert_eq!(next_offset(&first), None);
    assert!(first.contains("[partial: 2 files]\n"), "{first}");
    let token = next_cursor(&first).context("missing cursor")?.to_owned();
    let resumed = glob_with(
        &root,
        ".",
        "*.txt",
        Options {
            mode: "count",
            cursor: Some(&token),
            ..opts()
        },
    )?;
    assert_eq!(text(resumed), "[total: 3 files]\n");

    let bad = Options {
        cursor: Some("v1:0:0:0:0:0:2e2e:"),
        ..opts()
    };
    assert!(grep_with(&root, ".", query("hit"), bad).is_err());
    Ok(())
}

#[test]
fn count_pagination_with_budget_cursor_does_not_skip_or_duplicate() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(tmp.path().join(name), "hit\n")?;
    }
    let root = tmp.path().to_path_buf();
    let pattern = Regex::new("hit")?;
    let mut search = Search {
        grep: Some(Grep {
            pattern: pattern.clone(),
            context_lines: 0,
        }),
        mode: Mode::Count,
        limit: 1,
        files: MAX_FILES - 1,
        ..Default::default()
    };
    search.walk_dir(&root, "", 0)?;
    let first = text(search.finish());
    assert!(first.starts_with("a.txt:1\n"), "{first}");
    assert!(
        first.contains("[partial: 1 matches in 1 files]\n"),
        "{first}"
    );
    assert_eq!(next_offset(&first), Some(1));
    let token = next_cursor(&first).context("missing cursor")?.to_owned();
    let resumed = grep_with(
        &root,
        ".",
        query("hit"),
        Options {
            mode: "count",
            offset: 1,
            limit: 1,
            cursor: Some(&token),
            ..opts()
        },
    )?;
    assert_eq!(
        text(resumed),
        "b.txt:1\n[total: 3 matches in 3 files]\n[next_offset: 2]\n"
    );
    Ok(())
}

#[test]
fn displayed_paths_round_trip_for_special_relative_names() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    for name in ["@at", "~", "plain"] {
        std::fs::write(root.join(name), "hit\n")?;
    }
    assert_eq!(
        grep(&root, ".", query("hit"))?,
        "./@at:1:hit\nplain:1:hit\n./~:1:hit\n"
    );
    for (display, name) in [("./@at", "@at"), ("plain", "plain"), ("./~", "~")] {
        assert_eq!(resolve_path(&root, display)?, root.join(name));
    }
    Ok(())
}

#[test]
fn displayed_paths_round_trip_for_special_roots_and_single_files() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    std::fs::create_dir(root.join("@dir"))?;
    std::fs::create_dir(root.join("~"))?;
    std::fs::write(root.join("@dir/file"), "hit\n")?;
    std::fs::write(root.join("~/file"), "hit\n")?;
    std::fs::write(root.join("@literal"), "hit\n")?;
    std::fs::write(root.join("file"), "hit\n")?;

    assert_eq!(
        grep(&root.join("@dir"), "./@dir", query("hit"))?,
        "./@dir/file:1:hit\n"
    );
    assert_eq!(resolve_path(&root, "./@dir/file")?, root.join("@dir/file"));
    assert_eq!(
        grep(&root.join("~"), "./~", query("hit"))?,
        "./~/file:1:hit\n"
    );
    assert_eq!(resolve_path(&root, "./~/file")?, root.join("~/file"));

    assert_eq!(
        grep(&root.join("@literal"), "./@literal", query("hit"))?,
        "./@literal:1:hit\n"
    );
    assert_eq!(resolve_path(&root, "./@literal")?, root.join("@literal"));
    assert_eq!(
        grep(&root.join("file"), "@file", query("hit"))?,
        "@file:1:hit\n"
    );
    assert_eq!(resolve_path(&root, "@file")?, root.join("file"));
    assert_eq!(
        grep(&root.join("@literal"), "@@literal", query("hit"))?,
        "@@literal:1:hit\n"
    );
    assert_eq!(resolve_path(&root, "@@literal")?, root.join("@literal"));
    Ok(())
}

#[test]
fn displayed_file_urls_round_trip_for_special_characters() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let dir = root.join("dir #% space");
    std::fs::create_dir(&dir)?;
    let file = dir.join(if cfg!(windows) {
        "a #% space.txt"
    } else {
        "a #?% space.txt"
    });
    std::fs::write(&file, "hit\n")?;
    let dir_url = reqwest::Url::from_directory_path(&dir).unwrap();
    let file_url = reqwest::Url::from_file_path(&file).unwrap();

    let base = dir_url.as_str();
    for path in [
        base.to_owned(),
        format!("@{base}"),
        base.trim_end_matches('/').to_owned(),
    ] {
        let prefix = if path.starts_with('@') { "@" } else { "" };
        let output = grep(&dir, &path, query("hit"))?;
        assert_eq!(output, format!("{prefix}{file_url}:1:hit\n"), "{path}");
        let displayed = output.strip_suffix(":1:hit\n").context("grep line")?;
        assert_eq!(resolve_path(&root, displayed)?, file);
    }

    for path in [file_url.to_string(), format!("@{file_url}")] {
        let output = grep(&file, &path, query("hit"))?;
        assert_eq!(output, format!("{path}:1:hit\n"), "{path}");
        let displayed = output.strip_suffix(":1:hit\n").context("grep line")?;
        assert_eq!(resolve_path(&root, displayed)?, file);
    }
    Ok(())
}

#[test]
fn text_budget_pagination_resumes_without_loss_or_duplicates() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let total = 600;
    let contents: Vec<String> = (1..=total)
        .map(|i| format!("hit-{i:04}-{}", "x".repeat(64)))
        .collect();
    std::fs::write(root.join("lines.txt"), format!("{}\n", contents.join("\n")))?;
    let mut offset = 0;
    let mut cursor = None;
    let mut collected = Vec::new();
    let mut pages = 0;
    loop {
        let page = text(grep_with(
            &root,
            ".",
            query("hit"),
            Options {
                offset,
                cursor: cursor.as_deref(),
                ..opts()
            },
        )?);
        pages += 1;
        assert!(pages < 10);
        assert!(page.len() <= super::super::MAX_TEXT + 160, "{}", page.len());
        collected.extend(
            page.lines()
                .filter(|line| !line.starts_with('['))
                .map(str::to_owned),
        );
        let Some(next) = next_offset(&page) else {
            break;
        };
        cursor = next_cursor(&page).map(str::to_owned);
        offset = next;
    }
    assert!(pages > 1);
    let expected: Vec<String> = (1..=total)
        .map(|i| format!("lines.txt:{i}:hit-{i:04}-{}", "x".repeat(64)))
        .collect();
    assert_eq!(collected, expected);
    Ok(())
}
