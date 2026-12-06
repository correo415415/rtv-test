//! Optional config file with default options (`config.toml`).
//!
//! Location: `$RTV_CONFIG` if set, else `$XDG_CONFIG_HOME/rtv/config.toml`
//! / `~/.config/rtv/config.toml` (Windows: `%APPDATA%\rtv\config.toml`).
//! `RTV_CONFIG=none` skips it.
//!
//! The format is a flat TOML subset — `key = value` lines with strings,
//! numbers and booleans, `#` comments — and the keys are the long CLI
//! options (`-` or `_`, both work):
//!
//! ```toml
//! backend = "kitty"
//! scale = 0.8
//! hwdec = "none"
//! alang = "spa"
//! chat = true
//! ```
//!
//! Each entry becomes CLI arguments placed BEFORE the real ones, so the
//! command line always wins (clap keeps the last value of an option).
//! No TOML crate: the flat subset is all rtv needs, and a parse problem
//! is a warning, never a reason not to play.

use std::path::PathBuf;

/// Options accepted in the file: (name, takes a value).
const KEYS: &[(&str, bool)] = &[
    ("backend", true),
    ("scale", true),
    ("loop-video", false),
    ("stats", false),
    ("no-audio", false),
    ("audio-backend", true),
    ("hwdec", true),
    ("alang", true),
    ("slang", true),
    ("ytdl", false),
    ("ytdl-format", true),
    ("chat", false),
    ("speed", true),
    ("resume", false),
    ("volume", true),
    ("no-remember", false),
    ("deinterlace", true),
    ("loop-playlist", false),
    ("shuffle", false),
    ("verbose", false),
    #[cfg(feature = "gui")]
    ("gui", false),
];

pub fn path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RTV_CONFIG") {
        if p == "none" || p.is_empty() {
            return None;
        }
        return Some(PathBuf::from(p));
    }
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    base.map(|b| b.join("rtv").join("config.toml"))
}

/// CLI arguments from the config file, plus warnings to print.
pub fn load() -> (Vec<String>, Vec<String>) {
    let Some(p) = path() else {
        return (Vec::new(), Vec::new());
    };
    match std::fs::read_to_string(&p) {
        Ok(text) => {
            let (args, warns) = parse(&text);
            let warns = warns
                .into_iter()
                .map(|w| format!("rtv: {}: {w}", p.display()))
                .collect();
            (args, warns)
        }
        // No file is the normal case; an explicit RTV_CONFIG that
        // can't be read deserves a word.
        Err(e) if std::env::var_os("RTV_CONFIG").is_some() => {
            (Vec::new(), vec![format!("rtv: can't read {}: {e}", p.display())])
        }
        Err(_) => (Vec::new(), Vec::new()),
    }
}

#[derive(Debug, PartialEq)]
enum Value {
    Str(String),
    Bool(bool),
    Num(String),
}

pub fn parse(text: &str) -> (Vec<String>, Vec<String>) {
    let mut args = Vec::new();
    let mut warns = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let lineno = n + 1;
        if line.starts_with('[') {
            warns.push(format!("line {lineno}: sections aren't supported (flat keys only)"));
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            warns.push(format!("line {lineno}: expected `key = value`"));
            continue;
        };
        let key = k.trim().trim_matches('"').replace('_', "-");
        let Some(&(name, takes_value)) = KEYS.iter().find(|(name, _)| *name == key) else {
            warns.push(format!("line {lineno}: unknown option `{}`", k.trim()));
            continue;
        };
        let Some(val) = parse_value(v.trim()) else {
            warns.push(format!("line {lineno}: can't parse the value of `{name}`"));
            continue;
        };
        match (takes_value, val) {
            (false, Value::Bool(true)) => args.push(format!("--{name}")),
            (false, Value::Bool(false)) => {}
            (false, _) => warns.push(format!("line {lineno}: `{name}` takes true/false")),
            (true, Value::Str(s)) | (true, Value::Num(s)) => {
                // `--key=value` keeps values starting with '-' intact.
                args.push(format!("--{name}={s}"));
            }
            (true, Value::Bool(_)) => warns.push(format!("line {lineno}: `{name}` needs a value")),
        }
    }
    (args, warns)
}

/// Drops a `#` comment that is not inside a quoted string.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    for (i, c) in line.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '#') => return &line[..i],
            _ => {}
        }
    }
    line
}

fn parse_value(v: &str) -> Option<Value> {
    match v {
        "true" => return Some(Value::Bool(true)),
        "false" => return Some(Value::Bool(false)),
        _ => {}
    }
    if let Some(inner) = v.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        // Basic escapes of TOML basic strings.
        let mut out = String::new();
        let mut it = inner.chars();
        while let Some(c) = it.next() {
            if c == '\\' {
                match it.next()? {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    _ => return None,
                }
            } else {
                out.push(c);
            }
        }
        return Some(Value::Str(out));
    }
    if let Some(inner) = v.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Some(Value::Str(inner.to_string())); // literal string
    }
    if !v.is_empty() && v.parse::<f64>().is_ok() {
        return Some(Value::Num(v.to_string()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flat_toml_subset() {
        let text = r#"
            # defaults
            backend = "kitty"   # trailing comment
            scale = 0.8
            loop_video = true
            stats = false
            ytdl-format = 'bv*[height<=?720]+ba/b'
            alang = "spa # not a comment"
            unknown = 3
            [section]
            hwdec = yes
            chat = "x"
        "#;
        let (args, warns) = parse(text);
        assert_eq!(
            args,
            vec![
                "--backend=kitty",
                "--scale=0.8",
                "--loop-video",
                "--ytdl-format=bv*[height<=?720]+ba/b",
                "--alang=spa # not a comment",
            ]
        );
        assert_eq!(warns.len(), 4, "{warns:?}"); // unknown, section, yes, chat="x"
    }
}
