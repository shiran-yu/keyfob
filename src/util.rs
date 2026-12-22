//! Errors, paths, small file and encoding helpers shared by every command.

use base64::Engine;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

/// A secret value; zeroed when dropped.
pub type Secret = Zeroizing<String>;

/// A user-facing error: printed as `keyfob: <msg>`, exit status `code`.
#[derive(Debug)]
pub struct Fail {
    pub msg: String,
    pub code: i32,
}

pub type R<T> = Result<T, Fail>;

pub fn fail<T>(msg: impl Into<String>) -> R<T> {
    Err(Fail { msg: msg.into(), code: 2 })
}

pub fn fail_code<T>(code: i32, msg: impl Into<String>) -> R<T> {
    Err(Fail { msg: msg.into(), code })
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Fail { msg: e.to_string(), code: 2 }
    }
}

// ------------------------------------------------------------------ paths (read on every call, so tests can steer them)
pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

fn xdg(var: &str, fallback: &[&str]) -> PathBuf {
    match std::env::var_os(var) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => fallback.iter().fold(home(), |p, s| p.join(s)),
    }
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("KEYFOB_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| xdg("XDG_CONFIG_HOME", &[".config"]).join("keyfob"))
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("KEYFOB_DATA_DIR").map(PathBuf::from).unwrap_or_else(|| xdg("XDG_DATA_HOME", &[".local", "share"]).join("keyfob"))
}

pub fn claude_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".claude"))
}

pub fn codex_dir() -> PathBuf {
    std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".codex"))
}

pub fn gemini_config_dir() -> PathBuf {
    std::env::var_os("GEMINI_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".gemini/config"))
}

pub fn gemini_cli_dir() -> PathBuf {
    std::env::var_os("GEMINI_CLI_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".gemini/antigravity-cli"))
}

pub fn index_path() -> PathBuf {
    config_dir().join("index.json")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn secrets_file() -> PathBuf {
    data_dir().join("secrets.json")
}

/// `~/x` for display.
pub fn tilde(p: &Path) -> String {
    let h = home();
    match p.strip_prefix(&h) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => p.display().to_string(),
    }
}

// ------------------------------------------------------------------ files
pub fn load_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

/// One of keyfob's own files, `{ "secrets": {...} }`; empty if there is none. One that is there but damaged is an
/// error, so that no caller writes over it.
pub fn load_own(path: &Path) -> R<Value> {
    if !path.try_exists()? {
        return Ok(serde_json::json!({ "secrets": {} }));
    }
    match load_json(path) {
        Some(v) if v["secrets"].is_object() => Ok(v),
        _ => fail(format!("{} is damaged or unreadable: repair it, or move it away to start a new one", tilde(path))),
    }
}

/// The one lock for keyfob's own files: hold it from load to save. Dropping it lets go.
pub fn lock() -> R<fs::File> {
    let dir = data_dir();
    if !dir.is_dir() {
        make_private_dir(&dir)?;
    }
    let f = fs::OpenOptions::new().create(true).append(true).open(dir.join(".lock"))?;
    match f.lock() {
        // some cluster file systems have no locks: go on without
        Err(e) if !matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::ENOLCK | libc::ENOTSUP)) => Err(e.into()),
        _ => Ok(f),
    }
}

/// Write JSON atomically with mode 0600 in a 0700 folder.
pub fn save_json(path: &Path, value: &Value) -> R<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    make_private_dir(dir)?;
    let tmp = dir.join(format!(".{}.tmp-{}", path.file_name().and_then(|s| s.to_str()).unwrap_or("x"), std::process::id()));
    let old = unsafe { libc::umask(0o077) };
    let result = (|| -> R<()> {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.write_all(serde_json::to_string_pretty(value).unwrap_or_default().as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    unsafe { libc::umask(old) };
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub fn make_private_dir(dir: &Path) -> R<()> {
    fs::create_dir_all(dir)?;
    let mode = fs::metadata(dir)?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn mode_of(p: &Path) -> Option<u32> {
    fs::metadata(p).ok().map(|m| m.permissions().mode() & 0o777)
}

// ------------------------------------------------------------------ values
/// Stored form: `b64:<base64>`, so any byte survives every backend's quoting.
pub fn encode(value: &str) -> Secret {
    Zeroizing::new(format!("b64:{}", base64::engine::general_purpose::STANDARD.encode(value.as_bytes())))
}

pub fn decode(stored: &str) -> Option<Secret> {
    match stored.strip_prefix("b64:") {
        Some(b) => {
            let bytes = Zeroizing::new(base64::engine::general_purpose::STANDARD.decode(b.trim()).ok()?);
            String::from_utf8(bytes.to_vec()).ok().map(Zeroizing::new)
        }
        None => Some(Zeroizing::new(stored.to_string())),
    }
}

/// A regex for `value` as URLs, JSON, `repr`, HTML, CSV and a shell trace write it: each sign plain, after
/// backslashes, `%XX`, `\uXXXX`, `&#NN;` or as its own of these writes it.
pub fn escaped_form(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                return c.to_string();
            }
            let percent: String = c.to_string().bytes().map(|b| format!("%{b:02x}")).collect();
            let unicode: String = c.encode_utf16(&mut [0; 2]).iter().map(|u| format!(r"\\+u{u:04x}")).collect();
            let own = match c {
                ' ' => r"|\+",
                '&' => r"|\\*&amp;",
                '<' => r"|\\*&lt;",
                '>' => r"|\\*&gt;",
                '"' => r#"|\\*&quot;|"""#,
                '\'' => r#"|\\*&apos;|''|'\\''|'"'"'"#,
                _ => "",
            };
            format!(r"(\\*{}|(?i:{percent}|{unicode}|\\*&#0*{1};|\\*&#x0*{1:x};){own})", regex::escape(&c.to_string()), c as u32)
        })
        .collect()
}

/// `value` as a URL holds it.
pub fn percent_form(value: &str) -> String {
    value.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// Less than two changes between small letters, capitals, digits and odd signs: `https://`, `Password`, `sk-ant-api03-`.
pub fn like_words(text: &str) -> bool {
    let read = |(i, part): (usize, &str)| match part.get(..2).and_then(|x| u8::from_str_radix(x, 16).ok()) {
        Some(b) if i > 0 => [&[b], &part.as_bytes()[2..]].concat(), // `%2F` is a slash
        _ => part.as_bytes().to_vec(),
    };
    let kind = |b: u8| match b {
        b'a'..=b'z' => 0,
        b'A'..=b'Z' => 1,
        b'0'..=b'9' => 2,
        _ => 3,
    };
    let kinds: Vec<_> = text.split('%').enumerate().flat_map(read).filter(|b| !b"-_./:@?=&+, \n".contains(b)).map(kind).collect();
    kinds.windows(2).filter(|k| k[0] != k[1]).count() < 2
}

/// `text` without the runs of `min` or more bytes that it shares with one of `forms` (a form, what to put there),
/// except those that `keep` keeps. `seen` is `text`, byte for byte, in the letters that the forms use.
pub fn cut_runs(text: &str, seen: &str, min: usize, forms: &[(Secret, &str)], keep: fn(&str) -> bool) -> String {
    let seen = seen.as_bytes();
    let mut grams: HashMap<&[u8], &str> = HashMap::new();
    for (form, mark) in forms {
        for gram in form.as_bytes().windows(min) {
            grams.entry(gram).or_insert(mark);
        }
    }
    let (mut out, mut done, mut at) = (String::new(), 0, 0);
    while at + min <= seen.len() {
        let Some(mark) = grams.get(&seen[at..at + min]) else {
            at += 1;
            continue;
        };
        let (mut from, mut to) = (at, at + min);
        while to < seen.len() && grams.contains_key(&seen[to + 1 - min..=to]) {
            to += 1;
        }
        at = to;
        while !text.is_char_boundary(from) {
            from += 1;
        }
        while !text.is_char_boundary(to) {
            to -= 1;
        }
        if !keep(&text[from..to]) {
            out.push_str(&text[done..from]);
            out.push_str(mark);
            done = to;
        }
    }
    out.push_str(&text[done..]);
    out
}

/// The part of any base64 text around `value` that `value` alone decides, for its three places in a group of bytes.
pub fn base64_parts(value: &str) -> [String; 3] {
    [0, 1, 2].map(|before| {
        let bytes = [&[0; 2][..before], value.as_bytes()].concat();
        base64::engine::general_purpose::STANDARD.encode(&bytes)[(before * 8).div_ceil(6)..bytes.len() * 8 / 6].to_string()
    })
}

pub fn now() -> String {
    let t = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

pub fn user() -> String {
    let uid = unsafe { libc::getuid() };
    let pw = unsafe { libc::getpwuid(uid) };
    if !pw.is_null() {
        let name = unsafe { std::ffi::CStr::from_ptr((*pw).pw_name) };
        if let Ok(s) = name.to_str() {
            return s.to_string();
        }
    }
    std::env::var("USER").unwrap_or_else(|_| uid.to_string())
}

// ------------------------------------------------------------------ names
pub fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
}

pub fn check_name(name: &str) -> R<()> {
    if valid_name(name) {
        Ok(())
    } else {
        fail(format!("'{name}' is not a secret name: lowercase letters, digits, '.', '_' and '-', up to 64"))
    }
}

pub fn valid_env(var: &str) -> bool {
    let b = var.as_bytes();
    !b.is_empty() && (b[0].is_ascii_alphabetic() || b[0] == b'_') && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

/// `t212-isa-key` -> `T212_ISA_KEY`.
pub fn default_env(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect()
}

/// Does a variable name look like it holds a secret? (`SSH_AUTH_SOCK`, `XAUTHORITY`, `OLDPWD`, `KEYTIMEOUT`: no.)
pub fn secret_like_var(var: &str) -> bool {
    let mut up = var.to_ascii_uppercase();
    for harmless in ["TOKENIZER", "TOKEN_COUNT", "TOKEN_LIMIT", "TOKEN_LEN"] {
        up = up.replace(harmless, "");
    }
    // MAX_TOKENS is a count; TOKENS and GITHUB_TOKENS need not be
    let counts = ["MAX", "MIN", "NUM", "N", "TOTAL", "INPUT", "OUTPUT", "PROMPT", "COMPLETION", "CONTEXT", "PER"];
    if up.split('_').any(|p| counts.contains(&p)) {
        up = up.replace("TOKENS", "");
    }
    ["SECRET", "TOKEN", "PASSWORD", "PASSWD", "CREDENTIAL", "API_KEY", "APIKEY", "ACCESS_KEY", "PRIVATE_KEY"].iter().any(|w| up.contains(w))
        || up.ends_with("_KEY")
        || up.ends_with("_PASS")
        || (up == "KEY" && var != "key") // `key` is a loop variable
}

// ------------------------------------------------------------------ options
/// Long options only; `spec` lists (option, takes a value).
pub fn parse_opts(args: &[String], spec: &[(&str, bool)]) -> R<std::collections::BTreeMap<String, String>> {
    let mut out = std::collections::BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match spec.iter().find(|(o, _)| o == a) {
            None => return fail(format!("unknown option {a}")),
            Some((o, true)) => {
                let v = args.get(i + 1).ok_or_else(|| Fail { msg: format!("{o} needs a value"), code: 2 })?;
                out.insert(o.to_string(), v.clone());
                i += 2;
            }
            Some((o, false)) => {
                out.insert(o.to_string(), String::new());
                i += 1;
            }
        }
    }
    Ok(out)
}
