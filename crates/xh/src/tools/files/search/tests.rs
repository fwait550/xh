use super::*;
use std::os::unix::fs::{MetadataExt, symlink};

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

fn open(path: &Path) -> Result<File> {
    Ok(File::open(path)?)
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
    root: &File,
    path: &str,
    pattern: &str,
    options: Options<'_>,
) -> Result<super::super::Output> {
    run(root, path, None, Query::Glob { pattern }, options)
}

fn glob(root: &File, path: &str, pattern: &str) -> Result<String> {
    Ok(text(glob_with(root, path, pattern, opts())?))
}

fn grep_with(
    root: &File,
    path: &str,
    query: Query<'_>,
    options: Options<'_>,
) -> Result<super::super::Output> {
    run(root, path, None, query, options)
}

fn grep(root: &File, path: &str, query: Query<'_>) -> Result<String> {
    Ok(text(grep_with(root, path, query, opts())?))
}

fn grep_ignored(root: &File, path: &str, query: Query<'_>) -> Result<String> {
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
    let root = open(path)?;

    let expected = ".hidden/y.rs\nmain.rs\nsrc/a.rs\nsrc/a/x.rs\nsrc/lib.rs\n";
    assert_eq!(glob(&root, ".", "*.rs")?, expected);
    assert_eq!(glob(&root, ".", "**/*.rs")?, expected);
    assert_eq!(glob(&root, ".", "src/*.rs")?, "src/a.rs\nsrc/lib.rs\n");
    let target = open(&path.join("target"))?;
    assert_eq!(glob(&target, "target", "*.rs")?, "target/gen.rs\n");
    let file = open(&path.join("main.rs"))?;
    assert_eq!(glob(&file, "main.rs", "*.rs")?, "main.rs\n");
    Ok(())
}

#[test]
fn scan_limits_preserve_the_results_already_found() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for file in ["a", "b", "c"] {
        std::fs::write(tmp.path().join(file), "hit\n")?;
    }
    let root = open(tmp.path())?;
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
    let root = open(tmp.path())?;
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
    let root = open(tmp.path())?;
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
    let root = open(path)?;

    let literal = Query::Grep {
        pattern: "alpha",
        include: None,
        context_lines: 0,
        case_insensitive: false,
        regex: false,
    };
    assert_eq!(
        grep(&root, ".", literal)?,
        "docs/note.txt:1:alpha in docs\nsrc/lib.rs:1:fn alpha() {}\n"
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
    let src = open(&path.join("src"))?;
    assert_eq!(grep(&src, "src", literal)?, "src/lib.rs:1:fn alpha() {}\n");
    let file = open(&path.join("src/lib.rs"))?;
    assert_eq!(
        grep(&file, "src/lib.rs", literal)?,
        "src/lib.rs:1:fn alpha() {}\n"
    );
    assert!(
        run(
            &root,
            ".",
            None,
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
            None,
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
fn grep_skips_binary_oversized_and_linked_files() -> Result<()> {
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
    let root = open(path)?;
    assert_eq!(
        grep(&root, ".", query("needle"))?,
        "ok.txt:1:needle\nreal/a.txt:1:needle\n[skipped: 2 binary, 1 oversized]\n"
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
    let root = open(tmp.path())?;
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
fn nested_and_root_profiles_are_protected() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::create_dir(path.join("private"))?;
    std::fs::write(path.join("private/secret.txt"), "needle secret\n")?;
    std::fs::write(path.join("public.txt"), "needle public\n")?;
    let root = open(path)?;
    let needle = query("needle");
    assert_eq!(
        grep(&root, ".", needle)?,
        "private/secret.txt:1:needle secret\npublic.txt:1:needle public\n"
    );
    let private = std::fs::metadata(path.join("private"))?;
    let profile = Some((private.dev(), private.ino()));
    assert_eq!(
        text(run(&root, ".", profile, needle, opts())?),
        "public.txt:1:needle public\n[skipped: 1 protected]\n"
    );
    assert_eq!(
        text(run(&root, ".", profile, needle, ignored_opts())?),
        "public.txt:1:needle public\n[skipped: 1 protected]\n"
    );
    let root_meta = root.metadata()?;
    assert!(
        run(
            &root,
            ".",
            Some((root_meta.dev(), root_meta.ino())),
            needle,
            opts()
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn search_skips_fs_device_dirs_and_depth_overflow() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    for dir in ["proc", "sys", "dev", "etc"] {
        std::fs::create_dir(path.join(dir))?;
    }
    std::fs::write(path.join("proc/x"), "needle\n")?;
    std::fs::write(path.join("etc/ok"), "needle\n")?;
    let root = open(path)?;
    let needle = query("needle");
    assert_eq!(grep(&root, "/", needle)?, "/etc/ok:1:needle\n");
    assert_eq!(grep_ignored(&root, "/", needle)?, "/etc/ok:1:needle\n");

    let deep = tempfile::tempdir()?;
    let mut dir = deep.path().to_path_buf();
    for _ in 0..MAX_DEPTH + 1 {
        dir.push("d");
        std::fs::create_dir(&dir)?;
    }
    std::fs::write(dir.join("deep.txt"), "needle\n")?;
    let deep_root = open(deep.path())?;
    assert_eq!(
        grep(&deep_root, ".", needle)?,
        "[no matches]\n[scan truncated, partial results]\n"
    );
    Ok(())
}

#[test]
fn grep_keeps_matches_near_the_end_of_long_lines_and_limits_them() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    let long = format!("{}needleNearEnd{}", "a".repeat(60_000), "b".repeat(5_000));
    std::fs::write(path.join("long.txt"), format!("{long}\nneedle normal\n"))?;
    let root = open(path)?;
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
    let root = open(path)?;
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
fn include_ignored_searches_skipped_directories_without_weakening_guards() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::create_dir_all(path.join("build/gen"))?;
    std::fs::create_dir_all(path.join("target"))?;
    std::fs::write(path.join("build/gen/a.rs"), "needle in build\n")?;
    std::fs::write(path.join("target/t.rs"), "needle in target\n")?;
    std::fs::write(path.join("src.rs"), "")?;
    let root = open(path)?;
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
    let root = open(path)?;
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
    let root = open(path)?;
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
    let root = open(path)?;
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
    let root = open(path)?;

    let default = grep(&root, ".", query("rule-needle"))?;
    for present in [
        "keep.txt",
        "other/local.txt",
        "sub/keep.txt",
        "sub/keep.log",
    ] {
        assert!(default.contains(present), "{default}");
    }
    for absent in ["drop.log", "ignored/inside.txt", "sub/local.txt", ".env"] {
        assert!(!default.contains(absent), "{default}");
    }
    let ignored = grep_ignored(&root, ".", query("rule-needle"))?;
    for present in [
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
    assert!(!ignored.contains(".env"));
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
fn gitignore_never_reopens_links_or_protected_files() -> Result<()> {
    let outer = tempfile::tempdir()?;
    let ignored_target = outer.path().join("ignore");
    std::fs::write(&ignored_target, "private.txt\n")?;
    let tmp = tempfile::tempdir()?;
    let path = tmp.path();
    std::fs::write(path.join("private.txt"), "rule-needle visible\n")?;
    symlink(&ignored_target, path.join(".gitignore"))?;
    let root = open(path)?;
    assert_eq!(
        grep(&root, ".", query("rule-needle"))?,
        "private.txt:1:rule-needle visible\n"
    );

    let protected_dir = tempfile::tempdir()?;
    let protected_path = protected_dir.path();
    std::fs::write(protected_path.join(".gitignore"), "secret.txt\n")?;
    std::fs::write(protected_path.join("secret.txt"), "rule-needle secret\n")?;
    let ignore_meta = std::fs::metadata(protected_path.join(".gitignore"))?;
    let profile = Some((ignore_meta.dev(), ignore_meta.ino()));
    let root = open(protected_path)?;
    assert_eq!(
        text(run(&root, ".", profile, query("rule-needle"), opts())?),
        "secret.txt:1:rule-needle secret\n[skipped: 1 protected]\n"
    );
    assert_eq!(
        text(run(
            &root,
            ".",
            profile,
            query("rule-needle"),
            ignored_opts()
        )?),
        "secret.txt:1:rule-needle secret\n[skipped: 1 protected]\n"
    );
    Ok(())
}

#[test]
fn budget_cursor_resumes_entries_files_bytes_and_counts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(tmp.path().join(name), "hit\n")?;
    }
    let root = open(tmp.path())?;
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
    let root = open(tmp.path())?;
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
