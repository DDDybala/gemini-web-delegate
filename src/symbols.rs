use regex::Regex;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::LazyLock,
};

pub(crate) struct Symbol {
    pub(crate) name: String,
    pub(crate) public: bool,
    pub(crate) display: String,
    pub(crate) lines: (usize, usize),
    pub(crate) signature_hash: [u8; 32],
    pub(crate) full_hash: [u8; 32],
}
impl Symbol {
    pub(crate) fn outline(&self, ranges: bool) -> String {
        let (s, e) = self.lines;
        let mut line = if ranges && e > s {
            format!("L{s}-L{e} ")
        } else {
            format!("L{s} ")
        };
        let mut chars = self.display.chars();
        line.extend(chars.by_ref().take(499));
        if let Some(last) = chars.next() {
            line.push(if chars.next().is_none() { last } else { '…' });
        }
        line
    }
}

pub(crate) fn hash(bytes: impl AsRef<[u8]>) -> [u8; 32] {
    Sha256::digest(bytes).into()
}
pub(crate) fn supported(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "cs")
    )
}

pub(crate) fn has_syntax_issue(path: &Path, source: &str) -> bool {
    if path.extension().and_then(|e| e.to_str()) != Some("rs") {
        return false;
    }
    let (mut b, mut p) = (0i32, 0i32);
    for ch in strip_comments_and_strings(source, false).chars() {
        match ch {
            '{' => b += 1,
            '}' => {
                b -= 1;
                if b < 0 {
                    return true;
                }
            }
            '(' => p += 1,
            ')' => {
                p -= 1;
                if p < 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    b != 0 || p != 0
}

pub(crate) fn extract(path: &Path, source: &str) -> Vec<Symbol> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("rs") => extract_brace_lang(source, Lang::Rust),
        Some("ts" | "tsx" | "js" | "jsx") => extract_brace_lang(source, Lang::Ts),
        Some("go") => extract_brace_lang(source, Lang::Go),
        Some("cs") => extract_brace_lang(source, Lang::CSharp),
        Some("py") => extract_python(source),
        _ => Vec::new(),
    }
}

pub(crate) fn changes(before: Vec<Symbol>, after: Vec<Symbol>) -> Vec<String> {
    let group = |syms: Vec<Symbol>| {
        let mut m = BTreeMap::<String, Vec<Symbol>>::new();
        for s in syms {
            m.entry(s.name.clone()).or_default().push(s);
        }
        m
    };
    let (mut old, mut new) = (group(before), group(after));
    let keys: BTreeSet<_> = old.keys().chain(new.keys()).cloned().collect();
    let mut rows = Vec::new();
    for key in keys {
        let (prevs, mut nexts) = (
            old.remove(&key).unwrap_or_default(),
            new.remove(&key).unwrap_or_default(),
        );
        for prev in prevs {
            if nexts.is_empty() {
                rows.push(format!(
                    "{} {key}: {}",
                    if prev.public { "! -" } else { "-" },
                    prev.display
                ));
                continue;
            }
            let cur = nexts.remove(0);
            if prev.signature_hash != cur.signature_hash {
                rows.push(format!(
                    "{} {key}: {}",
                    if prev.public || cur.public { "!" } else { "~" },
                    cur.display
                ));
            } else if prev.full_hash != cur.full_hash {
                rows.push(format!("~ {key}: {}", cur.display));
            }
        }
        rows.extend(
            nexts
                .into_iter()
                .map(|cur| format!("+ {key}: {}", cur.display)),
        );
    }
    rows
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Ts,
    Go,
    CSharp,
}

fn strip_comments_and_strings(src: &str, hash_comment: bool) -> String {
    let (b, mut out, mut i, mut in_block) =
        (src.as_bytes(), String::with_capacity(src.len()), 0, false);
    while i < b.len() {
        if in_block {
            if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                out.push_str("  ");
                i += 2;
                in_block = false;
            } else {
                out.push(if b[i] == b'\n' { '\n' } else { ' ' });
                i += 1;
            }
            continue;
        }
        if !hash_comment && b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
            out.push_str("  ");
            i += 2;
            in_block = true;
            continue;
        }
        if (!hash_comment && b[i] == b'/' && b.get(i + 1) == Some(&b'/'))
            || (hash_comment && b[i] == b'#')
        {
            while i < b.len() && b[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        if matches!(b[i], b'"' | b'\'' | b'`') {
            let q = b[i];
            out.push(' ');
            i += 1;
            while i < b.len() {
                if b[i] == b'\\' && i + 1 < b.len() {
                    out.push_str("  ");
                    i += 2;
                    continue;
                }
                let ch = b[i];
                out.push(if ch == b'\n' { '\n' } else { ' ' });
                i += 1;
                if ch == q {
                    break;
                }
            }
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_block_end(clean_lines: &[&str], start_idx: usize) -> usize {
    let (mut depth, mut seen) = (0i32, false);
    for (idx, line) in clean_lines.iter().enumerate().skip(start_idx) {
        for ch in line.chars() {
            if ch == '{' {
                depth += 1;
                seen = true;
            } else if ch == '}' {
                depth -= 1;
                if seen && depth <= 0 {
                    return idx;
                }
            }
        }
        if !seen && line.contains(';') {
            return idx;
        }
    }
    start_idx
}

fn extract_brace_lang(source: &str, lang: Lang) -> Vec<Symbol> {
    static RS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?x)^\s*(?P<vis>pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|const|default|extern(?:\s+"[^"]*")?)\s+)*(?P<kw>mod|struct|enum|trait|impl|fn)\b(?:\s*<[^>]*>)?\s*(?P<name>[A-Za-z_][A-Za-z0-9_:]*)?"#).unwrap()
    });
    static TS_TOP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^\s*(?P<exp>export\s+)?(?:(?:default|declare|abstract|async)\s+)*(?P<kw>interface|type|enum|class|function|const)\s+(?P<name>[A-Za-z_$][A-Za-z0-9_$]*)"#).unwrap()
    });
    static TS_METH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^\s*(?P<vis>(?:public|private|protected|static|readonly|abstract|override|async|get|set)\s+)*(?P<name>[A-Za-z_$#][A-Za-z0-9_$]*)\s*(?:<[^>]*>)?\s*\("#).unwrap()
    });
    static GO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^\s*(?P<kw>func|type)\s+(?:\([^)]*\)\s*)?(?P<name>[A-Za-z_][A-Za-z0-9_]*)"#)
            .unwrap()
    });
    static CS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^\s*(?P<vis>(?:public|private|protected|internal|static|async|virtual|override|sealed|abstract|partial|readonly)\s+)*(?P<kw>namespace|class|struct|interface|enum|record)\s+(?P<name>[A-Za-z_][A-Za-z0-9_]*)"#).unwrap()
    });

    let cleaned = strip_comments_and_strings(source, false);
    let (raw_lines, clean_lines): (Vec<_>, Vec<_>) =
        (source.lines().collect(), cleaned.lines().collect());
    let (mut out, mut containers, mut depth) =
        (Vec::new(), Vec::<(String, usize, i32)>::new(), 0i32);

    for (idx, (&raw, &clean)) in raw_lines.iter().zip(&clean_lines).enumerate() {
        containers.retain(|(_, end, _)| idx <= *end);
        let mut push_sym = |name: String, public: bool, seg_raw: &str, stop_semi: bool| -> usize {
            let display = if stop_semi {
                seg_raw.split(['{', ';']).next()
            } else {
                seg_raw.split('{').next()
            }
            .unwrap_or(seg_raw)
            .trim()
            .to_owned();
            let end_idx = find_block_end(&clean_lines, idx);
            let full = raw_lines[idx..=end_idx].join("\n");
            out.push(Symbol {
                name,
                public,
                signature_hash: hash(&display),
                full_hash: hash(&full),
                display,
                lines: (idx + 1, end_idx + 1),
            });
            end_idx
        };
        let mut scan_sub = |segment: &str, seg_raw: &str, seg_depth: i32| {
            let t = segment.trim();
            if t.is_empty() {
                return;
            }
            match lang {
                Lang::Rust => {
                    if let Some(c) = RS.captures(t) {
                        let (kw, vis, name) = (
                            &c["kw"],
                            c.name("vis").is_some(),
                            c.name("name").map_or("", |m| m.as_str()),
                        );
                        let prefix: String = containers
                            .iter()
                            .filter(|(_, _, d)| *d < seg_depth)
                            .map(|(n, _, _)| format!("{n}::"))
                            .collect();
                        let sym_name = if kw == "impl" {
                            format!("{prefix}{name} [impl]")
                        } else {
                            format!("{prefix}{name}")
                        };
                        let end_idx = push_sym(sym_name, vis, seg_raw, true);
                        if matches!(kw, "mod" | "trait" | "impl")
                            && !name.is_empty()
                            && end_idx > idx
                        {
                            containers.push((name.to_owned(), end_idx, seg_depth));
                        }
                    }
                }
                Lang::Ts => {
                    if seg_depth == 0
                        && let Some(c) = TS_TOP.captures(t)
                    {
                        let (kw, name, exp) = (&c["kw"], &c["name"], c.name("exp").is_some());
                        if kw == "const" && (!exp || !t.contains("=>")) {
                            return;
                        }
                        let end_idx = push_sym(name.to_owned(), exp, seg_raw, true);
                        if kw == "class" {
                            containers.push((name.to_owned(), end_idx, seg_depth));
                        }
                    } else if let Some((cls, _, _)) =
                        containers.last().filter(|(_, _, d)| seg_depth == *d + 1)
                        && let Some(c) = TS_METH.captures(t)
                    {
                        let name = &c["name"];
                        if !matches!(name, "if" | "for" | "while" | "switch" | "catch" | "return") {
                            push_sym(
                                format!("{cls}.{name}"),
                                !t.starts_with("private") && !name.starts_with('#'),
                                seg_raw,
                                true,
                            );
                        }
                    }
                }
                Lang::Go => {
                    if seg_depth == 0
                        && let Some(c) = GO.captures(t)
                    {
                        let name = &c["name"];
                        push_sym(
                            name.to_owned(),
                            name.chars().next().is_some_and(char::is_uppercase),
                            seg_raw,
                            false,
                        );
                    }
                }
                Lang::CSharp => {
                    if let Some(c) = CS.captures(t) {
                        push_sym(c["name"].to_owned(), t.contains("public"), seg_raw, true);
                    }
                }
            }
        };
        scan_sub(clean, raw, depth);
        if lang == Lang::Rust
            && let Some(brace) = clean.find('{')
        {
            let ic = clean[brace + 1..].trim();
            if RS.is_match(ic) {
                scan_sub(ic, raw.get(brace + 1..).unwrap_or("").trim(), depth + 1);
            }
        }
        for ch in clean.chars() {
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth = (depth - 1).max(0);
            }
        }
    }
    out
}

fn extract_python(source: &str) -> Vec<Symbol> {
    static PY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(?P<indent>[ \t]*)(?:async\s+)?(?:class|def)\s+(?P<name>[A-Za-z_][A-Za-z0-9_]*)",
        )
        .unwrap()
    });
    let (lines, mut out): (Vec<_>, Vec<Symbol>) = (source.lines().collect(), Vec::new());
    for (idx, &line) in lines.iter().enumerate() {
        let Some(c) = PY.captures(line) else {
            continue;
        };
        let (indent, name, mut end) = (c["indent"].len(), &c["name"], idx);
        for (j, next) in lines.iter().enumerate().skip(idx + 1) {
            let t = next.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            if next.len() - next.trim_start().len() <= indent {
                break;
            }
            end = j;
        }
        let display = line.trim().trim_end_matches(':').to_owned();
        let full = lines[idx..=end].join("\n");
        out.push(Symbol {
            name: name.to_owned(),
            public: !name.starts_with('_'),
            signature_hash: hash(&display),
            full_hash: hash(&full),
            display,
            lines: (idx + 1, end + 1),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extracts_multi_language_symbols_and_diffs() {
        let syms = extract(
            Path::new("view.ts"),
            "/* interface Fake {} */\nexport class View {\n  load(v: number): number {\n    return v;\n  }\n}\n",
        );
        assert!(
            syms.iter().any(|s| s.name == "View" && s.lines == (2, 6))
                && syms
                    .iter()
                    .any(|s| s.name == "View.load" && s.lines == (3, 5))
                && !syms.iter().any(|s| s.name == "Fake")
        );
        let diff = changes(
            extract(
                Path::new("a.rs"),
                "pub fn api(v: u8) -> u8 { v }\nfn body() -> u8 { 1 }\n",
            ),
            extract(
                Path::new("a.rs"),
                "pub fn api(v: u16) -> u16 { v }\nfn body() -> u8 { 2 }\n",
            ),
        );
        assert!(
            diff.iter().any(|r| r.starts_with("! api:"))
                && diff.iter().any(|r| r.starts_with("~ body:"))
        );
        let py = extract(
            Path::new("m.py"),
            "class App:\n    def run(self):\n        return 1\n",
        );
        assert!(
            py.iter().any(|s| s.name == "App" && s.lines == (1, 3))
                && py.iter().any(|s| s.name == "run" && s.lines == (2, 3))
        );
        assert!(
            extract(Path::new("m.go"), "package main\nfunc Serve() {\n}\n")
                .iter()
                .any(|s| s.name == "Serve" && s.public)
        );
        assert!(
            extract(Path::new("M.cs"), "public class Hero {\n}\n")
                .iter()
                .any(|s| s.name == "Hero" && s.public)
        );
    }
}
