use crate::sandbox::{is_sensitive_filename, strip_verbatim_prefix};
use regex::{Captures, Regex, RegexSet};
use serde::Deserialize;
use std::{
    borrow::Cow,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};

pub const PLACEHOLDER_PREFIX: &str = "[REDACTED";
const PRIVATE_KEY_PLACEHOLDER: &str = "[REDACTED:PRIVATE_KEY]";
const VALUE_PLACEHOLDER: &str = "[REDACTED]";
const LITERAL_PLACEHOLDER: &str = "[REDACTED:LITERAL]";
const SOURCE_LITERAL_MIN_LEN: usize = 16;
const EXACT_SECRET_MIN_LEN: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextKind {
    Source,
    Config,
    Output,
}
#[derive(Clone, Debug, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RedactionConfig {
    pub enabled: bool,
    pub block_sensitive_files: bool,
    pub extra_patterns: Vec<String>,
    pub allow_paths: Vec<PathBuf>,
}
impl Default for RedactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            block_sensitive_files: true,
            extra_patterns: Vec::new(),
            allow_paths: Vec::new(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("invalid redaction.extra_patterns[{index}]: {source}")]
pub struct RedactionError {
    pub index: usize,
    #[source]
    pub source: regex::Error,
}

#[derive(Debug)]
struct Rule {
    regex: Regex,
    replacement: &'static str,
    keep_values: &'static [&'static str],
}
const NON_SECRET: &[&str] = &[
    "null", "Null", "NULL", "None", "nil", "true", "false", "True", "False", "~",
];
const KEY_NAME: &str = r"(?:[A-Za-z_][A-Za-z0-9_\-]*)?(?:(?:api|access|secret|private|signing|encryption|master|client)[_\-]?key|secret|token|password|passwd|credentials?)";
const VAL_CH: &str = r#"[^\s;{}\[\]&*|>!'"\x60$~]"#;

struct Rules {
    high_set: RegexSet,
    high: Vec<Rule>,
    kv_config: Vec<Rule>,
    kv_literal: Vec<Rule>,
    kv_env: Vec<Rule>,
    kv_config_space: Vec<Rule>,
}
fn rule(
    p: impl AsRef<str>,
    replacement: &'static str,
    keep_values: &'static [&'static str],
) -> Rule {
    Rule {
        regex: Regex::new(p.as_ref()).expect("static rule"),
        replacement,
        keep_values,
    }
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let lit = |q: char, rep: &'static str| {
        rule(
            format!(
                r#"(?i)(\b{KEY_NAME}"?[ \t]*(?::[^=\n"{q}']*=[^=\n"{q}']*|:=|=|:)[ \t]*){q}([^"\n{q}]{{{SOURCE_LITERAL_MIN_LEN},}}){q}"#
            ),
            rep,
            NON_SECRET,
        )
    };
    let high = vec![
        rule(
            r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            "[REDACTED:AWS_ACCESS_KEY_ID]",
            &[],
        ),
        rule(
            r"\bgh[pousr]_[A-Za-z0-9]{36,251}\b",
            "[REDACTED:GITHUB_TOKEN]",
            &[],
        ),
        rule(
            r"\bgithub_pat_[A-Za-z0-9_]{82}",
            "[REDACTED:GITHUB_TOKEN]",
            &[],
        ),
        rule(
            r"\bsk-(?:ant-[A-Za-z0-9_\-]{0,32})?[A-Za-z0-9_\-]{20,}\b",
            "[REDACTED:API_KEY]",
            &[],
        ),
        rule(
            r"\b[sr]k_(?:live|test)_[A-Za-z0-9]{16,}\b",
            "[REDACTED:STRIPE_KEY]",
            &[],
        ),
        rule(
            r"\bAIza[0-9A-Za-z_\-]{35}\b",
            "[REDACTED:GOOGLE_API_KEY]",
            &[],
        ),
        rule(
            r"\bxox[abprs]-[A-Za-z0-9\-]{10,}\b",
            "[REDACTED:SLACK_TOKEN]",
            &[],
        ),
        rule(
            r#"(?i)(\bauthorization["']?[ \t]*[:=][ \t]*["']?[ \t]*(?:bearer|basic)[ \t]+)[A-Za-z0-9._~+/=\-]{8,}"#,
            "${1}[REDACTED:AUTH]",
            &[],
        ),
        rule(
            r#"(?i)\b([a-z][a-z0-9+.\-]+://)[^\s/:@"'{}<>\[\]\\|]+:[^\s/:@"'{}<>\[\]\\|]+@"#,
            "${1}[REDACTED]:[REDACTED]@",
            &[],
        ),
    ];
    Rules {
        high_set: RegexSet::new(high.iter().map(|r| r.regex.as_str())).expect("high RegexSet"),
        high,
        kv_config: vec![rule(
            format!(r#"(?i)(\b{KEY_NAME}"?[ \t]*[:=][ \t]*)("[^"\n]+"|'[^'\n]+'|{VAL_CH}+)"#),
            "${1}[REDACTED]",
            NON_SECRET,
        )],
        kv_literal: vec![
            lit('"', "${1}\"[REDACTED]\""),
            lit('\'', "${1}'[REDACTED]'"),
        ],
        kv_env: vec![rule(
            format!(
                r#"(?im)^(?:export[ \t]+)?(\b{KEY_NAME}"?[ \t]*[:=][ \t]*)("[^"\n]+"|'[^'\n]+'|{VAL_CH}{{4,}})"#
            ),
            "${1}[REDACTED]",
            NON_SECRET,
        )],
        kv_config_space: vec![rule(
            format!(r#"(?i)(\b{KEY_NAME}"?[ \t]+)({VAL_CH}{{3,}})"#),
            "${1}[REDACTED]",
            NON_SECRET,
        )],
    }
});
static PEM_BEGIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").expect("PEM"));
static PEM_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY-----").expect("PEM"));

#[derive(Clone)]
pub struct Redactor {
    enabled: bool,
    block_sensitive_files: bool,
    extra: Arc<Vec<Rule>>,
    exact: Arc<Vec<String>>,
    allow_paths: Arc<Vec<PathBuf>>,
}
impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field("enabled", &self.enabled)
            .field("block_sensitive_files", &self.block_sensitive_files)
            .finish_non_exhaustive()
    }
}
impl Default for Redactor {
    fn default() -> Self {
        Self::new(&RedactionConfig::default(), None).expect("default redaction config")
    }
}

impl Redactor {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            block_sensitive_files: false,
            extra: Arc::default(),
            exact: Arc::default(),
            allow_paths: Arc::default(),
        }
    }
    pub fn new(cfg: &RedactionConfig, base_dir: Option<&Path>) -> Result<Self, RedactionError> {
        let extra: Vec<_> = cfg
            .extra_patterns
            .iter()
            .enumerate()
            .map(|(index, p)| {
                regex::RegexBuilder::new(p)
                    .case_insensitive(true)
                    .build()
                    .map(|regex| Rule {
                        regex,
                        replacement: VALUE_PLACEHOLDER,
                        keep_values: &[],
                    })
                    .map_err(|source| RedactionError { index, source })
            })
            .collect::<Result<_, _>>()?;
        let allow_paths = cfg
            .allow_paths
            .iter()
            .map(|p| {
                resolve_allow_path(&if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    base_dir.map_or_else(|| p.to_path_buf(), |b| b.join(p))
                })
            })
            .collect();
        Ok(Self {
            enabled: cfg.enabled,
            block_sensitive_files: cfg.block_sensitive_files,
            extra: Arc::new(extra),
            exact: Arc::default(),
            allow_paths: Arc::new(allow_paths),
        })
    }
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    pub fn with_exact_secret(mut self, secret: &str) -> Self {
        let s = secret.trim();
        if s.len() >= EXACT_SECRET_MIN_LEN && !self.exact.iter().any(|e| e == s) {
            let mut v = Vec::clone(&self.exact);
            v.push(s.to_owned());
            self.exact = Arc::new(v);
        }
        self
    }
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }
    pub fn blocks_sensitive_files(&self) -> bool {
        self.block_sensitive_files
    }
    pub fn is_sensitive_file(&self, path: &Path) -> bool {
        self.is_sensitive_read(path, path)
    }
    pub(crate) fn is_sensitive_read(&self, req: &Path, res: &Path) -> bool {
        self.block_sensitive_files
            && (is_sensitive_filename(req) || is_sensitive_filename(res))
            && !self.is_allow_listed(res)
    }
    fn is_allow_listed(&self, path: &Path) -> bool {
        let c = comparable_path(&resolve_allow_path(path));
        self.allow_paths.iter().any(|a| {
            let a = comparable_path(a);
            c == a || c.starts_with(&format!("{a}/"))
        })
    }
    pub fn redact(&self, kind: TextKind, text: &str) -> String {
        self.redact_counted(kind, text).0
    }
    pub(crate) fn filter_process(
        &self,
        kind: TextKind,
        res: &mut crate::process::ProcessResult,
    ) -> usize {
        [
            (&mut res.stdout, res.stdout_truncated),
            (&mut res.stderr, res.stderr_truncated),
        ]
        .into_iter()
        .map(|(t, trunc)| {
            let (s, c) = if trunc && self.enabled {
                self.redact_truncated(kind, t)
            } else {
                self.redact_counted(kind, t)
            };
            *t = s;
            c
        })
        .sum()
    }
    fn redact_truncated(&self, kind: TextKind, text: &str) -> (String, usize) {
        if let Some(s) = text.find("\n[... ")
            && let Some(rel) = text[s..].find(" bytes omitted ...]\n")
        {
            let e = s + rel + " bytes omitted ...]\n".len();
            let ((head, h1), (tail, h2)) = (
                self.redact_counted(kind, &text[..s]),
                self.redact_counted(kind, &text[e..]),
            );
            return (format!("{head}{}{tail}", &text[s..e]), h1 + h2);
        }
        self.redact_counted(kind, text)
    }
    pub fn redact_counted(&self, kind: TextKind, text: &str) -> (String, usize) {
        if text.is_empty() || (!self.enabled && self.exact.is_empty()) {
            return (text.to_owned(), 0);
        }
        let (stage, hits) = self.redact_rules(kind, text);
        if !self.enabled {
            return (stage, hits);
        }
        let (out, pem) = redact_pem(&stage);
        (out, hits + pem)
    }
    fn redact_rules(&self, kind: TextKind, text: &str) -> (String, usize) {
        let (mut hits, mut stage) = (0usize, Cow::Borrowed(text));
        for sec in self.exact.iter() {
            if stage.contains(sec.as_str()) {
                hits += stage.matches(sec).count();
                stage = Cow::Owned(stage.replace(
                    sec,
                    &format!(
                        "{LITERAL_PLACEHOLDER}{}",
                        "\n".repeat(sec.bytes().filter(|&b| b == b'\n').count())
                    ),
                ));
            }
        }
        if !self.enabled {
            return (stage.into_owned(), hits);
        }
        for r in self.extra.iter() {
            stage = apply(r, stage, &mut hits);
        }
        if RULES.high_set.is_match(&stage) {
            for r in &RULES.high {
                stage = apply(r, stage, &mut hits);
            }
        }
        let kv: &[&[Rule]] = match kind {
            TextKind::Config => &[&RULES.kv_config, &RULES.kv_config_space],
            TextKind::Output => &[&RULES.kv_literal, &RULES.kv_env],
            TextKind::Source => &[&RULES.kv_literal],
        };
        for g in kv {
            for r in *g {
                stage = apply(r, stage, &mut hits);
            }
        }
        (stage.into_owned(), hits)
    }
    pub fn redact_value(&self, val: &mut serde_json::Value) -> usize {
        match val {
            serde_json::Value::String(t) => {
                let (r, c) = self.redact_counted(TextKind::Source, t);
                *t = r;
                c
            }
            serde_json::Value::Array(a) => a.iter_mut().map(|v| self.redact_value(v)).sum(),
            serde_json::Value::Object(m) => m.values_mut().map(|v| self.redact_value(v)).sum(),
            _ => 0,
        }
    }
    pub fn redact_list(&self, kind: TextKind, items: &mut [String]) -> usize {
        items
            .iter_mut()
            .map(|s| {
                let (r, c) = self.redact_counted(kind, s);
                *s = r;
                c
            })
            .sum()
    }
    pub fn redact_diff(&self, diff: &str) -> (String, usize) {
        if !self.enabled || diff.is_empty() {
            return self.redact_counted(TextKind::Source, diff);
        }
        let (mut kind, mut stage, mut hits) = (
            TextKind::Source,
            String::with_capacity(diff.len() + 64),
            0usize,
        );
        for line in diff.split_inclusive('\n') {
            let (body, term) = line.strip_suffix('\n').map_or((line, ""), |b| (b, "\n"));
            for m in ["+++ b/", "--- a/"] {
                if let Some(p) = body.strip_prefix(m).filter(|&p| p != "/dev/null") {
                    kind = text_kind_for_path(Path::new(p.trim_end_matches('"')));
                }
            }
            let (r, c) = self.redact_rules(kind, body);
            hits += c;
            stage.push_str(&r);
            stage.push_str(term);
        }
        let (text, pem) = redact_pem(&stage);
        (text, hits + pem)
    }
}

pub fn text_kind_for_path(path: &Path) -> TextKind {
    if is_config_path(path) {
        TextKind::Config
    } else {
        TextKind::Source
    }
}
pub fn text_kind_for_command(command: &str) -> TextKind {
    let toks: Vec<&str> = command
        .split_whitespace()
        .map(|t| {
            t.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '$' | '{' | '}' | '(' | ')'))
        })
        .collect();
    let is_env = toks.first().is_some_and(|f| {
        matches!(
            f.rsplit(['/', '\\'])
                .next()
                .unwrap_or(f)
                .to_ascii_lowercase()
                .as_str(),
            "env" | "printenv" | "set" | "export"
        )
    });
    if is_env || toks.iter().any(|t| is_config_path(Path::new(t))) {
        TextKind::Config
    } else {
        TextKind::Output
    }
}
fn is_config_path(path: &Path) -> bool {
    let Some(l) = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
    else {
        return false;
    };
    l.starts_with(".env")
        || matches!(l.as_str(), ".netrc" | ".git-credentials")
        || path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "ini" | "toml" | "yaml" | "yml" | "properties" | "conf" | "cfg" | "env"
            )
        })
}
pub fn introduces_placeholder(old_str: &str, new_str: &str) -> bool {
    static MARKERS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\[REDACTED(?::[^\]\r\n]+)?\]").expect("markers"));
    let mut existing = HashMap::<&str, usize>::new();
    for m in MARKERS.find_iter(old_str) {
        *existing.entry(m.as_str()).or_default() += 1;
    }
    for m in MARKERS.find_iter(new_str) {
        let Some(c) = existing.get_mut(m.as_str()).filter(|c| **c > 0) else {
            return true;
        };
        *c -= 1;
    }
    false
}
fn apply<'a>(rule: &Rule, text: Cow<'a, str>, hits: &mut usize) -> Cow<'a, str> {
    let mut count = 0usize;
    let out = rule.regex.replace_all(text.as_ref(), |caps: &Captures| {
        if caps
            .get(2)
            .is_some_and(|v| rule.keep_values.contains(&v.as_str()))
        {
            return caps
                .get(0)
                .map_or_else(String::new, |w| w.as_str().to_owned());
        }
        count += 1;
        let mut exp = String::new();
        caps.expand(rule.replacement, &mut exp);
        if let Some(w) = caps.get(0) {
            exp.extend(std::iter::repeat_n(
                '\n',
                w.as_str()
                    .bytes()
                    .filter(|&b| b == b'\n')
                    .count()
                    .saturating_sub(exp.bytes().filter(|&b| b == b'\n').count()),
            ));
        }
        exp
    });
    *hits += count;
    match out {
        Cow::Borrowed(_) => text,
        Cow::Owned(s) => Cow::Owned(s),
    }
}
fn redact_pem(text: &str) -> (String, usize) {
    if !text.contains("PRIVATE KEY-----") {
        return (text.to_owned(), 0);
    }
    let (mut lines, mut hits, mut in_block): (Vec<(String, &'static str)>, usize, Option<bool>) =
        (Vec::new(), 0, None);
    for line in text.split_inclusive('\n') {
        let (body, term) = line.strip_suffix('\n').map_or((line, ""), |b| (b, "\n"));
        if in_block.is_none()
            && !PEM_BEGIN.is_match(body)
            && let Some(end) = PEM_END.find(body)
        {
            let mut prior = false;
            for (prev, _) in lines.iter_mut().rev() {
                let t = prev.trim();
                if t.is_empty() || t == PRIVATE_KEY_PLACEHOLDER {
                    continue;
                }
                if looks_like_b64(t, 32) {
                    *prev = PRIVATE_KEY_PLACEHOLDER.into();
                    prior = true;
                } else {
                    break;
                }
            }
            let head = body[..end.start()].trim();
            if prior || looks_like_b64(head, 32) {
                hits += 1;
                lines.push((
                    if head.is_empty() || head == PRIVATE_KEY_PLACEHOLDER {
                        body.to_owned()
                    } else {
                        format!("{PRIVATE_KEY_PLACEHOLDER}{}", &body[end.start()..])
                    },
                    term,
                ));
                continue;
            }
        }
        lines.push((redact_pem_line(body, &mut in_block, &mut hits), term));
    }
    let mut out = String::with_capacity(text.len() + 32);
    for (b, t) in lines {
        out.push_str(&b);
        out.push_str(t);
    }
    (out, hits)
}
fn redact_pem_line(body: &str, in_block: &mut Option<bool>, hits: &mut usize) -> String {
    if let Some(counted) = *in_block {
        if let Some(end) = PEM_END.find(body) {
            let head = body[..end.start()].trim();
            *in_block = None;
            return if head.is_empty() || head == PRIVATE_KEY_PLACEHOLDER {
                body.to_owned()
            } else {
                if !counted {
                    *hits += 1;
                }
                format!("{PRIVATE_KEY_PLACEHOLDER}{}", &body[end.start()..])
            };
        }
        if body.trim().is_empty() || body.trim() == PRIVATE_KEY_PLACEHOLDER {
            return body.to_owned();
        }
        if !counted {
            *hits += 1;
        }
        *in_block = Some(true);
        return PRIVATE_KEY_PLACEHOLDER.to_owned();
    }
    let Some(begin) = PEM_BEGIN.find(body) else {
        return body.to_owned();
    };
    let (head, rest) = body.split_at(begin.end());
    if let Some(end) = PEM_END.find(rest) {
        if rest[..end.start()].trim().is_empty() {
            body.to_owned()
        } else {
            *hits += 1;
            format!("{head}{PRIVATE_KEY_PLACEHOLDER}{}", &rest[end.start()..])
        }
    } else if rest
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '\\'))
        .is_empty()
    {
        *in_block = Some(false);
        body.to_owned()
    } else if looks_like_key_material(rest) {
        let t = rest.trim_end();
        *hits += 1;
        format!(
            "{head}{PRIVATE_KEY_PLACEHOLDER}{}",
            &t[t.trim_end_matches(['"', '\'', '}', ']', ',', ';', ')'])
                .len()..]
        )
    } else {
        body.to_owned()
    }
}
fn looks_like_b64(line: &str, min: usize) -> bool {
    let t = line.trim();
    t.len() >= min
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}
fn looks_like_key_material(text: &str) -> bool {
    let mut c = text.replace("\\n", "").replace("\\r", "");
    c.retain(|ch| !ch.is_whitespace() && !matches!(ch, '"' | '\'' | '\\'));
    looks_like_b64(
        c.trim_end_matches(['}', ']', ',', ';', ')']),
        SOURCE_LITERAL_MIN_LEN,
    )
}
fn resolve_allow_path(path: &Path) -> PathBuf {
    let (mut cur, mut missing) = (path.to_path_buf(), Vec::new());
    loop {
        match std::fs::canonicalize(&cur) {
            Ok(c) => {
                let mut r = strip_verbatim_prefix(c);
                for seg in missing.into_iter().rev() {
                    r.push(seg);
                }
                return r;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(n) = cur.file_name().map(|n| n.to_os_string()) else {
                    break;
                };
                missing.push(n);
                match cur.parent() {
                    Some(p) => cur = p.to_path_buf(),
                    None => break,
                }
            }
            Err(_) => break,
        }
    }
    strip_verbatim_prefix(path)
}
fn comparable_path(path: &Path) -> String {
    let t = strip_verbatim_prefix(path)
        .to_string_lossy()
        .replace('\\', "/");
    if cfg!(windows) { t.to_lowercase() } else { t }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor() -> Redactor {
        Redactor::new(&RedactionConfig::default(), None).unwrap()
    }

    fn redacts(kind: TextKind, text: &str) -> (String, usize) {
        redactor().redact_counted(kind, text)
    }

    #[test]
    fn full_multiline_private_key_is_redacted_with_stable_line_count() {
        let text = "intro\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA0Z3VS5JJcds3xmn2KQ\nsecond\n-----END RSA PRIVATE KEY-----\nafter\n";
        let (out, hits) = redacts(TextKind::Source, text);
        assert_eq!(hits, 1);
        assert_eq!(
            out,
            "intro\n-----BEGIN RSA PRIVATE KEY-----\n[REDACTED:PRIVATE_KEY]\n[REDACTED:PRIVATE_KEY]\n-----END RSA PRIVATE KEY-----\nafter\n"
        );
        assert_eq!(out.lines().count(), text.lines().count());
        // Idempotent: a second pass changes nothing and reports no new hit.
        assert_eq!(redacts(TextKind::Source, &out), (out.clone(), 0));
    }

    #[test]
    fn unterminated_private_key_redacts_through_end_of_text() {
        let (out, hits) = redacts(
            TextKind::Source,
            "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\nK8R9QkqY\n",
        );
        assert_eq!(hits, 1);
        assert_eq!(
            out,
            "-----BEGIN PRIVATE KEY-----\n[REDACTED:PRIVATE_KEY]\n[REDACTED:PRIVATE_KEY]\n"
        );
    }

    #[test]
    fn single_line_and_truncated_private_keys_are_redacted() {
        let (out, hits) = redacts(
            TextKind::Source,
            r#"key = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----""#,
        );
        assert_eq!(hits, 1);
        assert!(out.contains(
            "-----BEGIN PRIVATE KEY-----[REDACTED:PRIVATE_KEY]-----END PRIVATE KEY-----"
        ));
        assert!(!out.contains("MIIEvQIBADANBgkqhkiG9w0BAQEFAASC"));

        let (out, hits) = redacts(
            TextKind::Source,
            r#"{"key":"-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCAqA"}"#,
        );
        assert_eq!(hits, 1);
        assert_eq!(
            out,
            r#"{"key":"-----BEGIN PRIVATE KEY-----[REDACTED:PRIVATE_KEY]"}"#
        );
    }

    #[test]
    fn prose_mentioning_the_marker_is_left_alone() {
        let text = "Paste the key including the `-----BEGIN PRIVATE KEY-----` line.\nnext\n";
        assert_eq!(redacts(TextKind::Source, text), (text.to_owned(), 0));
    }

    #[test]
    fn retained_tail_of_a_key_is_redacted_even_without_the_begin_marker() {
        let body = "K8R9QkqYZAbCdEfGhIjKlMnOpQrStUvWxYz0123456789aBcDeFgHiJkLmNoPqRsTuVw";
        let (out, hits) = redacts(
            TextKind::Output,
            &format!("{body}\n{body}\n-----END PRIVATE KEY-----\n"),
        );
        assert_eq!(hits, 1);
        assert_eq!(
            out,
            "[REDACTED:PRIVATE_KEY]\n[REDACTED:PRIVATE_KEY]\n-----END PRIVATE KEY-----\n"
        );
        // Ordinary output that merely mentions the END marker is untouched.
        let text = "ok\nthen the footer says -----END PRIVATE KEY----- done\n";
        assert_eq!(redacts(TextKind::Output, text), (text.to_owned(), 0));
    }

    #[test]
    fn diffs_follow_the_file_kind_of_each_header() {
        let diff = "--- a/src/config.rs\n+++ b/src/config.rs\n+    password: \"hunter2hunter2\",\n--- a/deploy/app.yaml\n+++ b/deploy/app.yaml\n+db_password: hunter2\n";
        let (out, hits) = redactor().redact_diff(diff);
        assert_eq!(hits, 1);
        assert!(out.contains("+db_password: [REDACTED]"), "{out}");
        assert!(out.contains("+    password: \"hunter2hunter2\","), "{out}");
    }

    #[test]
    fn high_confidence_platform_tokens_are_always_redacted() {
        // Construct synthetic tokens at runtime so test fixtures never trigger secret push protection.
        let cases: [(String, &str); 9] = [
            (
                format!("aws {}IOSFODNN7EXAMPLE end", "AKIA"),
                "[REDACTED:AWS_ACCESS_KEY_ID]",
            ),
            (
                format!("token={}16C7e42F292c6912E7710c838347Ae178B4a", "ghp_"),
                "[REDACTED:GITHUB_TOKEN]",
            ),
            (
                format!(
                    "{}11ABCDEFG0abcdefghijklmnopqrstuvwxyz1234567890ABCDEFGHijklmnopqrstuvwxyz1234567890",
                    "github_pat_"
                ),
                "[REDACTED:GITHUB_TOKEN]",
            ),
            (
                format!(
                    "OPENAI_API_KEY={}abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG",
                    "sk-proj-"
                ),
                "[REDACTED:API_KEY]",
            ),
            (
                format!(
                    "anthropic {}api03-abcdefghijklmnopqrstuvwxyz_1234567890",
                    "sk-ant-"
                ),
                "[REDACTED:API_KEY]",
            ),
            (
                format!("key: {}SyA-1234567890abcdefghijklmnopqrstu", "AIza"),
                "[REDACTED:GOOGLE_API_KEY]",
            ),
            (
                format!("SLACK={}123456789012-abcdefghijklm", "xoxb-"),
                "[REDACTED:SLACK_TOKEN]",
            ),
            (
                format!("stripe {}_{}_4eC39HqLyjWDarjtT1zdp7dc", "sk", "live"),
                "[REDACTED:STRIPE_KEY]",
            ),
            (
                format!(
                    "Authorization: Bearer {}.{}.{}",
                    "eyJhbGciOiJIUzI1NiJ9",
                    "eyJzdWIiMTIzIn0",
                    "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
                ),
                "[REDACTED:AUTH]",
            ),
        ];
        for (input, expected) in &cases {
            for kind in [TextKind::Source, TextKind::Config, TextKind::Output] {
                let (out, hits) = redacts(kind, input);
                assert_eq!(hits, 1, "{input:?} ({kind:?})");
                assert!(out.contains(expected), "{input:?} -> {out:?}");
            }
        }
        // The scheme and its separator survive; only the credential is hidden.
        assert_eq!(
            redacts(TextKind::Source, "Authorization: Bearer abc.def.ghi").0,
            "Authorization: Bearer [REDACTED:AUTH]"
        );
        assert!(redacts(TextKind::Source, "Authorization: Bearer $TOKEN").1 == 0);
    }

    #[test]
    fn url_credentials_are_hidden_but_the_host_is_kept() {
        let (out, hits) = redacts(
            TextKind::Source,
            "db: postgres://admin:hunter2@db.internal:5432/app",
        );
        assert_eq!(hits, 1);
        assert_eq!(
            out,
            "db: postgres://[REDACTED]:[REDACTED]@db.internal:5432/app"
        );
        // No password, code templates and ssh aliases are not credentials.
        for untouched in [
            "git@github.com:DicSeek/gemlatch.git",
            "format!(\"{}://{}:{}@{}\", scheme, user, pass, host)",
            "https://example.com/path",
        ] {
            assert_eq!(redacts(TextKind::Source, untouched).1, 0, "{untouched}");
        }
    }

    #[test]
    fn config_files_redact_any_bound_value() {
        let cases = [
            "DATABASE_PASSWORD=hunter2\n",
            "password = \"hunter2\"\n",
            "db.password: hunter2 # note\n",
            "  \"token\": \"abc\"\n",
            "export GITHUB_TOKEN=ghp_x\n",
            "client-secret: 's3cr3t'\n",
            "credentials: something\n",
        ];
        for text in cases {
            let (out, hits) = redacts(TextKind::Config, text);
            assert_eq!(hits, 1, "{text:?} -> {out:?}");
            assert!(out.contains("[REDACTED]"), "{text:?} -> {out:?}");
            assert!(!out.contains("hunter2"), "{text:?}");
        }
        assert_eq!(
            redacts(TextKind::Config, "password = \"hunter2\"\n").0,
            "password = [REDACTED]\n"
        );
        // Structural values, references and missing values are not secrets.
        for untouched in [
            "password:\n",
            "PASSWORD=\n",
            "password: ${DB_PASSWORD}\n",
            "token: {{ .Values.token }}\n",
            "secret: &anchor\n",
            "api_key: null\n",
            "password_hash: $argon2id$v=19\n",
            "token_url: https://example.com/token\n",
            "secret_name: db\n",
        ] {
            assert_eq!(redacts(TextKind::Config, untouched).1, 0, "{untouched:?}");
        }
        // `.netrc` style space separated values.
        assert_eq!(
            redacts(
                TextKind::Config,
                "machine example.com login me password hunter2\n"
            )
            .0,
            "machine example.com login me password [REDACTED]\n"
        );
    }

    #[test]
    fn source_only_redacts_long_literals_assigned_to_secret_keys() {
        for text in [
            "const GITHUB_TOKEN = \"abcdefghijklmnopqrstuvwxyz0123456789\";\n",
            "const SECRET: &str = \"abcdefghijklmnopqrstuvwxyz0123456789\";\n",
            "apiKey := \"abcdefghijklmnopqrstuvwxyz0123456789\"\n",
            "export const TOKEN: string = 'abcdefghijklmnopqrstuvwxyz0123456789';\n",
            "    password: \"correct-horse-battery-staple\",\n",
            "db_password = \"abcdefghijklmnop\"\n",
        ] {
            let (out, hits) = redacts(TextKind::Source, text);
            assert_eq!(hits, 1, "{text:?} -> {out:?}");
            assert!(out.contains("[REDACTED]"), "{out:?}");
        }
        assert_eq!(
            redacts(
                TextKind::Source,
                "const TOKEN: &str = \"abcdefghijklmnopqrstuvwxyz0123456789\";\n"
            )
            .0,
            "const TOKEN: &str = \"[REDACTED]\";\n"
        );
    }

    #[test]
    fn ordinary_source_code_is_never_mangled() {
        for untouched in [
            "    password: String,\n",
            "pub password: Option<String>,\n",
            "const TOKEN = lex();\n",
            "let secret = cfg.secret;\n",
            "fn token_url(&self) -> String {\n",
            "password: \"abc\".to_owned(),\n",
            "struct PasswordHash;\n",
            "tokenizer.next();\n",
            "self.password_hash = hash;\n",
            "let api_key = std::env::var(\"API_KEY\");\n",
            "max_token_count: 4096,\n",
        ] {
            assert_eq!(redacts(TextKind::Source, untouched).1, 0, "{untouched:?}");
            assert_eq!(redacts(TextKind::Source, untouched).0, untouched);
        }
    }

    #[test]
    fn command_output_redacts_env_style_lines_only_at_column_zero() {
        let (out, hits) = redacts(
            TextKind::Output,
            "HOME=/home/me\nDB_PASSWORD=hunter2\nPATH=/usr/bin\n",
        );
        assert_eq!(hits, 1);
        assert_eq!(
            out,
            "HOME=/home/me\nDB_PASSWORD=[REDACTED]\nPATH=/usr/bin\n"
        );
        // Indented source that happens to be printed keeps its shape.
        assert_eq!(redacts(TextKind::Output, "    password: String,\n").1, 0);
        assert_eq!(
            redacts(TextKind::Output, "  \"password\": \"hunter2\"\n").1,
            0
        );
        assert_eq!(
            redacts(TextKind::Output, "  \"password\": \"abcdefghijklmnop\"\n").0,
            "  \"password\": \"[REDACTED]\"\n"
        );
    }

    #[test]
    fn kind_is_selected_from_file_names_and_commands() {
        assert_eq!(text_kind_for_path(Path::new("/w/.env")), TextKind::Config);
        assert_eq!(
            text_kind_for_path(Path::new("/w/.env.production")),
            TextKind::Config
        );
        assert_eq!(
            text_kind_for_path(Path::new("/w/app/local.YAML")),
            TextKind::Config
        );
        assert_eq!(
            text_kind_for_path(Path::new("/w/Cargo.toml")),
            TextKind::Config
        );
        assert_eq!(
            text_kind_for_path(Path::new("/w/settings.properties")),
            TextKind::Config
        );
        assert_eq!(text_kind_for_path(Path::new("/w/.netrc")), TextKind::Config);
        assert_eq!(
            text_kind_for_path(Path::new("/w/src/main.rs")),
            TextKind::Source
        );
        assert_eq!(
            text_kind_for_path(Path::new("/w/data.json")),
            TextKind::Source
        );

        assert_eq!(text_kind_for_command("printenv"), TextKind::Config);
        assert_eq!(
            text_kind_for_command("/usr/bin/env | sort"),
            TextKind::Config
        );
        assert_eq!(text_kind_for_command("cat .env.local"), TextKind::Config);
        assert_eq!(
            text_kind_for_command("type config\\prod.yaml"),
            TextKind::Config
        );
        assert_eq!(text_kind_for_command("cat src/main.rs"), TextKind::Output);
        assert_eq!(text_kind_for_command("cargo test"), TextKind::Output);
    }

    #[test]
    fn exact_secret_and_extra_patterns_are_erased() {
        let redactor = redactor()
            .with_exact_secret("  k7Xp9QmR2vT4wY6zA1bC3dE5fG7hJ9kL0mN2qRs \n")
            .with_exact_secret("short");
        let (out, hits) = redactor.redact_counted(
            TextKind::Source,
            "url http://127.0.0.1:3006/mcp/k7Xp9QmR2vT4wY6zA1bC3dE5fG7hJ9kL0mN2qRs short\n",
        );
        assert_eq!(hits, 1);
        assert_eq!(
            out,
            "url http://127.0.0.1:3006/mcp/[REDACTED:LITERAL] short\n"
        );

        let config = RedactionConfig {
            extra_patterns: vec![r"(?i)tenant[_-]?id\s*[:=]\s*\w+".into(), r"(".into()],
            ..RedactionConfig::default()
        };
        assert!(Redactor::new(&config, None).is_err());
        let config = RedactionConfig {
            extra_patterns: vec![r"(?i)tenant[_-]?id\s*[:=]\s*[\w\-]+".into()],
            ..RedactionConfig::default()
        };
        let redactor = Redactor::new(&config, None).unwrap();
        assert_eq!(
            redactor.redact(TextKind::Output, "TENANT_ID=contoso-01"),
            "[REDACTED]"
        );
    }

    #[test]
    fn disabled_redactor_and_placeholders_are_inert() {
        let text = format!("aws_key = \"{}IOSFODNN7EXAMPLE\"\n", "AKIA");
        let disabled = Redactor::disabled();
        assert_eq!(
            disabled.redact_counted(TextKind::Config, &text),
            (text.clone(), 0)
        );
        assert!(!disabled.blocks_sensitive_files());
        // Placeholders produced by an earlier pass never match again.
        let out = redacts(TextKind::Config, "password = \"hunter2\"\n").0;
        let again = redacts(TextKind::Config, &out);
        assert_eq!(again.0, out);
        assert_eq!(again.1, 0);
    }

    #[test]
    fn disabled_redaction_preserves_truncated_streams_and_erases_exact_secrets() {
        let secret = "literal-value-in-test-output";
        let stdout = format!("password=sample\n{secret}\n[... 32 bytes omitted ...]\nstdout tail");
        let stderr = format!("stderr head\n[... 64 bytes omitted ...]\n{secret}\nstderr tail");
        let mut result = crate::process::ProcessResult {
            exit_code: Some(0),
            stdout: stdout.clone(),
            stderr: stderr.clone(),
            duration_ms: 0,
            timed_out: false,
            cancelled: false,
            truncated: true,
            stdout_truncated: true,
            stderr_truncated: true,
            stdout_total_bytes: 128,
            stderr_total_bytes: 128,
            stdout_omitted_bytes: 32,
            stderr_omitted_bytes: 64,
        };
        let redactor = redactor().with_enabled(false).with_exact_secret(secret);
        assert_eq!(redactor.filter_process(TextKind::Output, &mut result), 2);
        assert_eq!(result.stdout, stdout.replace(secret, LITERAL_PLACEHOLDER));
        assert_eq!(result.stderr, stderr.replace(secret, LITERAL_PLACEHOLDER));
    }

    #[test]
    fn sensitive_files_are_blocked_unless_allow_listed() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("fixtures")).unwrap();
        let config = RedactionConfig {
            allow_paths: vec![PathBuf::from("fixtures")],
            ..RedactionConfig::default()
        };
        let redactor = Redactor::new(&config, Some(temp.path())).unwrap();
        assert!(redactor.is_sensitive_file(Path::new("/w/.env")));
        assert!(redactor.is_sensitive_file(Path::new("/w/deploy/id_rsa")));
        assert!(redactor.is_sensitive_file(Path::new("/w/cert.pem")));
        assert!(redactor.is_sensitive_file(Path::new("/w/server.key")));
        assert!(redactor.is_sensitive_file(Path::new("/w/.netrc")));
        assert!(!redactor.is_sensitive_file(Path::new("/w/src/main.rs")));
        assert!(!redactor.is_sensitive_file(&temp.path().join("fixtures/.env.test")));
        assert!(!redactor.is_sensitive_file(&temp.path().join("fixtures/new/.env")));
    }

    #[test]
    fn json_values_and_lists_are_redacted_in_place() {
        let mut value = serde_json::json!({
            "summary": format!("used {}IOSFODNN7EXAMPLE", "AKIA"),
            "nested": ["keep", "password = \"abcdefghijklmnop\""],
            "count": 3
        });
        assert_eq!(redactor().redact_value(&mut value), 2);
        assert_eq!(value["summary"], "used [REDACTED:AWS_ACCESS_KEY_ID]");
        assert_eq!(value["nested"][1], "password = \"[REDACTED]\"");

        let mut items = vec![
            "a".to_owned(),
            format!("{}123456789012-abcdefghijklm", "xoxp-"),
        ];
        assert_eq!(redactor().redact_list(TextKind::Output, &mut items), 1);
        assert_eq!(items[1], "[REDACTED:SLACK_TOKEN]");
    }

    #[test]
    fn truncated_process_output_preserves_errors_and_redacts_secrets_and_headless_pem() {
        let body = "K8R9QkqYZAbCdEfGhIjKlMnOpQrStUvWxYz0123456789aBcDeFgHiJkLmNoPqRsTuVw";
        let aws = format!("{}IOSFODNN7EXAMPLE", "AKIA");
        let stdout = format!(
            "running 12 tests\n{aws}\n[... 4096 bytes omitted ...]\n{body}\n-----END PRIVATE KEY-----\nerror[E0308]: mismatched types\n"
        );
        let mut result = crate::process::ProcessResult {
            exit_code: Some(101),
            stdout,
            stderr: "stderr head\n[... 512 bytes omitted ...]\nDB_PASSWORD=hunter2\npanic at src/lib.rs:42\n".to_string(),
            duration_ms: 120,
            timed_out: false,
            cancelled: false,
            truncated: true,
            stdout_truncated: true,
            stderr_truncated: true,
            stdout_total_bytes: 8192,
            stderr_total_bytes: 1024,
            stdout_omitted_bytes: 4096,
            stderr_omitted_bytes: 512,
        };
        let hits = redactor().filter_process(TextKind::Output, &mut result);
        assert!(hits >= 3, "hits={hits}");
        assert!(
            result.stdout.contains("error[E0308]: mismatched types"),
            "{}",
            result.stdout
        );
        assert!(
            result.stdout.contains("[REDACTED:AWS_ACCESS_KEY_ID]"),
            "{}",
            result.stdout
        );
        assert!(
            result.stdout.contains("[REDACTED:PRIVATE_KEY]"),
            "{}",
            result.stdout
        );
        assert!(!result.stdout.contains(body), "{}", result.stdout);
        assert!(!result.stdout.contains(&aws), "{}", result.stdout);
        assert!(
            result.stderr.contains("panic at src/lib.rs:42"),
            "{}",
            result.stderr
        );
        assert!(
            result.stderr.contains("DB_PASSWORD=[REDACTED]"),
            "{}",
            result.stderr
        );
        assert!(!result.stderr.contains("hunter2"), "{}", result.stderr);
    }

    #[test]
    fn placeholder_write_back_is_detected() {
        assert!(introduces_placeholder("a = 1", "a = [REDACTED]"));
        assert!(introduces_placeholder("", "key = \"[REDACTED:AUTH]\""));
        assert!(!introduces_placeholder("x = [REDACTED]", "x = [REDACTED]"));
        assert!(!introduces_placeholder("a = 1", "a = 2"));
        assert!(!introduces_placeholder("a [REDACTED] b", "a b"));
    }
}
