//! A small reader for git's config file format: just enough to look up
//! `remote.<name>.url` and `branch.<name>.{remote,merge}`.
//!
//! Not supported: `include`/`includeIf`, `url.<base>.insteadOf` rewriting and
//! line continuations.

/// Parsed entries of one config file, in file order.
#[derive(Debug, Default)]
pub(crate) struct GitConfig {
    entries: Vec<Entry>,
}

#[derive(Debug)]
struct Entry {
    /// Lowercased section name.
    section: String,
    /// Subsection; case-sensitive, except in the legacy `[section.sub]` form.
    subsection: Option<String>,
    /// Lowercased key name.
    key: String,
    value: String,
}

impl GitConfig {
    pub(crate) fn parse(text: &str) -> Self {
        let mut entries = Vec::new();
        let mut section = String::new();
        let mut subsection = None;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            if let Some(header) = line.strip_prefix('[') {
                let Some(header) = header.rfind(']').map(|end| &header[..end]) else {
                    continue;
                };
                (section, subsection) = parse_header(header);
                continue;
            }
            let (key, value) = match line.split_once('=') {
                Some((key, value)) => (key.trim(), parse_value(value)),
                // A bare key is a boolean `true`.
                None => (
                    line.split([' ', '\t', '#', ';']).next().unwrap_or(line),
                    "true".into(),
                ),
            };
            if section.is_empty() || key.is_empty() {
                continue;
            }
            entries.push(Entry {
                section: section.clone(),
                subsection: subsection.clone(),
                key: key.to_ascii_lowercase(),
                value,
            });
        }
        Self { entries }
    }

    /// Looks up `section.subsection.key`; when a key is set more than once, the
    /// last value wins, as in git.
    pub(crate) fn get(&self, section: &str, subsection: Option<&str>, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|e| {
                e.section.eq_ignore_ascii_case(section)
                    && e.subsection.as_deref() == subsection
                    && e.key.eq_ignore_ascii_case(key)
            })
            .map(|e| e.value.as_str())
    }
}

/// Parses the inside of `[section "subsection"]` or legacy `[section.sub]`.
fn parse_header(header: &str) -> (String, Option<String>) {
    let header = header.trim();
    if let Some((name, rest)) = header.split_once(|c: char| c.is_ascii_whitespace()) {
        let rest = rest.trim();
        let sub = rest
            .strip_prefix('"')
            .and_then(|r| r.strip_suffix('"'))
            .unwrap_or(rest);
        let sub = unescape(sub);
        return (name.to_ascii_lowercase(), Some(sub));
    }
    match header.split_once('.') {
        Some((name, sub)) => (name.to_ascii_lowercase(), Some(sub.to_ascii_lowercase())),
        None => (header.to_ascii_lowercase(), None),
    }
}

/// Parses a value: strips comments and surrounding whitespace outside quotes,
/// removes quotes and resolves escapes.
fn parse_value(raw: &str) -> String {
    let mut out = String::new();
    let mut in_quotes = false;
    // Length of `out` up to the last character that must be kept (quoted or
    // non-whitespace), so unquoted trailing whitespace can be trimmed.
    let mut keep = 0;
    let mut chars = raw.trim_start().chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                keep = out.len();
            }
            '#' | ';' if !in_quotes => break,
            '\\' => {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('b') => {
                        out.pop();
                    }
                    Some(other) => out.push(other),
                    None => {}
                }
                keep = out.len();
            }
            c => {
                out.push(c);
                if in_quotes || !c.is_whitespace() {
                    keep = out.len();
                }
            }
        }
    }
    out.truncate(keep);
    out
}

/// Resolves `\"` and `\\` in a subsection name.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[core]
	repositoryformatversion = 0
	bare = false
	logallrefupdates
[remote "origin"]
	url = git@github.com:vele/nterm.git ; trailing comment
	fetch = +refs/heads/*:refs/remotes/origin/*
[remote "Upstream"]
	url = "https://github.com/up/nterm"   # quoted
[branch "feature/x"]
	remote = origin
	merge = refs/heads/feature/x
[Branch.Legacy]
	remote = upstream
[remote "origin"]
	url = https://github.com/vele/nterm-renamed
"#;

    #[test]
    fn looks_up_values() {
        let cfg = GitConfig::parse(SAMPLE);
        assert_eq!(cfg.get("core", None, "bare"), Some("false"));
        assert_eq!(cfg.get("core", None, "logAllRefUpdates"), Some("true"));
        assert_eq!(
            cfg.get("remote", Some("origin"), "url"),
            Some("https://github.com/vele/nterm-renamed"),
            "last value wins"
        );
        assert_eq!(
            cfg.get("REMOTE", Some("Upstream"), "URL"),
            Some("https://github.com/up/nterm")
        );
        assert_eq!(
            cfg.get("remote", Some("upstream"), "url"),
            None,
            "subsections are case-sensitive"
        );
        assert_eq!(
            cfg.get("branch", Some("feature/x"), "merge"),
            Some("refs/heads/feature/x")
        );
        assert_eq!(
            cfg.get("branch", Some("legacy"), "remote"),
            Some("upstream")
        );
        assert_eq!(cfg.get("branch", Some("main"), "remote"), None);
    }

    #[test]
    fn parses_values() {
        assert_eq!(parse_value(" plain value  "), "plain value");
        assert_eq!(parse_value(r#" "  padded  " # c"#), "  padded  ");
        assert_eq!(parse_value(r#" a "b;c" d"#), "a b;c d");
        assert_eq!(parse_value(r#" tab\there"#), "tab\there");
        assert_eq!(parse_value(r#" esc\"aped"#), "esc\"aped");
    }
}
