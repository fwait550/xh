//! Suggestions for simple file inspection and failed formatting checks.
//! This parser is never involved in command execution or permissions.

use serde_json::{Value, json};

const MAX_CONTEXT: usize = 5;

pub(super) fn advice(args: &Value, enabled: impl Fn(&str) -> bool) -> Option<String> {
    let command = args.get("command")?.as_str()?;
    if command.len() > 512 {
        return None;
    }
    let (base, words) = parse(command, false)?;
    let (tool, tool_args) = match words[0].as_str() {
        "ls" => ("read", ls(&words[1..], base.as_deref())?),
        "cat" => (
            "read",
            json!({"path": one_path(&words[1..], base.as_deref())?}),
        ),
        "stat" => (
            "stat",
            json!({"path": one_path(&words[1..], base.as_deref())?}),
        ),
        "grep" => ("grep", grep(&words[1..], base.as_deref(), false)?),
        "rg" => ("grep", grep(&words[1..], base.as_deref(), true)?),
        "find" => ("glob", find(&words[1..], base.as_deref())?),
        _ => return None,
    };
    enabled(tool).then(|| format!("For similar inspections, use `{tool}` {tool_args}."))
}

pub(super) fn formatting_hint(command: &str, output: &str) -> Option<&'static str> {
    let (_, words) = parse(command, true)?;
    match format_check(&words)? {
        Format::Rustfmt if has_rustfmt_diff(output) => Some(
            "Formatting differences reported. Run `rustfmt` on the authorized files, then re-run the check. Do not hand-edit whitespace.",
        ),
        Format::CargoFmt if has_rustfmt_diff(output) => Some(
            "Formatting differences reported. Run `cargo fmt` on the authorized files, then re-run the check. Do not hand-edit whitespace.",
        ),
        Format::Prettier if has_prettier_diff(output) => Some(
            "Formatting differences reported. Run `prettier --write` on the authorized files, then re-run the check. Do not hand-edit whitespace.",
        ),
        _ => None,
    }
}

enum Token {
    Word(String),
    And,
}

fn tokenize(command: &str, allow_globs: bool) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = command.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c == ' ' || c == '\t' {
            chars.next();
            continue;
        }
        if c == '&' {
            chars.next();
            if chars.peek() != Some(&'&') {
                return None;
            }
            chars.next();
            tokens.push(Token::And);
            continue;
        }
        let mut word = String::new();
        while let Some(&c) = chars.peek() {
            if c == ' ' || c == '\t' || c == '&' {
                break;
            }
            if c == '\'' {
                chars.next();
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) if !ch.is_control() => word.push(ch),
                        _ => return None,
                    }
                }
            } else if c == '"' {
                chars.next();
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some(ch) if !ch.is_control() && !matches!(ch, '$' | '`' | '\\') => {
                            word.push(ch)
                        }
                        _ => return None,
                    }
                }
            } else {
                if c.is_control()
                    || matches!(
                        c,
                        '|' | ';' | '<' | '>' | '(' | ')' | '$' | '`' | '\\' | '!' | '#'
                    )
                    || (!allow_globs && matches!(c, '{' | '}' | '[' | ']' | '*' | '?' | '~'))
                {
                    return None;
                }
                word.push(c);
                chars.next();
            }
        }
        tokens.push(Token::Word(word));
    }
    Some(tokens)
}

fn parse(command: &str, allow_globs: bool) -> Option<(Option<String>, Vec<String>)> {
    let tokens = tokenize(command.trim(), allow_globs)?;
    let (base, rest) = match tokens.as_slice() {
        [Token::Word(cd), Token::Word(dir), Token::And, rest @ ..] if cd == "cd" => {
            if !valid_path(dir) {
                return None;
            }
            (Some(dir.clone()), rest)
        }
        _ => (None, tokens.as_slice()),
    };
    if rest.is_empty() {
        return None;
    }
    let mut words = Vec::with_capacity(rest.len());
    for token in rest {
        match token {
            Token::Word(word) => words.push(word.clone()),
            Token::And => return None,
        }
    }
    Some((base, words))
}

fn valid_path(path: &str) -> bool {
    !path.starts_with('-') && super::files::components(path).is_ok()
}

fn strip_dot_prefix(mut path: &str) -> &str {
    while let Some(rest) = path.strip_prefix("./") {
        path = if rest.is_empty() { "." } else { rest };
    }
    path
}

fn path_for(base: Option<&str>, path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let path = if path.starts_with('/') {
        path
    } else {
        strip_dot_prefix(path)
    };
    let joined = match base {
        None => path.to_owned(),
        Some(_) if path.starts_with('/') => path.to_owned(),
        Some(base) => {
            let trimmed = strip_dot_prefix(base).trim_end_matches('/');
            if path == "." {
                if trimmed.is_empty() {
                    "/".to_owned()
                } else {
                    trimmed.to_owned()
                }
            } else if trimmed == "." {
                path.to_owned()
            } else if trimmed.is_empty() {
                format!("/{path}")
            } else {
                format!("{trimmed}/{path}")
            }
        }
    };
    valid_path(&joined).then_some(joined)
}

fn one_path(args: &[String], base: Option<&str>) -> Option<String> {
    if args.len() != 1 {
        return None;
    }
    path_for(base, &args[0])
}

fn ls(args: &[String], base: Option<&str>) -> Option<Value> {
    let mut path: Option<&str> = None;
    let mut options = true;
    for arg in args {
        if options && arg == "--" {
            options = false;
        } else if options && arg.starts_with('-') {
            if arg == "-" || !arg[1..].chars().all(|c| matches!(c, 'a' | 'l' | '1')) {
                return None;
            }
        } else if path.is_some() {
            return None;
        } else {
            path = Some(arg.as_str());
        }
    }
    Some(json!({"path": path_for(base, path.unwrap_or("."))?}))
}

fn grep(args: &[String], base: Option<&str>, ripgrep: bool) -> Option<Value> {
    let mut pattern: Option<&str> = None;
    let mut path: Option<&str> = None;
    let mut recursive = false;
    let mut case_insensitive = false;
    let mut fixed = false;
    let mut files = false;
    let mut context: Option<usize> = None;
    let mut options = true;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        if options && arg == "--" {
            options = false;
            continue;
        }
        if options && arg.starts_with('-') {
            if arg == "-" {
                return None;
            }
            if let Some(long) = arg.strip_prefix("--") {
                let (name, inline) = match long.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (long, None),
                };
                match name {
                    "ignore-case" if inline.is_none() => case_insensitive = true,
                    "fixed-strings" if inline.is_none() => fixed = true,
                    "line-number" if inline.is_none() => {}
                    "recursive" if inline.is_none() && !ripgrep => recursive = true,
                    "files-with-matches" if inline.is_none() => files = true,
                    "after-context" | "context" => {
                        let value = match inline {
                            Some(value) => value,
                            None => {
                                let value = args.get(i)?;
                                i += 1;
                                value.as_str()
                            }
                        };
                        set_context(&mut context, value)?;
                    }
                    _ => return None,
                }
                continue;
            }
            let cluster = &arg[1..];
            let mut offset = 0;
            while offset < cluster.len() {
                let ch = cluster[offset..].chars().next()?;
                offset += ch.len_utf8();
                match ch {
                    'n' => {}
                    'r' | 'R' => {
                        if ripgrep {
                            return None;
                        }
                        recursive = true;
                    }
                    'i' => case_insensitive = true,
                    'F' => fixed = true,
                    'l' => files = true,
                    'A' | 'C' => {
                        let value = if offset < cluster.len() {
                            &cluster[offset..]
                        } else {
                            let value = args.get(i)?;
                            i += 1;
                            value.as_str()
                        };
                        set_context(&mut context, value)?;
                        break;
                    }
                    _ => return None,
                }
            }
            continue;
        }
        if pattern.is_none() {
            pattern = Some(arg);
        } else if path.is_none() {
            path = Some(arg);
        } else {
            return None;
        }
    }
    let pattern = pattern?;
    if pattern.is_empty() || pattern.contains(['\r', '\n']) {
        return None;
    }
    let path_arg = match path {
        Some(path) => path,
        None if recursive || ripgrep => ".",
        None => return None,
    };
    let check = strip_dot_prefix(path_arg);
    if !ripgrep && !recursive && (check == "." || check.ends_with('/') || check.ends_with("/.")) {
        return None;
    }
    if !ripgrep
        && !fixed
        && pattern
            .chars()
            .any(|c| matches!(c, '.' | '*' | '[' | ']' | '^' | '$' | '\\'))
    {
        return None;
    }
    let path = path_for(base, path_arg)?;
    let mut value = json!({"pattern": pattern, "path": path});
    if let Some(lines) = context.filter(|&lines| lines > 0) {
        value["context_lines"] = json!(lines);
    }
    if case_insensitive {
        value["case_insensitive"] = json!(true);
    }
    if ripgrep && !fixed {
        value["regex"] = json!(true);
    }
    if files {
        value["mode"] = json!("files_with_matches");
    }
    Some(value)
}

fn set_context(slot: &mut Option<usize>, value: &str) -> Option<()> {
    let lines = value.parse::<usize>().ok()?;
    if lines > MAX_CONTEXT || slot.is_some() {
        return None;
    }
    *slot = Some(lines);
    Some(())
}

fn find(args: &[String], base: Option<&str>) -> Option<Value> {
    let (path_arg, expr) = args.split_first()?;
    if path_arg == "--" || path_arg.starts_with('-') {
        return None;
    }
    let mut pattern: Option<&str> = None;
    let mut type_file = false;
    let mut printed = false;
    let mut i = 0;
    while i < expr.len() {
        match expr[i].as_str() {
            "-type" => {
                i += 1;
                if type_file || expr.get(i).map(String::as_str) != Some("f") {
                    return None;
                }
                type_file = true;
            }
            "-name" => {
                i += 1;
                let value = expr.get(i)?;
                if pattern.is_some() || value.is_empty() || value.contains('/') {
                    return None;
                }
                pattern = Some(value.as_str());
            }
            "-print" => {
                if printed {
                    return None;
                }
                printed = true;
            }
            _ => return None,
        }
        i += 1;
    }
    if !type_file {
        return None;
    }
    let pattern = pattern?;
    let path = path_for(base, path_arg)?;
    Some(json!({"pattern": pattern, "path": path}))
}

#[derive(Clone, Copy)]
enum Format {
    Rustfmt,
    CargoFmt,
    Prettier,
}

fn format_check(words: &[String]) -> Option<Format> {
    let first = words.first()?.as_str();
    match first {
        "rustfmt" => {
            let check = words[1..]
                .iter()
                .any(|arg| arg == "--check" || arg == "--emit=check")
                || words
                    .windows(2)
                    .any(|pair| pair[0] == "--emit" && pair[1] == "check");
            check.then_some(Format::Rustfmt)
        }
        "cargo" if words.get(1).map(String::as_str) == Some("fmt") => words[2..]
            .iter()
            .any(|arg| arg == "--check")
            .then_some(Format::CargoFmt),
        _ => {
            let index = match (first, words.get(1).map(String::as_str)) {
                ("prettier", _) => 1,
                ("npx" | "bunx" | "pnpx", Some("prettier")) => 2,
                ("pnpm", Some("exec")) if words.get(2).map(String::as_str) == Some("prettier") => 3,
                ("yarn", Some("prettier")) => 2,
                _ => return None,
            };
            words[index..]
                .iter()
                .any(|arg| arg == "--check" || arg == "-c")
                .then_some(Format::Prettier)
        }
    }
}

fn has_rustfmt_diff(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.trim_start().starts_with("Diff in "))
}

fn has_prettier_diff(output: &str) -> bool {
    output.contains("Code style issues") || output.contains("Prettier with --write")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn enabled(name: &str) -> bool {
        matches!(name, "read" | "stat" | "grep" | "glob")
    }

    fn suggested(command: &str) -> Option<(String, Value)> {
        let text = advice(&json!({"command": command}), enabled)?;
        let start = text.find('{')?;
        let end = text.rfind('}')?;
        let args = serde_json::from_str(&text[start..=end]).ok()?;
        Some((text, args))
    }

    fn expect(command: &str, tool: &str, args: Value) {
        let (text, found) =
            suggested(command).unwrap_or_else(|| panic!("missing advice for {command}"));
        assert!(text.contains(&format!("`{tool}`")), "{text}");
        assert!(text.starts_with("For similar inspections"), "{text}");
        assert!(
            !text.contains("not run") && !text.contains("was not executed"),
            "{text}"
        );
        assert_eq!(found, args, "{command}");
    }

    fn rejects(command: &str) {
        assert_eq!(suggested(command), None, "{command}");
    }

    #[test]
    fn suggests_tested_shell_commands() {
        expect(
            "cd crates/xh && grep -n 'literal' -A5 src/main.rs",
            "grep",
            json!({
                "pattern": "literal",
                "path": "crates/xh/src/main.rs",
                "context_lines": 5
            }),
        );
        expect("ls -la", "read", json!({"path": "."}));
        expect(
            "cd crates/xh && ls -la",
            "read",
            json!({"path": "crates/xh"}),
        );
        expect(
            "cd crates/xh && cat src/main.rs",
            "read",
            json!({"path": "crates/xh/src/main.rs"}),
        );
        expect("cat 'my file.txt'", "read", json!({"path": "my file.txt"}));
        expect("cat ./src/main.rs", "read", json!({"path": "src/main.rs"}));
        expect("ls -l -a src", "read", json!({"path": "src"}));
        expect("stat Cargo.toml", "stat", json!({"path": "Cargo.toml"}));
        expect(
            "cd src && stat main.rs",
            "stat",
            json!({"path": "src/main.rs"}),
        );
    }

    #[test]
    fn suggests_simple_grep_and_rg_search() {
        expect(
            "grep -n 'literal' -A5 src/main.rs",
            "grep",
            json!({"pattern": "literal", "path": "src/main.rs", "context_lines": 5}),
        );
        expect(
            "grep -rn 'TODO' src",
            "grep",
            json!({"pattern": "TODO", "path": "src"}),
        );
        expect(
            "grep -rn 'TODO'",
            "grep",
            json!({"pattern": "TODO", "path": "."}),
        );
        expect(
            "grep -n 'foo' -i src/lib.rs",
            "grep",
            json!({"pattern": "foo", "path": "src/lib.rs", "case_insensitive": true}),
        );
        expect(
            "grep -C 3 'foo' src/lib.rs",
            "grep",
            json!({"pattern": "foo", "path": "src/lib.rs", "context_lines": 3}),
        );
        expect(
            "grep -F 'a.b' src/lib.rs",
            "grep",
            json!({"pattern": "a.b", "path": "src/lib.rs"}),
        );
        expect(
            "grep --ignore-case --after-context=2 'foo' src/lib.rs",
            "grep",
            json!({"pattern": "foo", "path": "src/lib.rs", "context_lines": 2, "case_insensitive": true}),
        );
        expect(
            "grep -rl 'TODO' src",
            "grep",
            json!({"pattern": "TODO", "path": "src", "mode": "files_with_matches"}),
        );
        expect(
            "rg 'foo.*bar' src",
            "grep",
            json!({"pattern": "foo.*bar", "path": "src", "regex": true}),
        );
        expect(
            "rg -F 'a.b' src/lib.rs",
            "grep",
            json!({"pattern": "a.b", "path": "src/lib.rs"}),
        );
        expect(
            "rg -n -i 'literal' -A 5 .",
            "grep",
            json!({"pattern": "literal", "path": ".", "context_lines": 5, "case_insensitive": true, "regex": true}),
        );
        expect(
            "rg -l 'literal' .",
            "grep",
            json!({"pattern": "literal", "path": ".", "regex": true, "mode": "files_with_matches"}),
        );
        expect(
            "cd crates/xh && rg -n 'literal' src/main.rs",
            "grep",
            json!({"pattern": "literal", "path": "crates/xh/src/main.rs", "regex": true}),
        );
    }

    #[test]
    fn suggests_simple_find_as_glob() {
        expect(
            "find src -type f -name '*.rs'",
            "glob",
            json!({"pattern": "*.rs", "path": "src"}),
        );
        expect(
            "cd crates/xh && find . -name '*.rs' -type f -print",
            "glob",
            json!({"pattern": "*.rs", "path": "crates/xh"}),
        );
        expect(
            "find . -type f -name '*.toml'",
            "glob",
            json!({"pattern": "*.toml", "path": "."}),
        );
    }

    #[test]
    fn rejects_unsafe_unsupported_or_disabled_forms() {
        for command in [
            "",
            "ls -laR",
            "ls --color",
            "ls -l src tests",
            "cat",
            "cat -n src/main.rs",
            "cat a b",
            "cat > out",
            "cat src/main.rs | head",
            "cat src/main.rs; ls",
            "cat src/main.rs && ls",
            "cat $(echo src/main.rs)",
            "cat $FILE",
            "cat *.rs",
            "cat ~/secret",
            "cat 'a\nb'",
            "cat src/main.rs\nls",
            "cat src/../secret",
            "cat .env",
            "cat .env.local",
            "cat id_rsa",
            "cat key.pem",
            "cat .git/config",
            "ls .ssh",
            "stat .config/x",
            "cd .git && cat config",
            "cat /proc/self/environ",
            "stat -c %s src/main.rs",
            "find . -name '*.rs'",
            "find . -type d -name src",
            "find . -type f -name 'src/*.rs'",
            "find . -type f -name '*.rs' -maxdepth 1",
            "find . -type f -iname '*.rs'",
            "grep 'a.b' src/main.rs",
            "grep -n 'literal' .",
            "grep -n 'literal' src/",
            "grep -n 'literal'",
            "grep -A6 'literal' src/main.rs",
            "grep -B2 'literal' src/main.rs",
            "grep -A2 -C2 'literal' src/main.rs",
            "grep -c 'literal' src/main.rs",
            "grep -e literal src/main.rs",
            "rg -g '*.rs' 'literal' .",
            "rg -r x 'literal' .",
            "rg 'literal' a b",
            "cd .. && cat src/main.rs",
            "cd src && cat ../main.rs",
            "cd src && grep -n 'literal' .",
            "cd src && cd tests && ls",
            "git status",
            "cargo test",
            "cargo fmt -- --check",
            "sed -n '1p' src/main.rs",
            "echo ls",
            "cat \"$HOME/x\"",
            "cat `echo x`",
        ] {
            rejects(command);
        }
        assert_eq!(advice(&json!({}), enabled), None);
        assert_eq!(advice(&json!({"command": 1}), enabled), None);
        assert_eq!(
            advice(&json!({"command": "cat src/main.rs"}), |_| false),
            None
        );
        assert_eq!(advice(&json!({"command": "ls -la"}), |n| n == "stat"), None);
        assert_eq!(
            advice(&json!({"command": "find . -type f -name '*.rs'"}), |n| n
                == "read"),
            None
        );
        assert!(advice(&json!({"command": "rg 'x' ."}), |n| n == "grep").is_some());
    }

    #[test]
    fn formatting_hints_require_real_check_diff() {
        let rust_diff =
            "Diff in /tmp/a.rs:1:\n\x1b[31m-fn main(){}\n\x1b[0m\x1b[32m+fn main() {}\n";
        let rust = formatting_hint("rustfmt --check src/main.rs", rust_diff).unwrap();
        assert!(rust.contains("rustfmt") && rust.contains("authorized files"));
        assert!(rust.contains("Do not hand-edit whitespace"));
        assert!(formatting_hint("rustfmt --emit=check src/main.rs", rust_diff).is_some());
        assert!(formatting_hint("rustfmt --emit check src/main.rs", rust_diff).is_some());

        let cargo = formatting_hint("cargo fmt --all -- --check", rust_diff).unwrap();
        assert!(cargo.contains("cargo fmt") && cargo.contains("authorized files"));
        assert!(formatting_hint("cd crates/xh && cargo fmt -- --check", rust_diff).is_some());

        let prettier_out = "[warn] src/a.js\n[warn] Code style issues found in the above file. Forgot to run Prettier?\n";
        let prettier = formatting_hint("prettier --check src/a.js", prettier_out).unwrap();
        assert!(prettier.contains("prettier --write") && prettier.contains("authorized files"));
        assert!(formatting_hint("npx prettier --check .", prettier_out).is_some());
        assert!(
            formatting_hint("pnpm exec prettier --check 'src/**/*.js'", prettier_out).is_some()
        );
        assert!(formatting_hint("prettier --check src/**/*.js", prettier_out).is_some());

        assert_eq!(
            formatting_hint(
                "prettier --check .",
                "All matched files use Prettier code style!\n"
            ),
            None
        );
        assert_eq!(
            formatting_hint("rustfmt --check src/main.rs", "error: parse failed\n"),
            None
        );
        assert_eq!(
            formatting_hint("cargo fmt -- --check", "error: parse failed\n"),
            None
        );
        assert_eq!(formatting_hint("rustfmt src/main.rs", rust_diff), None);
        assert_eq!(formatting_hint("cargo fmt", rust_diff), None);
        assert_eq!(formatting_hint("prettier --write .", prettier_out), None);
        assert_eq!(formatting_hint("cat src/main.rs", rust_diff), None);
        assert_eq!(
            formatting_hint("cargo fmt -- --check | head", rust_diff),
            None
        );
    }
}
