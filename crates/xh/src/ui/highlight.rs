//! Lightweight syntax highlighting for `read` results.
//! Keeps every sanitized, tab-expanded byte once and only attaches fixed tones.
use super::text::wrap_line;
use super::{Line, Tone};
use crate::protocol::safe_text;

const TAB: &str = "    ";

/// Render numbered or unnumbered source rows bounded to `width` columns.
pub(super) fn source_lines(path: &str, text: &str, width: usize) -> Vec<Line> {
    if width == 0 {
        return Vec::new();
    }
    let body = text.trim_end_matches('\n');
    if body.is_empty() {
        return vec![Line::default()];
    }
    let raw: Vec<&str> = body.lines().collect();
    let content = || raw.iter().filter(|line| !marker(line));
    let numbered = content().next().is_some() && content().all(|line| split_number(line).is_some());
    let lang = Language::from_path(path);
    let mut rows = Vec::new();
    for line in raw {
        let mut styled = Line::default();
        match (numbered, split_number(line)) {
            (true, _) if marker(line) => styled.push(Tone::Muted, &sanitize(line)),
            (true, Some((number, code))) => {
                styled.push(Tone::Muted, number);
                styled.push(Tone::Code, TAB);
                highlight(lang, &sanitize(code), &mut styled);
            }
            _ => highlight(lang, &sanitize(line), &mut styled),
        }
        rows.extend(wrap_line(&styled, width));
    }
    rows
}

fn sanitize(raw: &str) -> String {
    safe_text(raw).replace('\t', TAB)
}

fn split_number(line: &str) -> Option<(&str, &str)> {
    let (number, code) = line.split_once('\t')?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some((number, code))
}

fn marker(line: &str) -> bool {
    matches!(
        line,
        "[more lines available]" | "[directory truncated]" | "[CRLF]" | "[empty file]"
    ) || line.starts_with("[mixed line endings,")
        || line.starts_with("edit_range: ")
        || line.starts_with("[past end of file,")
        || line.starts_with("[line truncated")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Language {
    Rust,
    Zig,
    Js,
    Ts,
    Python,
    Go,
}

impl Language {
    fn from_path(path: &str) -> Option<Self> {
        let name = path.rsplit(['/', '\\']).next()?;
        let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
        Some(match ext.as_str() {
            "rs" => Self::Rust,
            "zig" => Self::Zig,
            "js" | "jsx" | "mjs" | "cjs" => Self::Js,
            "ts" | "tsx" | "mts" | "cts" => Self::Ts,
            "py" | "pyi" | "pyw" => Self::Python,
            "go" => Self::Go,
            _ => return None,
        })
    }

    fn classify(self, word: &str) -> Tone {
        let (keywords, types) = TABLES[self as usize];
        [
            (LITERALS, Tone::Warning),
            (keywords, Tone::Accent),
            (types, Tone::InlineCode),
        ]
        .into_iter()
        .find_map(|(table, tone)| in_table(table, word).then_some(tone))
        .unwrap_or(Tone::Code)
    }
}

fn in_table(table: &str, word: &str) -> bool {
    table.split_ascii_whitespace().any(|item| item == word)
}

fn emit(out: &mut Line, tone: Tone, code: &str, plain: &mut usize, start: usize, end: usize) {
    out.push(Tone::Code, &code[*plain..start]);
    out.push(tone, &code[start..end]);
    *plain = end;
}

fn highlight(lang: Option<Language>, code: &str, out: &mut Line) {
    let Some(lang) = lang else {
        out.push(Tone::Code, code);
        return;
    };
    let bytes = code.as_bytes();
    let (mut i, mut plain) = (0, 0);
    while i < bytes.len() {
        let rest = &code[i..];
        if (lang != Language::Python && rest.starts_with("//"))
            || (lang == Language::Python && rest.starts_with('#'))
        {
            emit(out, Tone::Muted, code, &mut plain, i, bytes.len());
            return;
        }
        if !matches!(lang, Language::Python | Language::Zig) && rest.starts_with("/*") {
            let end = code[i + 2..]
                .find("*/")
                .map_or(bytes.len(), |p| i + 2 + p + 2);
            emit(out, Tone::Muted, code, &mut plain, i, end);
            if end == bytes.len() {
                return;
            }
            i = end;
            continue;
        }
        let byte = bytes[i];
        let dollar = matches!(lang, Language::Js | Language::Ts);
        let quote = byte == b'"' || (byte == b'\'' && lang != Language::Rust);
        let triple = lang == Language::Python
            && quote
            && bytes.get(i + 1) == Some(&byte)
            && bytes.get(i + 2) == Some(&byte);
        let token = if byte == b'`' && matches!(lang, Language::Js | Language::Ts | Language::Go) {
            Some((
                Tone::Success,
                quote_end(bytes, i + 1, b'`', lang != Language::Go),
            ))
        } else if triple {
            Some((Tone::Success, quote_end(bytes, i + 3, byte, true)))
        } else if quote {
            Some((Tone::Success, quote_end(bytes, i + 1, byte, true)))
        } else if byte.is_ascii_digit() {
            Some((Tone::Warning, number_end(bytes, i)))
        } else {
            None
        };
        if let Some((tone, end)) = token {
            emit(out, tone, code, &mut plain, i, end);
            i = end;
            continue;
        }
        if is_ident(byte, dollar) {
            let mut end = i + 1;
            while end < bytes.len() && is_ident(bytes[end], dollar) {
                end += 1;
            }
            let tone = lang.classify(&code[i..end]);
            if tone != Tone::Code {
                emit(out, tone, code, &mut plain, i, end);
            }
            i = end;
            continue;
        }
        i += rest.chars().next().unwrap().len_utf8();
    }
    out.push(Tone::Code, &code[plain..]);
}

fn is_ident(byte: u8, dollar: bool) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || (dollar && byte == b'$')
}

fn quote_end(bytes: &[u8], mut i: usize, quote: u8, escapes: bool) -> usize {
    while i < bytes.len() {
        if escapes && bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn number_end(bytes: &[u8], i: usize) -> usize {
    i + bytes[i..]
        .iter()
        .take_while(|&&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
        .count()
}

const LITERALS: &str = "true false null nil None True False undefined NaN Infinity iota";
const RUST_KEYWORDS: &str = "as async await break const continue crate dyn else enum extern fn for if impl in let loop match mod move mut pub ref return self static struct super trait type unsafe use where while";
const RUST_TYPES: &str = "bool char str i8 i16 i32 i64 i128 isize u8 u16 u32 u64 u128 usize f32 f64 String Vec Option Result Box Self";
const ZIG_KEYWORDS: &str = "align allowzero and anytype asm async await break callconv catch comptime const continue defer else enum errdefer error export extern fn for if inline linksection noalias noinline nosuspend opaque or orelse packed pub resume return struct suspend switch test threadlocal try union unreachable usingnamespace var volatile while";
const ZIG_TYPES: &str = "bool void noreturn type anyopaque anyerror comptime_int comptime_float usize isize u8 u16 u32 u64 u128 i8 i16 i32 i64 i128 f16 f32 f64 f80 f128";
const JS_KEYWORDS: &str = "async await break case catch class const continue debugger default delete do else export extends finally for from function get if import in instanceof let new of return set static super switch this throw try typeof var void while with yield";
const JS_TYPES: &str = "Array Boolean Date Error Function JSON Map Math Number Object Promise RegExp Set String Symbol WeakMap WeakSet";
const TS_KEYWORDS: &str = "abstract as asserts async await break case catch class const continue debugger declare default delete do else enum export extends finally for from function get if implements import in infer instanceof interface is keyof let module namespace new of out override private protected public readonly return satisfies set static super switch this throw try type typeof using var void while with yield";
const TS_TYPES: &str = "any bigint boolean never number object string symbol unknown void Array Boolean Date Error Function JSON Map Math Number Object Promise Readonly Record RegExp Set String Symbol WeakMap WeakSet";
const PYTHON_KEYWORDS: &str = "and as assert async await break case class continue def del elif else except finally for from global if import in is lambda match nonlocal not or pass raise return try while with yield";
const PYTHON_TYPES: &str = "int float complex str bytes bytearray bool list tuple dict set frozenset range memoryview object type super len print open iter next enumerate zip map filter sum min max abs all any sorted reversed isinstance issubclass getattr setattr hasattr repr format";
const GO_KEYWORDS: &str = "break case chan const continue default defer else fallthrough for func go goto if import interface map package range return select struct switch type var";
const GO_TYPES: &str = "bool byte complex64 complex128 error float32 float64 int int8 int16 int32 int64 rune string uint uint8 uint16 uint32 uint64 uintptr any comparable";
const TABLES: [(&str, &str); 6] = [
    (RUST_KEYWORDS, RUST_TYPES),
    (ZIG_KEYWORDS, ZIG_TYPES),
    (JS_KEYWORDS, JS_TYPES),
    (TS_KEYWORDS, TS_TYPES),
    (PYTHON_KEYWORDS, PYTHON_TYPES),
    (GO_KEYWORDS, GO_TYPES),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(rows: &[Line]) -> String {
        rows.iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn has(rows: &[Line], tone: Tone, needle: &str) -> bool {
        rows.iter().any(|row| {
            let (mut start, mut hit) = (0, false);
            for &(end, run) in row.runs() {
                hit |= run == tone && row.text[start..end].contains(needle);
                start = end;
            }
            hit
        })
    }

    fn safe(rows: &[Line], width: usize) {
        assert!(rows.iter().all(|r| r.width() <= width));
        assert!(rows.iter().all(|r| !r.text.chars().any(char::is_control)));
    }

    fn check(path: &str, code: &str, wanted: &str) {
        let rows = source_lines(path, code, 100);
        assert_eq!(plain(&rows), code, "{path}");
        for item in wanted.split('|') {
            let tone = match item.as_bytes()[0] {
                b'a' => Tone::Accent,
                b's' => Tone::Success,
                b't' => Tone::InlineCode,
                b'w' => Tone::Warning,
                _ => Tone::Muted,
            };
            assert!(has(&rows, tone, &item[1..]), "{path}: {}", &item[1..]);
        }
    }

    #[test]
    fn numbered_rust_and_common_languages_keep_text_and_style_tokens() {
        let input = "1\tfn main() {\n2\t    let mut x: u32 = 42; // 中文\n3\t    println!(\"你好, {}\");\n4\t}\n";
        let rows = source_lines("src/main.rs", input, 80);
        let expected = input.trim_end_matches('\n').replace('\t', TAB);
        assert_eq!(plain(&rows), expected);
        safe(&rows, 80);
        assert!(has(&rows, Tone::Muted, "1") && has(&rows, Tone::Muted, "// 中文"));
        assert!(has(&rows, Tone::Accent, "fn") && has(&rows, Tone::Accent, "mut"));
        assert!(has(&rows, Tone::InlineCode, "u32") && has(&rows, Tone::Warning, "42"));
        assert!(has(&rows, Tone::Success, "\"你好, {}\""));
        let cases = concat!(
            "a.zig\tconst x:u32=5;s=\"z\";//c\taconst|s\"z\"|tu32|w5|m//c\n",
            "a.js\tconst s=\"h\";let n=12;//c\taconst|s\"h\"|w12|m//c\n",
            "a.ts\tinterface B{}let n:number=3;//c\tainterface|tnumber|w3|m//c\n",
            "a.py\tdef f(x:int):\\n \"\"\"d\"\"\"\\n return 7 #c\tadef|s\"\"\"d\"\"\"|tint|w7|m#c\n",
            "a.go\tfunc f(){var x int=7;s:=\"h\"}//c\tafunc|s\"h\"|tint|w7|m//c",
        );
        for line in cases.lines() {
            let (path, rest) = line.split_once('\t').unwrap();
            let (code, wanted) = rest.split_once('\t').unwrap();
            check(path, &code.replace("\\n", "\n"), wanted);
        }
    }

    #[test]
    fn unsupported_narrow_controls_markers_and_empty_are_safe() {
        let input = "alpha 123 \"text\"\nsecond 中文 // still plain";
        let rows = source_lines("notes.xyz", input, 120);
        assert_eq!(plain(&rows), input);
        assert!(
            rows.iter()
                .all(|r| r.runs().len() == 1 && r.runs()[0].1 == Tone::Code)
        );
        let numbered = source_lines("notes.unknown", "10\tfoo = 1\n", 80);
        assert_eq!(plain(&numbered), "10    foo = 1");

        let code = "1\tlet 名称 = \"你好世界\";\n2\t\t// 注释\n3\tfn f() { let n = 123456; }\n";
        let expected = code.trim_end_matches('\n').replace('\t', TAB);
        assert_eq!(plain(&source_lines("a.rs", code, 200)), expected);
        for width in 1..=40 {
            let rows = source_lines("a.rs", code, width);
            safe(&rows, width);
            let joined: String = rows.iter().map(|r| r.text.as_str()).collect();
            if width >= 4 {
                assert!(joined.contains("你好") && joined.contains("注释"));
            }
        }
        let ansi = "1\tlet s = \"a\u{1b}[2Jb\";\n";
        let rows = source_lines("a.rs", ansi, 100);
        assert_eq!(plain(&rows), "1    let s = \"a\u{fffd}[2Jb\";");
        safe(&rows, 100);
        let marker = source_lines("a.rs", "98\tlet x = 1;\n[line truncated]\n", 80);
        assert_eq!(plain(&marker), "98    let x = 1;\n[line truncated]");
        assert!(has(&marker, Tone::Muted, "[line truncated]"));
        let empty = source_lines("a.rs", "", 80);
        assert!(empty.len() == 1 && empty[0].text.is_empty());
        assert!(source_lines("a.rs", "fn main() {}", 0).is_empty());
    }
}
