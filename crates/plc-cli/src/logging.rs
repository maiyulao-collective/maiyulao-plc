//! Structured runtime logging (`docs/OBSERVABILITY_AND_CI_SPEC_V1.md` §2.2).
//!
//! * Logs go to **stderr** (JSON lines, or a compact `pretty` form on a TTY) and
//!   optionally to an append-only `--log-file` rotated at [`ROTATE_BYTES`]
//!   (keeping [`ROTATE_KEEP`] files). Nothing here ever writes to stdout: under
//!   `mcp` stdout carries JSON-RPC only, and the deprecated MCP
//!   `notifications/message` channel (SEP-2577) is deliberately not used.
//! * Level: `--log-level` > `PLC_LOG` > `RUST_LOG` (simple level) > `warn`.
//! * Every record is a `BTreeMap` (stable key order), secrets are redacted and
//!   strings are truncated on UTF-8 character boundaries.
//!
//! Pure `std` + `serde_json`: no `tracing` / `log` dependency.

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// A `--log-file` is rotated once it would grow past 64 MiB.
pub const ROTATE_BYTES: u64 = 64 * 1024 * 1024;
/// Rotated history files kept (`<file>.1` .. `<file>.5`).
pub const ROTATE_KEEP: u32 = 5;
/// Strings longer than this many characters are truncated ...
pub const MAX_STR_CHARS: usize = 200;
/// ... to their first `TRUNC_HEAD` characters, `…`, and their last `TRUNC_TAIL`.
pub const TRUNC_HEAD: usize = 140;
pub const TRUNC_TAIL: usize = 32;
/// Arrays keep at most this many items (plus one `"…(+N more)"` marker).
pub const MAX_ARRAY_ITEMS: usize = 64;
/// Hard cap of one serialized log line (bytes, newline excluded).
pub const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_DEPTH: usize = 8;
const REDACTED: &str = "[REDACTED]";

/// Key fragments whose values are never logged.
#[rustfmt::skip]
const SECRET_KEYS: [&str; 10] = [
    "token", "secret", "password", "passwd", "api_key", "apikey", "authorization", "cookie",
    "credential", "private_key",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }

    /// Parse a level name (`trace` folds to `debug`, `off`/`none` to `error`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "error" | "off" | "none" => Some(Self::Error),
            "warn" | "warning" => Some(Self::Warn),
            "info" => Some(Self::Info),
            "debug" | "trace" => Some(Self::Debug),
            _ => None,
        }
    }

    /// Simple-level reading of an `env_logger`-style `RUST_LOG`: the last
    /// directive that is a bare level or ends in `=<level>`.
    pub fn from_rust_log(s: &str) -> Option<Self> {
        s.split(',')
            .rev()
            .find_map(|d| Self::parse(d.rsplit('=').next().unwrap_or(d)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Format {
    Json,
    Pretty,
}

/// Resolved logging configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogConfig {
    pub level: Level,
    pub format: Format,
    pub file: Option<PathBuf>,
}

impl LogConfig {
    /// CLI flags > `PLC_LOG` > `RUST_LOG` > `warn`; `mcp` and non-TTY stderr
    /// default to JSON, an interactive terminal to `pretty`.
    pub fn resolve(
        level: Option<Level>,
        format: Option<Format>,
        file: Option<PathBuf>,
        mcp: bool,
    ) -> Self {
        let env = |k: &str| std::env::var(k).ok();
        let level = level
            .or_else(|| env("PLC_LOG").as_deref().and_then(Level::parse))
            .or_else(|| env("RUST_LOG").as_deref().and_then(Level::from_rust_log))
            .unwrap_or(Level::Warn);
        let tty = !mcp && std::io::stderr().is_terminal();
        let format = format.unwrap_or(if tty { Format::Pretty } else { Format::Json });
        Self {
            level,
            format,
            file,
        }
    }
}

struct RotatingFile {
    path: PathBuf,
    file: File,
    bytes: u64,
}

impl RotatingFile {
    fn open(path: &Path) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let bytes = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            file,
            bytes,
        })
    }

    fn rotated(&self, n: u32) -> PathBuf {
        let mut os = self.path.clone().into_os_string();
        os.push(format!(".{n}"));
        PathBuf::from(os)
    }

    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        let len = line.len() as u64 + 1;
        if self.bytes > 0 && self.bytes + len > ROTATE_BYTES {
            self.file.flush()?;
            let oldest = self.rotated(ROTATE_KEEP);
            if oldest.exists() {
                fs::remove_file(&oldest)?;
            }
            for n in (1..ROTATE_KEEP).rev() {
                let from = self.rotated(n);
                if from.exists() {
                    fs::rename(&from, self.rotated(n + 1))?;
                }
            }
            fs::rename(&self.path, self.rotated(1))?;
            *self = Self::open(&self.path.clone())?;
        }
        self.file.write_all(line.as_bytes())?;
        self.file.write_all(b"\n")?;
        self.bytes += len;
        Ok(())
    }
}

struct Logger {
    format: Format,
    file: Mutex<Option<RotatingFile>>,
}

static LEVEL: OnceLock<Level> = OnceLock::new();
static LOGGER: OnceLock<Logger> = OnceLock::new();

/// Install the process-wide logger (first call wins). A `--log-file` that
/// cannot be opened degrades to stderr with one warning.
pub fn init(cfg: &LogConfig) {
    let _ = LEVEL.set(cfg.level);
    // `emit` already works here (the level is set): it prints JSON to stderr.
    let file = cfg.file.as_deref().and_then(|p| {
        RotatingFile::open(p)
            .map_err(|e| {
                let f = fields([("error", Value::String(e.to_string()))]);
                warn(
                    "logging",
                    "cannot open --log-file; logging to stderr only",
                    f,
                );
            })
            .ok()
    });
    let _ = LOGGER.set(Logger {
        format: cfg.format,
        file: Mutex::new(file),
    });
}

/// Current minimum level.
pub fn level() -> Level {
    LEVEL.get().copied().unwrap_or(Level::Warn)
}

/// `true` when records of `level` are emitted.
pub fn enabled(level: Level) -> bool {
    level <= self::level()
}

/// Build a field map from `(key, value)` pairs (`null` values are dropped).
pub fn fields<const N: usize>(pairs: [(&str, Value); N]) -> BTreeMap<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

pub fn error(component: &str, message: &str, fields: BTreeMap<String, Value>) {
    emit(Level::Error, component, message, fields);
}

pub fn warn(component: &str, message: &str, fields: BTreeMap<String, Value>) {
    emit(Level::Warn, component, message, fields);
}

pub fn info(component: &str, message: &str, fields: BTreeMap<String, Value>) {
    emit(Level::Info, component, message, fields);
}

/// Wall-clock milliseconds since the Unix epoch (0 if the clock is before it).
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Emit one record (no-op below the configured level).
pub fn emit(level: Level, component: &str, message: &str, fields: BTreeMap<String, Value>) {
    if !enabled(level) {
        return;
    }
    let record = build_record(level, component, message, fields, now_ms());
    let json = encode_line(&record);
    let Some(logger) = LOGGER.get() else {
        eprintln!("{json}");
        return;
    };
    match logger.format {
        Format::Json => eprintln!("{json}"),
        Format::Pretty => eprintln!("{}", pretty_line(&record)),
    }
    let mut guard = logger.file.lock().unwrap_or_else(PoisonError::into_inner);
    // A failing file is dropped, so this warning is emitted at most once.
    if let Some(e) = guard.as_mut().and_then(|f| f.write_line(&json).err()) {
        *guard = None;
        drop(guard);
        let f = self::fields([("error", Value::String(e.to_string()))]);
        warn(
            "logging",
            "--log-file write failed; logging to stderr only",
            f,
        );
    }
}

/// The sanitized record (`ts_unix_ms`, `level`, `trace_id`, `component`,
/// `message` + caller fields), keys in `BTreeMap` order.
pub fn build_record(
    level: Level,
    component: &str,
    message: &str,
    fields: BTreeMap<String, Value>,
    ts_unix_ms: u64,
) -> BTreeMap<String, Value> {
    let mut rec: BTreeMap<String, Value> = BTreeMap::new();
    for (k, v) in fields.into_iter().filter(|(_, v)| !v.is_null()) {
        let v = sanitize_field(&k, v);
        rec.insert(k, v);
    }
    rec.entry("trace_id".into())
        .or_insert_with(|| Value::String(String::new()));
    rec.insert("ts_unix_ms".into(), Value::from(ts_unix_ms));
    rec.insert("level".into(), Value::String(level.as_str().into()));
    rec.insert("component".into(), Value::String(truncate_str(component)));
    let message = truncate_str(&redact_inline(message));
    rec.insert("message".into(), Value::String(message));
    rec
}

/// One JSON line, capped at [`MAX_LINE_BYTES`] (an oversized record keeps only
/// its envelope and `"line_truncated": true`).
pub fn encode_line(rec: &BTreeMap<String, Value>) -> String {
    let line = serde_json::to_string(rec).unwrap_or_default();
    if line.len() <= MAX_LINE_BYTES {
        return line;
    }
    let keep = ["component", "level", "message", "trace_id", "ts_unix_ms"];
    let mut small: BTreeMap<String, Value> = rec
        .iter()
        .filter(|(k, _)| keep.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    small.insert("line_truncated".into(), Value::Bool(true));
    serde_json::to_string(&small).unwrap_or_default()
}

/// `LEVEL component: message {other fields as JSON}`.
fn pretty_line(rec: &BTreeMap<String, Value>) -> String {
    let get = |k: &str| rec.get(k).and_then(Value::as_str).unwrap_or_default();
    let skip = ["level", "component", "message", "ts_unix_ms"];
    let rest: BTreeMap<&String, &Value> = rec
        .iter()
        .filter(|(k, v)| !skip.contains(&k.as_str()) && *v != "")
        .collect();
    let (level, component) = (get("level").to_ascii_uppercase(), get("component"));
    let rest = serde_json::to_string(&rest).unwrap_or_default();
    format!("{level} {component}: {} {rest}", get("message"))
}

/// `true` when `key` names a credential or an environment value.
pub fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    SECRET_KEYS.iter().any(|s| k.contains(s)) || k == "env" || k.starts_with("env_")
}

fn sanitize_field(key: &str, value: Value) -> Value {
    if is_secret_key(key) {
        return Value::String(REDACTED.into());
    }
    sanitize_value(value, 0)
}

/// Redact secret keys, truncate strings and arrays, bound nesting depth.
pub fn sanitize_value(value: Value, depth: usize) -> Value {
    match value {
        Value::String(s) => Value::String(truncate_str(&redact_inline(&s))),
        Value::Array(_) | Value::Object(_) if depth >= MAX_DEPTH => Value::String("…".into()),
        Value::Array(items) => {
            let extra = items.len().saturating_sub(MAX_ARRAY_ITEMS);
            let mut out: Vec<Value> = items
                .into_iter()
                .take(MAX_ARRAY_ITEMS)
                .map(|v| sanitize_value(v, depth + 1))
                .collect();
            if extra > 0 {
                out.push(Value::String(format!("…(+{extra} more)")));
            }
            Value::Array(out)
        }
        Value::Object(map) => {
            let out: Map<String, Value> = map
                .into_iter()
                .map(|(k, v)| {
                    let v = if is_secret_key(&k) {
                        Value::String(REDACTED.into())
                    } else {
                        sanitize_value(v, depth + 1)
                    };
                    (k, v)
                })
                .collect();
            Value::Object(out)
        }
        other => other,
    }
}

/// UTF-8 safe truncation: more than [`MAX_STR_CHARS`] characters become the
/// first [`TRUNC_HEAD`] + `…` + the last [`TRUNC_TAIL`] characters.
pub fn truncate_str(s: &str) -> String {
    let count = s.chars().count();
    if count <= MAX_STR_CHARS {
        return s.to_string();
    }
    let head: String = s.chars().take(TRUNC_HEAD).collect();
    let tail: String = s.chars().skip(count - TRUNC_TAIL).collect();
    format!("{head}…{tail}")
}

/// Mask inline credentials in free text: `<secret-key><sep><value>` (sep is
/// `=` or `:`, optionally quoted) and `Bearer <value>`.
pub fn redact_inline(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let bytes = s.as_bytes();
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    let stop = |b: &u8| b.is_ascii_whitespace() || b"\"',&;})".contains(b);
    let rest = |i: usize| bytes.get(i..).unwrap_or_default();
    let value_end = |i: usize| {
        let end = rest(i).iter().position(stop);
        end.map_or(bytes.len().max(i), |p| i + p)
    };
    let skip = |i: usize, set: &[u8]| i + rest(i).iter().take_while(|b| set.contains(b)).count();
    for key in SECRET_KEYS.iter().copied().chain(["bearer"]) {
        let mut from = 0;
        while let Some(pos) = lower.get(from..).and_then(|rest| rest.find(key)) {
            let after = from + pos + key.len();
            from = after;
            let (start, ok) = if key == "bearer" {
                let i = skip(after, b" ");
                (i, i > after)
            } else {
                let i = skip(after, b"\"' ");
                let ok = matches!(bytes.get(i), Some(b'=' | b':'));
                (skip(i + 1, b"\"' "), ok)
            };
            let end = value_end(start);
            if ok && end > start {
                cuts.push((start, end));
            }
        }
    }
    cuts.sort_unstable();
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for (start, end) in cuts {
        if start < last {
            continue;
        }
        out.push_str(s.get(last..start).unwrap_or_default());
        out.push_str(REDACTED);
        last = end;
    }
    out.push_str(s.get(last..).unwrap_or_default());
    out
}

/// Write a machine-readable command report to stderr (the documented report
/// channel of `export-st` / `export-smt` when stdout carries the export
/// itself). This is a result, not a log record, so it ignores the log level.
pub fn stderr_report(value: &Value) {
    let text = serde_json::to_string_pretty(value).unwrap_or_default();
    eprintln!("{text}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_parse_and_order() {
        assert_eq!(Level::parse("WARN"), Some(Level::Warn));
        assert_eq!(Level::parse("trace"), Some(Level::Debug));
        assert_eq!(Level::parse("loud"), None);
        assert_eq!(
            Level::from_rust_log("hyper=info,plc_cli=debug"),
            Some(Level::Debug)
        );
        assert_eq!(Level::from_rust_log("info"), Some(Level::Info));
        assert_eq!(Level::from_rust_log("x=y"), None);
        assert!(Level::Error < Level::Debug);
    }

    #[test]
    fn utf8_truncation_keeps_char_boundaries() {
        let short = "工".repeat(MAX_STR_CHARS);
        assert_eq!(truncate_str(&short), short);
        let long = format!("{}{}", "工程".repeat(150), "尾".repeat(40));
        let t = truncate_str(&long);
        assert_eq!(t.chars().count(), TRUNC_HEAD + 1 + TRUNC_TAIL);
        assert!(t.starts_with(&"工程".repeat(70)));
        assert!(t.ends_with(&"尾".repeat(32)));
        assert!(t.contains('…'));
        assert_eq!(truncate_str(""), "");
        let edge = "é".repeat(MAX_STR_CHARS + 1);
        assert_eq!(
            truncate_str(&edge).chars().count(),
            TRUNC_HEAD + 1 + TRUNC_TAIL
        );
    }

    #[test]
    fn secrets_are_redacted() {
        assert!(is_secret_key("API_KEY"));
        assert!(is_secret_key("x-authorization"));
        assert!(is_secret_key("env_HOME"));
        assert!(!is_secret_key("tool"));
        let s = redact_inline("GET /x?token=abc123&api_key: \"sk-999\" Bearer eyJhbGc ok");
        assert!(!s.contains("abc123") && !s.contains("sk-999") && !s.contains("eyJhbGc"));
        assert!(s.ends_with(" ok"), "{s}");
        assert_eq!(redact_inline("token bucket"), "token bucket");
        assert_eq!(redact_inline("password="), "password=");
        assert_eq!(redact_inline("token"), "token");
        let rec = build_record(
            Level::Info,
            "cli",
            "password=hunter2",
            fields([
                ("api_key", Value::String("sk-live".into())),
                ("env", serde_json::json!({"HOME": "/root"})),
                ("detail", serde_json::json!({"cookie": "c", "n": [1, 2]})),
                ("cache_hit", Value::Null),
            ]),
            1,
        );
        let line = encode_line(&rec);
        for leak in ["hunter2", "sk-live", "/root", "\"c\"", "cache_hit"] {
            assert!(!line.contains(leak), "{line}");
        }
        assert_eq!(rec["trace_id"], "");
    }

    #[test]
    fn arrays_and_lines_are_capped() {
        let v = sanitize_value(Value::Array((0..100).map(Value::from).collect()), 0);
        let arr = v.as_array().cloned().unwrap_or_default();
        assert_eq!(arr.len(), MAX_ARRAY_ITEMS + 1);
        assert_eq!(arr[MAX_ARRAY_ITEMS], "…(+36 more)");
        let big: Vec<Value> = (0..64).map(|_| Value::String("x".repeat(199))).collect();
        let many: BTreeMap<String, Value> = (0..20)
            .map(|i| (format!("f{i}"), Value::Array(big.clone())))
            .collect();
        let line = encode_line(&build_record(Level::Warn, "cli", "m", many, 1));
        assert!(line.len() <= MAX_LINE_BYTES);
        assert!(line.contains("\"line_truncated\":true"));
    }

    #[test]
    fn log_file_rotates_and_keeps_five() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plc.log");
        let mut f = RotatingFile::open(&path).unwrap();
        for _ in 0..7 {
            f.bytes = ROTATE_BYTES; // pretend the file is full
            f.write_line("{}").unwrap();
        }
        for n in 1..=ROTATE_KEEP {
            assert!(f.rotated(n).exists(), "missing .{n}");
        }
        assert!(!f.rotated(ROTATE_KEEP + 1).exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}\n");
    }
}
