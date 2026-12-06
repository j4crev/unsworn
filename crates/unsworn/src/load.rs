//! Loading a project from disk.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use unsworn_core::{Compiled, Diagnostic, Host, compile};

/// Which `.env` file (if any) `unsworn dev` loads into its config and worker
/// environments. Real process environment variables always take precedence.
#[derive(Debug, Clone, Default)]
pub enum EnvFile {
    /// Do not load any `.env` file (`unsworn serve`, or `unsworn dev --no-env-file`).
    #[default]
    None,
    /// Load `<root>/.env` if it exists; ignore silently if absent.
    Default,
    /// Load an explicit path (relative to `<root>` or absolute); error if missing.
    Path(PathBuf),
}

impl EnvFile {
    /// Resolves the `.env` file path on disk, if any.
    pub fn resolve_path(&self, root: &Path) -> Option<PathBuf> {
        match self {
            EnvFile::None => None,
            EnvFile::Default => Some(root.join(".env")),
            EnvFile::Path(p) => {
                if p.is_absolute() {
                    Some(p.clone())
                } else {
                    Some(root.join(p))
                }
            }
        }
    }
}

/// Loads variables from a `.env` file according to `spec`.
/// Returns `(loaded_path, vars)` when a file was read, or `(None, empty)` when
/// skipped or when `EnvFile::Default` does not exist.
pub fn load_dev_env(
    root: &Path,
    spec: &EnvFile,
) -> Result<(Option<PathBuf>, BTreeMap<String, String>), String> {
    let Some(path) = spec.resolve_path(root) else {
        return Ok((None, BTreeMap::new()));
    };
    if matches!(spec, EnvFile::Default) && !path.exists() {
        return Ok((None, BTreeMap::new()));
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("can't read env file {}: {e}", path.display()))?;
    let vars =
        parse_dotenv(&text).map_err(|e| format!("invalid env file {}: {e}", path.display()))?;
    Ok((Some(path), vars))
}

/// Parses `.env` format (`KEY=VALUE`, optional `export ` prefix, single/double
/// quotes, `#` comments). Later lines override earlier lines in the same file.
pub fn parse_dotenv(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line
            .strip_prefix("export ")
            .or_else(|| line.strip_prefix("export\t"))
            .map(str::trim_start)
            .unwrap_or(line);
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(format!("line {line_no}: expected KEY=VALUE"));
        };
        let key = raw_key.trim();
        if key.is_empty()
            || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            || key.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            return Err(format!("line {line_no}: invalid variable name \"{key}\""));
        }
        let val = parse_dotenv_value(raw_val.trim_start(), line_no)?;
        out.insert(key.to_string(), val);
    }
    Ok(out)
}

fn parse_dotenv_value(raw: &str, line_no: usize) -> Result<String, String> {
    if let Some(rest) = raw.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        let mut closed = false;
        while let Some(c) = chars.next() {
            match c {
                '"' => {
                    closed = true;
                    break;
                }
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => {
                        return Err(format!(
                            "line {line_no}: unterminated escape in double-quoted value"
                        ));
                    }
                },
                other => out.push(other),
            }
        }
        if !closed {
            return Err(format!("line {line_no}: unterminated double-quoted value"));
        }
        let trailing = chars.as_str().trim();
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return Err(format!(
                "line {line_no}: unexpected text after closing quote: \"{trailing}\""
            ));
        }
        return Ok(out);
    }
    if let Some(rest) = raw.strip_prefix('\'') {
        let Some((inner, after)) = rest.split_once('\'') else {
            return Err(format!("line {line_no}: unterminated single-quoted value"));
        };
        let trailing = after.trim();
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return Err(format!(
                "line {line_no}: unexpected text after closing quote: \"{trailing}\""
            ));
        }
        return Ok(inner.to_string());
    }
    // Unquoted value: strip `#` comment only when preceded by whitespace.
    let mut end = raw.len();
    let bytes = raw.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            end = i;
            break;
        }
    }
    Ok(raw[..end].trim_end().to_string())
}

/// Reads project files from a root directory.
pub struct FsHost {
    pub root: PathBuf,
}

impl FsHost {
    fn path(&self, rel: &str) -> PathBuf {
        let rel = Path::new(rel);
        if rel.is_absolute() {
            rel.to_path_buf()
        } else {
            self.root.join(rel)
        }
    }
}

pub const SKIP_DIRS: &[&str] = &["node_modules", ".git", "target", "__pycache__", ".venv"];

impl Host for FsHost {
    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.path(path)).ok()
    }

    fn exists(&self, path: &str) -> bool {
        self.path(path).exists()
    }

    fn list(&self, dir: &str) -> Result<Vec<String>, String> {
        let base = self.path(dir);
        if !base.is_dir() {
            return Err("not a directory".into());
        }
        let mut out = Vec::new();
        let mut stack = vec![base.clone()];
        while let Some(d) = stack.pop() {
            let entries = std::fs::read_dir(&d).map_err(|e| e.to_string())?;
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if path.is_dir() {
                    if !SKIP_DIRS.contains(&name.as_str()) {
                        stack.push(path);
                    }
                } else if let Ok(rel) = path.strip_prefix(&base) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

pub const CONFIG_NAMES: &[&str] = &[
    "unsworn.toml",
    "unsworn.yaml",
    "unsworn.yml",
    "unsworn.json",
];

/// Finds the config file in `root`, unless one was given.
pub fn find_config(root: &Path, explicit: Option<&str>) -> String {
    if let Some(c) = explicit {
        return c.to_string();
    }
    CONFIG_NAMES
        .iter()
        .find(|n| root.join(n).exists())
        .unwrap_or(&CONFIG_NAMES[0])
        .to_string()
}

/// Like [`FsHost`], with fallback environment variables loaded from a dev `.env`
/// file. Real process environment variables always take precedence.
pub struct DevFsHost {
    pub fs: FsHost,
    pub env_fallback: BTreeMap<String, String>,
}

impl Host for DevFsHost {
    fn read(&self, path: &str) -> Option<String> {
        self.fs.read(path)
    }

    fn exists(&self, path: &str) -> bool {
        self.fs.exists(path)
    }

    fn list(&self, dir: &str) -> Result<Vec<String>, String> {
        self.fs.list(dir)
    }

    fn env(&self, key: &str) -> Option<String> {
        self.fs
            .env(key)
            .or_else(|| self.env_fallback.get(key).cloned())
    }
}

pub fn load(root: &Path, config: &str) -> Compiled {
    let host = FsHost {
        root: root.to_path_buf(),
    };
    compile(&host, config)
}

pub fn load_with_env(
    root: &Path,
    config: &str,
    env_fallback: BTreeMap<String, String>,
) -> Compiled {
    if env_fallback.is_empty() {
        return load(root, config);
    }
    let host = DevFsHost {
        fs: FsHost {
            root: root.to_path_buf(),
        },
        env_fallback,
    };
    compile(&host, config)
}

/// Prints diagnostics to stderr. Returns the number of errors.
pub fn print_diagnostics(diags: &[Diagnostic]) -> usize {
    for d in diags {
        eprintln!("{d}");
    }
    diags.iter().filter(|d| d.is_error()).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dotenv_formats() {
        let input = r#"
# Full-line comment
PLAIN=hello
export EXPORTED=world
DOUBLE="line1\nline2\t\"quoted\" \\slash" # trailing comment
SINGLE='literal \n $not_expanded' # comment
URL=https://example.com#fragment
WITH_COMMENT=value # inline comment
EMPTY=
OVERRIDE=first
OVERRIDE=second
"#;
        let map = parse_dotenv(input).unwrap();
        assert_eq!(map.get("PLAIN").map(String::as_str), Some("hello"));
        assert_eq!(map.get("EXPORTED").map(String::as_str), Some("world"));
        assert_eq!(
            map.get("DOUBLE").map(String::as_str),
            Some("line1\nline2\t\"quoted\" \\slash")
        );
        assert_eq!(
            map.get("SINGLE").map(String::as_str),
            Some(r"literal \n $not_expanded")
        );
        assert_eq!(
            map.get("URL").map(String::as_str),
            Some("https://example.com#fragment")
        );
        assert_eq!(map.get("WITH_COMMENT").map(String::as_str), Some("value"));
        assert_eq!(map.get("EMPTY").map(String::as_str), Some(""));
        assert_eq!(map.get("OVERRIDE").map(String::as_str), Some("second"));
    }

    #[test]
    fn rejects_invalid_dotenv() {
        assert!(parse_dotenv("NO_EQUALS").is_err());
        assert!(parse_dotenv("123BAD=foo").is_err());
        assert!(parse_dotenv("BAD=\"unterminated").is_err());
        assert!(parse_dotenv("BAD='unterminated").is_err());
        assert!(parse_dotenv("BAD=\"ok\" junk").is_err());
    }
}
