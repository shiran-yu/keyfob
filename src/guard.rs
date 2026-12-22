//! `keyfob guard`: a Claude Code and Codex PreToolUse hook for Bash. It splits the command the way a shell would
//! (quotes, pipes, `;`, `&&`, `$( )`, backticks, `bash -c`, heredocs) and judges each simple command, so a
//! word inside a quoted grep pattern is never mistaken for a command. It denies commands that would print a
//! secret into the conversation, read keyfob's own store, carry a literal token, or need a group's secrets
//! without `keyfob run <group> --`; it asks before `keyfob rm`. It fails open: on any error it says nothing.

use crate::decl::{self, Decls};
use crate::util;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Allow,
    Deny(String),
    Ask(String),
}

// ------------------------------------------------------------------ shell splitting
#[derive(Debug, Default, Clone)]
pub struct Simple {
    pub words: Vec<String>,
    pub redirects: Vec<String>, // redirection targets and here-string / heredoc bodies
}

#[derive(Debug, Default)]
pub struct Parsed {
    pub commands: Vec<Simple>,
    pub nested: Vec<String>, // $( ), backticks: judged as commands of their own
}

#[allow(unused_assignments)] // the word/command macros reset state that the next character may not read
pub fn split(src: &str) -> Parsed {
    let mut p = Parsed::default();
    let chars: Vec<char> = src.chars().collect();
    let mut cur = Simple::default();
    let mut word = String::new();
    let mut in_word = false;
    let mut redirect_next = false;
    let mut pending_heredocs: Vec<(String, bool, usize)> = vec![]; // delimiter, `<<-`, index of its command
    let mut i = 0;

    macro_rules! end_word {
        () => {
            if in_word {
                if redirect_next {
                    cur.redirects.push(std::mem::take(&mut word));
                    redirect_next = false;
                } else {
                    cur.words.push(std::mem::take(&mut word));
                }
                in_word = false;
            }
        };
    }
    macro_rules! end_cmd {
        () => {
            end_word!();
            if !cur.words.is_empty() || !cur.redirects.is_empty() {
                p.commands.push(std::mem::take(&mut cur));
            }
            redirect_next = false;
        };
    }

    // `$(`: text up to the matching `)`, quotes respected; returns (content, index after it)
    fn balanced(chars: &[char], start: usize) -> (String, usize) {
        let (mut depth, mut i, mut out) = (1, start, String::new());
        let mut quote: Option<char> = None;
        while i < chars.len() {
            let c = chars[i];
            match quote {
                Some(q) => {
                    if c == '\\' && q == '"' && i + 1 < chars.len() {
                        out.push(c);
                        out.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    if c == q {
                        quote = None;
                    }
                }
                None => match c {
                    '\'' | '"' => quote = Some(c),
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return (out, i + 1);
                        }
                    }
                    _ => {}
                },
            }
            out.push(c);
            i += 1;
        }
        (out, i)
    }

    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' | '\t' => {
                end_word!();
                i += 1;
            }
            '\n' => {
                end_cmd!();
                i += 1;
                // heredoc bodies start on the next line
                for (delim, strip, at) in std::mem::take(&mut pending_heredocs) {
                    let mut body = String::new();
                    while i < chars.len() {
                        let end = chars[i..].iter().position(|&x| x == '\n').map(|n| i + n).unwrap_or(chars.len());
                        let line: String = chars[i..end].iter().collect();
                        i = (end + 1).min(chars.len());
                        let cmp = if strip { line.trim_start_matches('\t') } else { line.as_str() };
                        if cmp == delim {
                            break;
                        }
                        body.push_str(&line);
                        body.push('\n');
                    }
                    // the rest of the line may run it too: `cat <<EOF | bash`
                    for sc in p.commands.iter_mut().skip(at) {
                        sc.redirects.push(body.clone());
                    }
                }
            }
            ';' | '(' | ')' => {
                end_cmd!();
                i += 1;
            }
            '&' | '|' => {
                end_cmd!();
                i += 1;
                if i < chars.len() && (chars[i] == c || (c == '|' && chars[i] == '&') || (c == '&' && chars[i] == '>')) {
                    if c == '&' && chars[i] == '>' {
                        redirect_next = true;
                    }
                    i += 1;
                }
            }
            '<' | '>' => {
                // `2>` style: a word of digits right before is a file descriptor, not an argument
                if in_word && word.chars().all(|d| d.is_ascii_digit()) {
                    word.clear();
                    in_word = false;
                } else {
                    end_word!();
                }
                if c == '<' && chars.get(i + 1) == Some(&'<') && chars.get(i + 2) != Some(&'<') {
                    // heredoc: read the delimiter word
                    i += 2;
                    let strip = chars.get(i) == Some(&'-');
                    if strip {
                        i += 1;
                    }
                    while i < chars.len() && chars[i] == ' ' {
                        i += 1;
                    }
                    let mut delim = String::new();
                    while i < chars.len() && !chars[i].is_whitespace() && !";&|".contains(chars[i]) {
                        if chars[i] != '\'' && chars[i] != '"' {
                            delim.push(chars[i]);
                        }
                        i += 1;
                    }
                    pending_heredocs.push((delim, strip, p.commands.len()));
                    continue;
                }
                while i < chars.len() && (chars[i] == '<' || chars[i] == '>' || chars[i] == '&' || chars[i] == '|') {
                    i += 1;
                }
                redirect_next = true;
            }
            '#' if !in_word => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '\\' => {
                if let Some(&n) = chars.get(i + 1) {
                    if n != '\n' {
                        word.push(n);
                        in_word = true;
                    }
                }
                i += 2;
            }
            '\'' => {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    word.push(chars[i]);
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() && "\"\\$`\n".contains(chars[i + 1]) {
                        if chars[i + 1] != '\n' {
                            word.push(chars[i + 1]);
                        }
                        i += 2;
                        continue;
                    }
                    if chars[i] == '$' && chars.get(i + 1) == Some(&'(') {
                        let (inner, next) = balanced(&chars, i + 2);
                        p.nested.push(inner.clone());
                        word.push_str("$(");
                        word.push_str(&inner);
                        word.push(')');
                        i = next;
                        continue;
                    }
                    if chars[i] == '`' {
                        let end = chars[i + 1..].iter().position(|&x| x == '`').map(|n| i + 1 + n).unwrap_or(chars.len());
                        p.nested.push(chars[i + 1..end].iter().collect());
                        i = end + 1;
                        continue;
                    }
                    word.push(chars[i]);
                    i += 1;
                }
                i += 1;
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                let (inner, next) = balanced(&chars, i + 2);
                p.nested.push(inner.clone());
                word.push_str("$(");
                word.push_str(&inner);
                word.push(')');
                in_word = true;
                i = next;
            }
            '`' => {
                let end = chars[i + 1..].iter().position(|&x| x == '`').map(|n| i + 1 + n).unwrap_or(chars.len());
                p.nested.push(chars[i + 1..end].iter().collect());
                in_word = true;
                i = end + 1;
            }
            _ => {
                word.push(c);
                in_word = true;
                i += 1;
            }
        }
    }
    end_cmd!();
    p
}

fn base(w: &str) -> &str {
    w.rsplit('/').next().unwrap_or(w)
}

// ------------------------------------------------------------------ what the rules know
pub struct Ctx {
    pub secret_vars: BTreeSet<String>,
    pub protected: Vec<PathBuf>,
    pub patterns: Vec<Regex>,
    pub groups: Vec<GroupRule>,
}

pub struct GroupRule {
    pub name: String,
    pub secrets: BTreeSet<String>,
    pub vars: Vec<String>,
    pub complete: bool,
    pub require_for: Vec<Regex>,
}

/// High-confidence token formats; a declaration's own `pattern`s are added to these.
pub const TOKEN_PATTERNS: &[&str] = &[
    r"sk-ant-[A-Za-z0-9_-]{20,}",
    r"\bsk-(?:proj-)?[A-Za-z0-9_-]{20,}",
    r"\bgh[pousr]_[A-Za-z0-9]{36,}",
    r"\bgithub_pat_[A-Za-z0-9_]{22,}",
    r"\bhf_[A-Za-z0-9]{30,}",
    r"\bxox[abprs]-[A-Za-z0-9-]{10,}",
    r"\bAKIA[0-9A-Z]{16}\b",
    r"\bAIza[0-9A-Za-z_-]{35}\b",
    r"\b[rs]k_live_[0-9A-Za-z]{20,}",
    r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
];

impl Ctx {
    pub fn load() -> Ctx {
        let d: Decls = decl::load();
        let idx = decl::index().unwrap_or_default();
        let mut protected = vec![util::data_dir()];
        protected.extend(d.deny_paths.iter().cloned());
        let mut patterns: Vec<Regex> = TOKEN_PATTERNS.iter().filter_map(|p| Regex::new(p).ok()).collect();
        patterns.extend(d.secrets.values().filter(|s| !s.pattern.is_empty()).filter_map(|s| Regex::new(&s.pattern).ok()));
        let groups = d
            .groups
            .iter()
            .map(|(name, g)| GroupRule {
                name: name.clone(),
                secrets: g.env.values().cloned().collect(),
                vars: g.env.keys().cloned().collect(),
                complete: g.env.values().all(|s| idx.contains_key(s)),
                require_for: g.require_for.iter().filter_map(|r| Regex::new(r).ok()).collect(),
            })
            .collect();
        Ctx { secret_vars: decl::secret_vars(&d), protected, patterns, groups }
    }

    fn load_protected_only() -> Ctx {
        let d: Decls = decl::load();
        let mut protected = vec![util::data_dir()];
        protected.extend(d.deny_paths.iter().cloned());
        Ctx { secret_vars: BTreeSet::new(), protected, patterns: vec![], groups: vec![] }
    }

    fn is_secret_var(&self, var: &str) -> bool {
        self.secret_vars.contains(var) || util::secret_like_var(var)
    }

    /// The first secret variable in `text`, a part of the command `whole`. A mere name (`key`, `token`) is none
    /// where a loop sets it.
    fn mentions_secret_var(&self, text: &str, whole: &str) -> Option<String> {
        let text = Regex::new(r"\$\{\w+:?\+[^{}$`]*\}").unwrap().replace_all(text, ""); // `${X:+set}` shows no value
        let re = Regex::new(r"\$\{?([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        let vars: Vec<String> = re.captures_iter(&text).map(|c| c[1].to_string()).collect();
        vars.into_iter().find(|v| self.secret_vars.contains(v) || ((util::secret_like_var(v) || v == "key") && !self.looped(v, whole)))
    }

    /// Is `var` set only by `for var in ...` or `while read var`?
    fn looped(&self, var: &str, whole: &str) -> bool {
        let cmds = split(whole).commands;
        let words = |c: &Simple| -> Vec<String> { c.words.iter().skip_while(|w| matches!(w.as_str(), "then" | "do" | "else" | "{")).cloned().collect() };
        if cmds.iter().any(|c| words(c).first().is_some_and(|w| w.starts_with(&format!("{var}=")))) {
            return false;
        }
        cmds.iter().enumerate().any(|(i, c)| {
            let w = words(c);
            let list = w.len() > 2 && w[0] == "for" && w[1] == var && w[2] == "in";
            let read = w.first().is_some_and(|x| x == "while" || x == "until") && w.iter().any(|x| x == "read") && w.iter().any(|x| x == var);
            // only a list written out here, or a loop that starts with `do echo $var`, as in 0.2.4
            let plain = list && w[3..].iter().all(|x| !x.is_empty() && !x.contains('$'));
            let shown = || cmds.get(i + 1).is_some_and(|c| c.words.len() > 2 && c.words[0] == "do" && matches!(c.words[1].as_str(), "echo" | "printf") && c.words[2..].join(" ").replace("${", "$").contains(&format!("${var}")));
            (list || read) && (plain || shown())
        })
    }

    fn literal_token(&self, text: &str) -> bool {
        self.patterns.iter().any(|r| r.is_match(text))
    }

    fn protected_path(&self, word: &str) -> Option<PathBuf> {
        self.protected_path_in(word, None)
    }

    fn protected_path_in(&self, word: &str, cwd: Option<&Path>) -> Option<PathBuf> {
        let expanded = if word == "~" {
            util::home()
        } else if let Some(rest) = word.strip_prefix("~/") {
            util::home().join(rest)
        } else if let Some(rest) = word.strip_prefix("$HOME/").or_else(|| word.strip_prefix("${HOME}/")) {
            util::home().join(rest)
        } else {
            PathBuf::from(word)
        };
        let abs = if expanded.is_absolute() {
            expanded
        } else {
            let base = cwd.filter(|c| c.is_absolute())?;
            base.join(expanded)
        };
        let norm = normalize_path(&abs);
        self.protected
            .iter()
            .find(|p| {
                let np = normalize_path(p);
                norm.starts_with(&np) || norm == np
            })
            .cloned()
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// ------------------------------------------------------------------ judging
/// What may stand in front of a command: (word, its options that take a value, words of its own before the command).
const PREFIXES: &[(&str, &str, usize)] = &[
    ("if", "", 0),
    ("then", "", 0),
    ("elif", "", 0),
    ("else", "", 0),
    ("while", "", 0),
    ("until", "", 0),
    ("do", "", 0),
    ("!", "", 0),
    ("{", "", 0),
    ("function", "", 1),
    ("sudo", "-u -g -p -C -D -R -T --user --group", 0),
    ("doas", "-u -C", 0),
    ("command", "", 0),
    ("builtin", "", 0),
    ("exec", "-a", 0),
    ("nohup", "", 0),
    ("time", "-f -o", 0),
    ("nice", "-n --adjustment", 0),
    ("stdbuf", "-i -o -e", 0),
    ("caffeinate", "-t -w", 0),
    ("xargs", "-I -n -P -L -s -d -a -E --max-args --max-procs", 0),
    ("timeout", "-k -s --kill-after --signal", 1),
    ("flock", "-w -E -c --wait --timeout --conflict-exit-code --command", 1),
    ("uv", "-p --python --with --with-editable --with-requirements --extra --group --package --project --directory --env-file", 1), // `uv run`
    ("srun", "-n -N -c -p -t -A -J -G -w -x -o -e -q -D -C --ntasks --nodes --cpus-per-task --partition --time --account --job-name --gpus --gres --mem --jobid --qos --ntasks-per-node --gpus-per-node --gpus-per-task --nodelist --output --error --chdir --constraint --reservation --export --cpu-bind", 0),
    ("ssh", "-B -b -c -D -E -e -F -I -i -J -L -l -m -O -o -P -p -Q -R -S -W -w", 1),
];
const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "ksh", "fish"];
const SCRIPTERS: &[&str] = &["python", "python3", "node", "perl", "ruby", "deno", "bun"];
const STDIN: &[&str] = &["/dev/stdin", "/dev/fd/0", "/proc/self/fd/0"];
const PATH_OK: &[&str] = &["ls", "stat", "test", "[", "mkdir", "chmod", "du", "file"];

fn deny(s: impl Into<String>) -> Verdict {
    Verdict::Deny(format!("[keyfob] {}", s.into()))
}

fn assignment(w: &str) -> Option<(&str, &str)> {
    let (k, v) = w.split_once('=')?;
    if util::valid_env(k) {
        Some((k, v))
    } else {
        None
    }
}

/// Judge one simple command. `wrapped` collects the groups and secrets a `keyfob run` in front named, `calls` the
/// command itself as `name args `, without folder and prefixes.
fn judge_simple(sc: &Simple, ctx: &Ctx, wrapped: &mut BTreeSet<String>, calls: &mut Vec<String>, nested: &mut Vec<String>, whole: &str, depth: usize) -> Verdict {
    let mut w: Vec<String> = sc.words.clone();
    // every word and redirect: literal tokens and protected paths
    for x in w.iter().chain(sc.redirects.iter()) {
        if ctx.literal_token(x) {
            return deny("the command carries a literal token. Store it once (the user pastes `keyfob: <name> <token>` into the chat, or runs `keyfob add <name>` in their terminal), then run the command under `keyfob run <name> -- ...` and read it from the environment.");
        }
    }
    // assignments and wrappers in front of the real command
    loop {
        let Some(first) = w.first() else {
            // no command, but `$(<file)` and `exec 3<file` read it
            return sc.redirects.iter().map(|r| judge_read_path(r, None, ctx)).find(|v| *v != Verdict::Allow).unwrap_or(Verdict::Allow);
        };
        if let Some((k, v)) = assignment(first) {
            if ctx.is_secret_var(k) && v.len() >= 8 && !v.starts_with('$') {
                return deny(format!("${k} is set to a literal value on the command line. Keep it in keyfob and run the command under `keyfob run` instead."));
            }
            w.remove(0);
            continue;
        }
        let b = base(first).to_string();
        let next = w.get(1).map(|s| s.as_str());
        if (b == "command" && matches!(next, Some("-v") | Some("-V"))) || (b == "uv" && next != Some("run")) {
            break;
        }
        if let Some(&(_, valued, mut own)) = PREFIXES.iter().find(|(p, _, _)| *p == b) {
            let full = w.clone();
            w.remove(0);
            while let Some(x) = w.first() {
                let option = x.starts_with('-');
                if !option && own == 0 {
                    break;
                }
                let value = option && valued.split(' ').any(|o| o == x);
                if b == "flock" && (x == "-c" || x == "--command") {
                    nested.extend(w.get(1).cloned());
                }
                own -= usize::from(!option);
                w.drain(..(1 + usize::from(value)).min(w.len()));
            }
            if b == "ssh" {
                // the rest runs there: judged for leaks, but this machine's groups do not apply to it
                let there = w.join(" ");
                // a heredoc is the login shell's script, or goes into the command as `cat <<EOF | command` does here
                let fed = |body: &String| if there.is_empty() { body.clone() } else { format!("cat <<'_FED_' | {}\n{body}\n_FED_", there.replace('\n', ";")) };
                let scripts = sc.redirects.iter().filter(|r| r.contains(char::is_whitespace)).map(fed);
                for cmd in std::iter::once(there.clone()).chain(scripts) {
                    match judge_depth(&cmd, ctx, depth + 1, &mut BTreeSet::new(), &mut vec![]) {
                        Verdict::Allow => {}
                        v => return v,
                    }
                }
                w = full;
                break;
            }
            continue;
        }
        if b == "env" {
            let mut rest: Vec<String> = w[1..].to_vec();
            loop {
                match rest.first().map(|s| s.as_str()) {
                    Some("-u") | Some("--unset") | Some("-C") | Some("--chdir") => {
                        rest.drain(..2.min(rest.len()));
                    }
                    Some(o) if o.starts_with('-') => {
                        rest.remove(0);
                    }
                    Some(a) if assignment(a).is_some() => {
                        let (k, v) = assignment(a).unwrap();
                        if ctx.is_secret_var(k) && v.len() >= 8 && !v.starts_with('$') {
                            return deny(format!("${k} is set to a literal value on the command line. Keep it in keyfob and use `keyfob run`."));
                        }
                        rest.remove(0);
                    }
                    _ => break,
                }
            }
            if rest.is_empty() {
                return deny("`env` with no command prints every environment variable, secrets included. For the names only: `compgen -e` (bash). For a harmless one: `printenv SLURM_JOB_ID`. To test one: `[ -n \"$VAR\" ] && echo set`.");
            }
            w = rest;
            continue;
        }
        if (b == "keyfob" || b == "vault") && matches!(w.get(1).map(|s| s.as_str()), Some("run") | Some("env")) {
            if let Some(cut) = w.iter().position(|x| x == "--") {
                for spec in &w[2..cut] {
                    wrapped.insert(spec.split('=').next().unwrap_or(spec).to_string());
                }
                w = w[cut + 1..].to_vec();
                continue;
            }
            return Verdict::Allow; // malformed; keyfob itself will refuse it
        }
        break;
    }
    let b = base(&w[0]).to_string();
    let args: Vec<&str> = w[1..].iter().map(|s| s.as_str()).collect();
    let sub = args.first().copied().unwrap_or("");
    if !args.iter().any(|a| matches!(*a, "--help" | "--version")) {
        calls.push(format!("{b} {} ", args.join(" ")));
    }

    match b.as_str() {
        "keyfob" | "vault" => match sub {
            "get" => return deny("`keyfob get` prints a secret into the conversation. Run the command that needs it under `keyfob run <group|name> -- <command>`; `keyfob ls` shows what is stored."),
            "rm" | "delete" => return Verdict::Ask(format!("[keyfob] Delete the secret {}? It cannot be undone.", args.get(1).unwrap_or(&"?"))),
            "migrate" if args.contains(&"--apply") => return Verdict::Ask("[keyfob] Copy these Keychain items into keyfob?".into()),
            "add" | "set" => {
                if args.contains(&"--stdin") {
                    let fed = Regex::new(r"(^|[;&|({]\s*|\b(then|else|do)\s+)(echo|printf)\b|<<<").unwrap();
                    if fed.is_match(whole) {
                        return deny("the value would sit in this command, and so in the transcript. Ask the user to paste it into the chat as `keyfob: <name> <token>`, or to run `keyfob add <name>` in their own terminal.");
                    }
                } else if !args.contains(&"--from-env") {
                    return deny("`keyfob add` asks for the value on a terminal the agent does not have. Ask the user to paste it into the chat as `keyfob: <name> <token>` (it is stored before the message is kept), or to run `keyfob add <name>` in their own terminal.");
                }
            }
            _ => {}
        },
        "security" => {
            let reads = args.iter().any(|a| matches!(*a, "find-generic-password" | "find-internet-password")) && args.iter().any(|a| *a == "-w" || *a == "-g" || a.starts_with("-w") || a.starts_with("-g"));
            if reads || matches!(sub, "dump-keychain" | "export" | "-i") {
                return deny("this would print Keychain secrets into the conversation. Use `keyfob run <group|name> -- <command>` to hand a secret to the command that needs it.");
            }
        }
        "secret-tool" if sub == "lookup" => return deny("this would print a stored secret into the conversation. Use `keyfob run <group|name> -- <command>`."),
        "printenv" => {
            if args.iter().all(|a| a.starts_with('-')) || args.iter().any(|a| ctx.is_secret_var(a)) {
                return deny("this prints secret environment variables. To test one: `[ -n \"$VAR\" ] && echo set`.");
            }
        }
        "set" | "export" | "declare" | "typeset" => {
            let names: Vec<&&str> = args.iter().filter(|a| !a.starts_with('-') && !a.starts_with('+')).collect();
            if names.is_empty() && (args.is_empty() || (b != "set" && args.iter().any(|a| matches!(*a, "-p" | "-x" | "-px" | "-xp")))) {
                return deny("this lists every variable, secrets included. To test one: `[ -n \"$VAR\" ] && echo set`.");
            }
            if b == "set" && names.is_empty() && args.contains(&"-x") {
                return deny("`set -x` prints each command with its values, so a secret may end up in the conversation. Leave it out.");
            }
            if b == "set" && args.iter().any(|a| *a == "xtrace" || (a.starts_with('-') && !a.starts_with("--") && a.contains('x'))) {
                if let Some(v) = ctx.mentions_secret_var(whole, whole) {
                    return deny(format!("`set -x` prints each command with its values, ${v} included. Leave it out."));
                }
                let sourced = Regex::new(r"(?i)(^|[;&|\n({])\s*(source|\.)\s+\S*((env|key|token|secret|cred|profile)[^/\s;&|)]*|rc)([\s;&|)]|$)").unwrap();
                if sourced.is_match(whole) {
                    return deny("`set -x` prints every line of the file this command sources, the keys in it included. Leave it out.");
                }
            }
        }
        "echo" | "printf" | "print" | "cat" => {
            for a in &args {
                if let Some(v) = ctx.mentions_secret_var(a, whole) {
                    return deny(format!("this prints ${v}. To test it: `[ -n \"${v}\" ] && echo set`. To feed it to a command: `bash -c '<command> <<< \"${v}\"'`."));
                }
            }
        }
        _ => {}
    }
    if SHELLS.contains(&b.as_str()) {
        if let Some(pos) = args.iter().position(|a| a.starts_with('-') && a.contains('c')) {
            if let Some(script) = args.get(pos + 1) {
                nested.push(script.to_string());
            }
        }
        // a heredoc is its script if it is given no file to run, or the file that this line writes
        let value = |i: usize| i > 0 && args[i - 1].starts_with(['-', '+']) && args[i - 1].ends_with(['o', 'O']); // `-euo pipefail`
        let file = (0..args.len()).find(|&i| !args[i].starts_with(['-', '+']) && !value(i)).map(|i| args[i]);
        let runs_it = match file {
            _ if args.contains(&"-n") => false, // checks the syntax only
            Some(f) if !STDIN.contains(&f) && !args.iter().any(|a| *a == "-s" || (a.starts_with('-') && a.contains('c'))) => {
                Regex::new(&format!(r#"(>|\btee\b)[^;&|<\n]*{}(["'\s;&|<)]|$)"#, regex::escape(base(f)))).unwrap().is_match(whole)
            }
            _ => true,
        };
        // a word without spaces is a file name
        nested.extend(sc.redirects.iter().filter(|r| runs_it && r.contains(char::is_whitespace)).cloned());
    }
    if b == "eval" {
        nested.push(args.join(" "));
    }
    if SCRIPTERS.iter().any(|s| b == *s || b.starts_with(&format!("{s}3.")) || b.starts_with("python3")) {
        // the script: after -c, else in a heredoc, unless there is a file or module to run
        let inline = args.iter().position(|a| matches!(*a, "-c" | "-e" | "--eval" | "-E"));
        let stdin = args.iter().any(|a| *a == "-" || STDIN.contains(a)) || (0..args.len()).all(|i| args[i].starts_with('-') || (i > 0 && matches!(args[i - 1], "-W" | "-X")));
        let code = match inline {
            Some(pos) => args.get(pos + 1).copied().unwrap_or("").to_string(),
            None if stdin => sc.redirects.join("\n"),
            None => String::new(),
        };
        let dump = Regex::new(r"(print|console\.log|puts|p|pp|say)\s*\(?\s*(dict\(|Object\.entries\(|JSON\.stringify\()?\s*(os\.environ|process\.env|ENV|%ENV)\s*\)*\s*(\)|;|$)").unwrap();
        if dump.is_match(&code) {
            return deny("this prints the whole environment, secrets included.");
        }
        let secret = |text: &str| ctx.secret_vars.iter().any(|v| text.contains(v.as_str()));
        // the print call only: its brackets, else up to the end of the line or `;`; quoted strings whole
        let mut brackets = String::from(r"\(\)");
        for _ in 0..4 {
            brackets = format!(r#"\(("[^"\n]*"|'[^'\n]*'|{brackets}|[^()])*\)"#);
        }
        let printy = Regex::new(&format!(r#"\b(print|console\.\w+|puts|say|write)\b *({brackets}|("[^"\n]*"|'[^'\n]*'|[^\n;])*)"#)).unwrap();
        // of a quoted string only what is filled in counts: f'{k}', "$k"
        let quoted = Regex::new(r#""[^"\n]*"|'[^'\n]*'|`[^`]*`"#).unwrap();
        let filled = Regex::new(r"\{[^{}]*\}|\$\w+").unwrap();
        let calls: Vec<String> = printy.find_iter(&code).map(|m| quoted.replace_all(m.as_str(), |q: &regex::Captures| filled.find_iter(&q[0]).map(|f| f.as_str()).collect::<String>()).into_owned()).collect();
        // `k = os.environ['X']`, also in a dict, but not as an argument `f(k=...)`: any print of k may show X
        let held = Regex::new(r"([(,?&]\s*)?\b((\w+\.)*\w+)\s*=\s*[^\n;(]*?\b((environ|getenv|env|ENV)\b[^\n;]*)").unwrap();
        // uses of a key that do not show it: a test, or a request made inside the print call
        let tests = |k: &str| {
            let nest = |a: &str, b: &str| format!(r"{a}([^{a}{b}]|{a}[^{a}{b}]*{b})*{b}");
            let (round, curly) = (nest(r"\(", r"\)"), nest(r"\{", r"\}"));
            Regex::new(&format!(r#"\b(len|length|bool|Boolean|type)\({k}( or (""|'')?)?\)|\bif (not )?{k} else\b|{k} is (not )?None\b|\bnot {k}|!{k}|{k} \? |{k}\??\.length\b|\b(get|post|urlopen|fetch)\({k}|\bauth=\w*{round}|\bheaders: ?{curly}|\b(headers|auth|params|data|json|cookies|\w*token|\w*key)=({curly}|{k})"#)).unwrap()
        };
        let prints_held = held.captures_iter(&code).filter(|c| c.get(1).is_none() && secret(&c[4])).any(|c| {
            let k = regex::escape(&c[2]);
            let tests = tests(&format!(r"\b{k}\b"));
            let shows = Regex::new(&format!(r"(^|[^\w.]){k}([^\w=]|=[^\w.]|=?$)")).unwrap(); // not the `key=` of `sorted(x, key=len)`
            calls.iter().any(|call| shows.is_match(&tests.replace_all(call, "")))
        });
        // the variable itself, where the call reads it; its name in a text or `'X' in os.environ` shows nothing
        let tests = tests(r#"[\w.$]*(environ|getenv|env|ENV)(\.(get|fetch))?([\[({]\s*["']?\w+["']?\s*(,[^()\[\]{}]*)?[\])}]|\.\w+)"#);
        let reads = Regex::new(r"\b(?:environ|getenv|env|ENV)\)*(?:\.(?:get|fetch|pop))?\s*[\[({.]\W*(\w+)").unwrap();
        let prints_read = printy.find_iter(&code).any(|m| reads.captures_iter(&tests.replace_all(m.as_str(), "")).any(|c| ctx.secret_vars.contains(&c[1])));
        if prints_held || prints_read {
            return deny("this script prints a secret environment variable.");
        }
        // any other print may show it (r.request.headers, a loop over names), and Claude Code's filter knows stored values only
        let asks = Regex::new(r#"["']\w+["'] (not )?in os\.environ\b"#).unwrap();
        // `os.environ[k]` and `os.environ.items()` may read any variable
        let any = Regex::new(r"\b(environ|getenv)(\.get)?\s*[\[(]\s*[A-Za-z_]|\benviron\.(items|values)\b").unwrap();
        if inline.is_some() && printy.is_match(&code) && (secret(&asks.replace_all(&code, "")) || (secret(&code) && any.is_match(&code))) {
            return deny("this script names a secret variable and prints, so the value may end up in the conversation. Put it in a file, make sure that it does not print the secret, and run the file under `keyfob run`.");
        }
    }
    if b == "curl" || b == "wget" || b == "http" || b == "xh" {
        let user_pass = Regex::new(r"^[A-Za-z0-9._-]{12,}:[A-Za-z0-9._/+=-]{12,}$").unwrap();
        let bearer = Regex::new(r"(?i)authorization:\s*(bearer|token|basic)\s+[A-Za-z0-9._/+=-]{16,}").unwrap();
        for (i, a) in args.iter().enumerate() {
            let val = if *a == "-u" || *a == "--user" || *a == "-H" || *a == "--header" { args.get(i + 1).copied() } else { None };
            if let Some(v) = val {
                if user_pass.is_match(v) || bearer.is_match(v) {
                    return deny("the request carries a literal credential. Read it from the environment and run under `keyfob run`.");
                }
            }
        }
    }
    if !PATH_OK.contains(&b.as_str()) {
        for x in w.iter().skip(1).chain(sc.redirects.iter()) {
            if let Some(p) = ctx.protected_path(x) {
                return deny(format!("{} holds secrets; reading it would put them in the conversation. Use `keyfob ls` and `keyfob run`.", util::tilde(&p)));
            }
        }
    }
    Verdict::Allow
}

pub fn judge(cmd: &str, ctx: &Ctx) -> Verdict {
    judge_depth(cmd, ctx, 0, &mut BTreeSet::new(), &mut vec![])
}

fn judge_depth(cmd: &str, ctx: &Ctx, depth: usize, wrapped: &mut BTreeSet<String>, calls: &mut Vec<String>) -> Verdict {
    if depth > 4 {
        return Verdict::Allow;
    }
    let parsed = split(cmd);
    let mut nested = parsed.nested.clone();
    let mut ask = None;
    for sc in &parsed.commands {
        match judge_simple(sc, ctx, wrapped, calls, &mut nested, cmd, depth) {
            Verdict::Allow => {}
            Verdict::Ask(r) => ask = ask.or(Some(r)),
            d => return d,
        }
    }
    for inner in nested {
        match judge_depth(&inner, ctx, depth + 1, wrapped, calls) {
            Verdict::Allow => {}
            Verdict::Ask(r) => ask = ask.or(Some(r)),
            d => return d,
        }
    }
    // a command a group's declaration says needs its secrets, not run under `keyfob run <group>`
    if depth == 0 {
        // from its first word on, so that a name in an argument or a text does not count
        let called = |r: &Regex| calls.iter().any(|c| r.find(c).map(|m| m.start() == 0).unwrap_or(false));
        for g in &ctx.groups {
            if !g.complete || !g.require_for.iter().any(called) {
                continue;
            }
            let covered = wrapped.contains(&g.name) || g.secrets.iter().all(|s| wrapped.contains(s)) || g.vars.iter().all(|v| std::env::var_os(v).is_some());
            if !covered {
                return deny(format!("this command needs the {0} secrets, which are in keyfob, not in the environment. Run it as: keyfob run {0} -- <the same command>", g.name));
            }
        }
    }
    ask.map(Verdict::Ask).unwrap_or(Verdict::Allow)
}

fn hook_result(verdict: Verdict, codex: bool) -> Option<Value> {
    let (decision, reason) = match verdict {
        Verdict::Allow => return None,
        Verdict::Deny(r) => ("deny", r),
        Verdict::Ask(r) if codex => (
            "deny",
            format!("{r} Codex hooks cannot request approval yet; run this command yourself in a terminal if you want to proceed."),
        ),
        Verdict::Ask(r) => ("ask", r),
    };
    Some(json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": decision, "permissionDecisionReason": reason } }))
}

fn antigravity_hook_result(verdict: Verdict) -> Value {
    match verdict {
        Verdict::Allow => json!({ "decision": "allow" }),
        Verdict::Deny(r) => json!({ "decision": "deny", "reason": r }),
        Verdict::Ask(r) => json!({ "decision": "ask", "reason": r }),
    }
}

pub fn judge_read_path(path: &str, cwd: Option<&Path>, ctx: &Ctx) -> Verdict {
    if let Some(p) = ctx.protected_path_in(path, cwd) {
        return deny(format!("{} holds secrets; reading it would put them in the conversation. Use `keyfob ls` and `keyfob run`.", util::tilde(&p)));
    }
    Verdict::Allow
}

fn extract_read_path(v: &Value) -> Option<&str> {
    let args = &v["toolCall"]["args"];
    let input = &v["tool_input"];
    [
        args["Path"].as_str(),
        args["AbsolutePath"].as_str(),
        args["TargetFile"].as_str(),
        args["path"].as_str(),
        args["file_path"].as_str(),
        input["file_path"].as_str(),
        input["Path"].as_str(),
        input["AbsolutePath"].as_str(),
        input["TargetFile"].as_str(),
        input["path"].as_str(),
    ]
    .into_iter()
    .flatten()
    .find(|s| !s.trim().is_empty())
}

/// The hook: Antigravity, Claude Code or Codex PreToolUse JSON on stdin, a decision on stdout.
pub fn hook() -> i32 {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return 0;
    }
    let v: Value = match serde_json::from_str(&input) {
        Ok(v) => v,
        Err(_) => return 0,
    };
    let cwd = v["cwd"].as_str().map(Path::new);
    let is_antigravity = v.get("toolCall").is_some() || std::env::var("KEYFOB_HOOK_HOST").as_deref() == Ok("antigravity");
    if is_antigravity {
        let tool = v["toolCall"]["name"].as_str().or_else(|| v["tool_name"].as_str()).unwrap_or("");
        if matches!(tool, "read_file" | "view_file" | "Read") {
            let verdict = match extract_read_path(&v) {
                Some(path) => judge_read_path(path, cwd, &Ctx::load_protected_only()),
                None => Verdict::Allow,
            };
            println!("{}", antigravity_hook_result(verdict));
            return 0;
        }
        if !tool.is_empty() && tool != "run_command" && tool != "Bash" {
            println!("{}", json!({ "decision": "allow" }));
            return 0;
        }
        let cmd = v["toolCall"]["args"]["CommandLine"]
            .as_str()
            .or_else(|| v["toolCall"]["args"]["command"].as_str())
            .or_else(|| v["tool_input"]["command"].as_str())
            .unwrap_or("");
        if cmd.trim().is_empty() {
            println!("{}", json!({ "decision": "allow" }));
            return 0;
        }
        let output = antigravity_hook_result(judge(cmd, &Ctx::load()));
        println!("{output}");
        return 0;
    }

    let tool = v["tool_name"].as_str().unwrap_or("");
    let codex = std::env::var("KEYFOB_HOOK_HOST").as_deref() == Ok("codex");
    if matches!(tool, "Read" | "read_file" | "view_file") {
        if let Some(path) = extract_read_path(&v) {
            if let Some(output) = hook_result(judge_read_path(path, cwd, &Ctx::load_protected_only()), codex) {
                println!("{output}");
            }
        }
        return 0;
    }
    if !tool.is_empty() && tool != "Bash" && tool != "run_command" {
        return 0;
    }
    let cmd = v["tool_input"]["command"].as_str().or_else(|| v["tool_input"]["CommandLine"].as_str()).unwrap_or("");
    if cmd.trim().is_empty() {
        return 0;
    }
    if let Some(output) = hook_result(judge(cmd, &Ctx::load()), codex) {
        println!("{output}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Ctx {
        Ctx {
            secret_vars: ["BINANCE_API_KEY", "BINANCE_SECRET_KEY", "MINERU_TOKEN"].iter().map(|s| s.to_string()).collect(),
            protected: vec![PathBuf::from("/home/u/.local/share/keyfob"), util::home().join(".binance")],
            patterns: TOKEN_PATTERNS.iter().map(|p| Regex::new(p).unwrap()).collect(),
            groups: vec![GroupRule {
                name: "binance".into(),
                secrets: ["binance-key", "binance-secret"].iter().map(|s| s.to_string()).collect(),
                vars: vec!["BINANCE_API_KEY".into(), "BINANCE_SECRET_KEY".into()],
                complete: true,
                require_for: vec![Regex::new(r"(^|[\s;&|(/])binance-cli\b").unwrap()],
            }],
        }
    }

    fn allowed(c: &str) -> bool {
        judge(c, &ctx()) == Verdict::Allow
    }
    fn denied(c: &str) -> bool {
        matches!(judge(c, &ctx()), Verdict::Deny(_))
    }

    #[test]
    fn words_inside_quotes_are_not_commands() {
        // both of these were refused by the old regex guard
        assert!(allowed(r#"grep -n -E "^\s+[a-z]+[:?(]|stdin|env|argv" types.d.ts"#));
        assert!(allowed(r#"grep -rn -E "vault (env|get)|trading-vault" plugins"#));
        assert!(allowed("echo 'keyfob get x is how you would do it' > notes.md"));
    }

    #[test]
    fn printing_secrets_is_denied() {
        assert!(denied("keyfob get binance-key"));
        assert!(denied("cd /tmp && keyfob get x | pbcopy"));
        assert!(denied("echo $(keyfob get x)"));
        assert!(denied("bash -c 'keyfob get x'"));
        assert!(denied("env"));
        assert!(denied("env | grep KEY"));
        assert!(denied("printenv"));
        assert!(denied("printenv MINERU_TOKEN"));
        assert!(denied("echo $MINERU_TOKEN"));
        assert!(denied("printf '%s' \"${BINANCE_SECRET_KEY}\""));
        assert!(denied("echo $GITHUB_TOKEN"));
        assert!(denied("export -p"));
        assert!(denied("set"));
        assert!(denied("security find-generic-password -s keyfob/x -w"));
        assert!(denied("secret-tool lookup service keyfob name x"));
        assert!(denied("python3 -c 'import os; print(os.environ)'"));
        assert!(denied("node -e 'console.log(process.env)'"));
        assert!(denied("python3 -c \"import os;print(os.environ['MINERU_TOKEN'])\""));
    }

    #[test]
    fn harmless_env_use_is_allowed() {
        assert!(allowed("env FOO=1 make test"));
        assert!(allowed("[ -n \"$MINERU_TOKEN\" ] && echo set"));
        assert!(allowed("printenv HOME"));
        assert!(allowed("echo $HOME $PATH"));
        assert!(allowed("export PATH=$PATH:/opt/bin"));
        assert!(allowed("python3 -c \"import os,re;print(sorted(k for k in os.environ if re.search('KEY',k)))\""));
        assert!(allowed("keyfob ls --json"));
        assert!(allowed("keyfob add mineru-token --from-env MINERU_TOKEN"));
    }

    #[test]
    fn literal_tokens_are_denied() {
        assert!(denied("curl -H 'Authorization: Bearer abcdefghijklmnopqrstuvwxyz123' https://api.x"));
        assert!(denied("curl -u AAAAAAAAAAAAAAAA:BBBBBBBBBBBBBBBB https://live.trading212.com"));
        assert!(denied("MINERU_TOKEN=eyJhbGciOiJIUzI1NiJ9xyz python3 run.py"));
        assert!(denied("git clone https://ghp_abcdefghijklmnopqrstuvwxyz0123456789AB@github.com/x/y"));
        assert!(denied("echo sk-ant-api03-abcdefghijklmnopqrstuvwxyz | keyfob add a --stdin"));
        assert!(denied("keyfob add anthropic --stdin <<< 'abc'"));
        assert!(denied("keyfob add anthropic"));
    }

    #[test]
    fn protected_paths_are_denied() {
        assert!(denied("cat /home/u/.local/share/keyfob/secrets.json"));
        assert!(denied("cat /tmp/../home/u/.local/share/keyfob/secrets.json"));
        assert!(denied("grep api ~/.binance/main"));
        assert!(denied("python3 x.py < /home/u/.local/share/keyfob/secrets.json"));
        assert!(allowed("ls -la /home/u/.local/share/keyfob"));
        assert!(matches!(judge_read_path("/home/u/.local/share/keyfob/secrets.json", None, &ctx()), Verdict::Deny(_)));
        assert!(matches!(judge_read_path("secrets.json", Some(Path::new("/home/u/.local/share/keyfob")), &ctx()), Verdict::Deny(_)));
        assert_eq!(judge_read_path("/tmp/readme.md", None, &ctx()), Verdict::Allow);
    }

    #[test]
    fn group_commands_need_keyfob_run() {
        if std::env::var_os("BINANCE_API_KEY").is_some() {
            return;
        }
        assert!(denied("binance-cli futures-usds futures-account-balance-v3"));
        assert!(denied("cd x && /opt/bin/binance-cli spot ping"));
        assert!(allowed("keyfob run binance -- binance-cli futures-usds futures-account-balance-v3"));
        assert!(allowed("vault env binance -- binance-cli spot ping"));
        assert!(allowed("keyfob run binance-key binance-secret -- binance-cli spot ping"));
        // printing through a wrapped command is still printing
        assert!(denied("keyfob run binance -- sh -c 'echo $BINANCE_API_KEY'"));
        // naming the command is not calling it
        all(allowed, &[
            "which binance-cli && ls",
            "command -v binance-cli",
            "echo binance-cli is here",
            "git commit -m 'use binance-cli here'",
            "cat > README.md <<'EOF'\nrun binance-cli spot ping\nEOF",
            "binance-cli --version",
            "binance-cli spot --help",
        ]);
        all(denied, &[
            "V=$(binance-cli spot ping)",
            "for i in 1 2; do binance-cli spot ping; done",
            "nice -n 10 binance-cli spot ping",
            "sudo -u bob binance-cli spot ping",
            "bash -c 'binance-cli spot ping'",
            "command binance-cli spot ping",
        ]);
    }

    #[test]
    fn the_echo_refusal_names_a_form_that_works() {
        let Verdict::Deny(why) = judge("keyfob run mineru -- sh -c 'printf %s \"$MINERU_TOKEN\" | docker login --password-stdin'", &ctx()) else { panic!() };
        assert!(why.contains("<<< \"$MINERU_TOKEN\""), "{why}");
        assert!(allowed("keyfob run mineru -- bash -c 'docker login --password-stdin <<< \"$MINERU_TOKEN\"'"));
    }

    fn all(verdict: fn(&str) -> bool, cases: &[&str]) {
        let wrong: Vec<_> = cases.iter().filter(|c| !verdict(c)).collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn leaks_inside_blocks_and_behind_wrappers_are_denied() {
        all(denied, &[
            "if true; then keyfob get x; fi",
            "if ! env; then ls; fi",
            "if ls; then ls; else printenv; fi",
            "for i in 1 2; do env | sort; done",
            "for i in 1 2; do FOO=1 keyfob get x; done",
            "while true; do echo $MINERU_TOKEN; done",
            "{ keyfob get x; }",
            "! keyfob get x",
            "f() { printenv; }; f",
            "function f { printenv; }; f",
            "for i in 1; do echo abc | keyfob add x --stdin; done",
            "for i in 1; do MINERU_TOKEN=abcdefgh1234 python3 run.py; done",
            "nice -n 10 keyfob get x",
            "flock -w 900 /tmp/l nice -n 15 keyfob get x",
            "flock -w 900 /tmp/l -c 'keyfob get x'",
            "timeout -k 5 10 env",
            "sudo -u bob env",
            "ls | xargs -n 1 keyfob get",
            "uv run env",
            "uv run --with requests python3 -c \"import os;print(os.environ['MINERU_TOKEN'])\"",
            "srun env",
            "srun -n 1 --gpus 1 --cpu-bind none env",
            "ssh box 'env'",
            "ssh -p 22 box keyfob get x",
            "ssh box 'cd x && echo $MINERU_TOKEN'",
            "ssh box < /home/u/.local/share/keyfob/secrets.json",
        ]);
    }

    #[test]
    fn keyfob_run_works_inside_blocks_and_behind_wrappers() {
        all(allowed, &[
            "for m in a b; do keyfob run binance -- binance-cli analyze -i $m.mp4; done",
            "for m in a b; do OMP_NUM_THREADS=1 keyfob run binance -- binance-cli analyze -i $m.mp4; done",
            "if keyfob run binance -- binance-cli spot ping; then echo ok; fi",
            "flock -w 900 /tmp/l nice -n 15 keyfob run binance -- binance-cli spot ping",
            "flock /tmp/l -c 'keyfob run binance -- binance-cli spot ping'",
            "srun -n 1 keyfob run binance -- binance-cli spot ping",
            "X=$(keyfob run binance -- binance-cli spot ping); echo done",
            "for key in a b; do echo $key; done",
            "while read -r key v; do echo \"$key $v\"; done",
            "ssh box",
            "ssh box 'nvidia-smi; ls -la'",
            "ssh box 'binance-cli spot ping'", // the secrets of this machine are not there
            "uv sync",
        ]);
    }

    #[test]
    fn a_script_may_print_but_not_its_key() {
        all(allowed, &[
            "keyfob run mineru -- python3 -c \"import os;ok='MINERU_TOKEN' in os.environ;print(ok)\"",
            "keyfob run mineru -- node - <<'EOF'\nfetch(u,{headers:{k:process.env.MINERU_TOKEN}}).then(r=>r.text())\nconsole.log('sent')\nEOF",
            "keyfob run mineru -- python3 - <<'EOF'\nimport os\nk = os.environ['MINERU_TOKEN']\nprint('sent')\nEOF",
        ]);
        // an inline script that names a key does not print at all, however it reads it
        all(denied, &[
            "keyfob run mineru -- python3 -c \"import os,requests;r=requests.get('https://x',headers={'k':os.environ['MINERU_TOKEN']});print(r.status_code)\"",
            "keyfob run mineru -- python3 -c \"import os;k=os.environ['MINERU_TOKEN'];print('k', len(k))\"",
            "keyfob run mineru -- node -e \"fetch(u,{headers:{k:process.env.MINERU_TOKEN}}).then(r=>r.text())\nconsole.log('sent')\"",
            "node -e \"console.log(!!process.env.MINERU_TOKEN)\"",
            "python3 -c \"import os\nfor k in ('MINERU_TOKEN','BINANCE_API_KEY'):\n    print(k, os.environ.get(k))\"",
            "python3 -c \"import os\nfor k in ('MINERU_TOKEN','BINANCE_API_KEY'):\n    v = os.environ.get(k, ''); print(k, v[:6], len(v))\"",
            "python3 -c \"import os; print('MINERU_TOKEN' in os.environ and [os.environ[k][:6] for k in os.environ if 'MINERU' in k])\"",
            "python3 -c \"import os; print('MINERU_TOKEN' in os.environ, [v[:6] for v in os.environ.values()])\"",
        ]);
        all(denied, &[
            "keyfob run mineru -- python3 -c \"import os,sys;sys.stdout.write(os.environ['MINERU_TOKEN'])\"",
            "keyfob run mineru -- python3 -c \"import os;print('a;b', os.environ['MINERU_TOKEN'])\"",
            "keyfob run mineru -- python3 -c \"import os\nprint(\n  os.environ['MINERU_TOKEN'])\"",
            "keyfob run mineru -- python3 -c \"import os;k=os.environ['MINERU_TOKEN'];print(k)\"",
            "keyfob run mineru -- python3 -c \"import os;k=os.getenv('MINERU_TOKEN');print(f'k={k[:6]}')\"",
            "keyfob run mineru -- node -e \"const k = process.env.MINERU_TOKEN; console.log('k', k)\"",
            "keyfob run mineru -- python3 -c \"import os;h={'Authorization': 'Bearer ' + os.environ['MINERU_TOKEN'], 'n': os.environ['N']};print(h)\"",
            "keyfob run mineru -- python3 - <<'EOF'\nimport os\nprint(os.environ['MINERU_TOKEN'])\nEOF",
            "python3 - <<'EOF' 2>&1 | tail -5\nimport os\nprint(os.environ)\nEOF",
            "keyfob run mineru -- python3 -c \"import os,json;d={'a':os.environ['MINERU_TOKEN']};print(json.dumps(d))\"",
            "keyfob run mineru -- node -e \"const k = process.env.MINERU_TOKEN; console.error(k.slice(0, 12))\"",
            "keyfob run mineru -- perl -e 'my $k=$ENV{MINERU_TOKEN}; print \"k=$k\"'",
        ]);
        let with_k = |then: &str| format!("keyfob run mineru -- python3 - <<'EOF'\nimport os,requests;k=os.environ['MINERU_TOKEN'];{then}\nEOF");
        for shows in [
            "print(str(k))", "print(repr(k))", "print('%s' % k)", "print('{}'.format(k))", "print(f'{k!r}')", "print(f'{k=}')", "print(k or 'none')",
            "print(k if k else 'missing')", "print(len(k), k)", "print(k.encode().hex())", "print(k.strip()[:12])", "print(f'{k:.12}')",
            "print('%.12s' % k)", "print(len(k), k[:12], k[-4:])", "print(\n  'k is',\n  k[:12])",
        ] {
            assert!(denied(&with_k(shows)), "{shows}");
        }
        for hides in [
            "print('set' if k else 'missing')", "print(k is not None)", "print(bool(k))", "print(f'k: {len(k)}')",
            "headers={'k':k};r=requests.get('https://x',headers=headers);print(r.headers)",
            "r=requests.get('https://x',headers={'k':os.environ['MINERU_TOKEN']});print(r.headers)",
        ] {
            assert!(allowed(&with_k(hides)), "{hides}");
        }
    }

    #[test]
    fn tracing_and_token_counts_are_not_leaks() {
        all(allowed, &[
            "echo $MAX_TOKENS",
            "echo \"tokens: $NUM_TOKENS\"",
            "echo $TOKENIZERS_PARALLELISM",
            "key=results/run_12; ls out/$key",
            "TOKENIZER=meta-llama/Llama-3 python3 train.py",
            "TOKENIZER_PATH=/data/llama/tokenizer python3 train.py",
        ]);
        all(denied, &[
            "set -x; curl -H \"Authorization: Bearer $MINERU_TOKEN\" https://x",
            "set -euxo pipefail\ncurl -H \"Authorization: Bearer $MINERU_TOKEN\" https://x",
            "set -x; source ./svc.env",
            "set -x; make test",
            "keyfob run mineru -- bash -c 'set -x; source ./up.sh'",
            "for i in 1 2; do set -e -x; . ./svc.conf; done",
            "set -ex\n. ~/.bashrc\nmake test",
            "set",
            "declare -x",
            "echo $KEY",
            "key=$(cut -d= -f2- svc.env); echo $key",
            "echo $GITHUB_TOKENS",
            "TOKENIZER_API_KEY=abcdefgh1234 python3 train.py",
            "TOKENS=$(cat keyfile)\necho $TOKENS",
            "Key=$(cat keyfile); echo $Key",
        ]);
    }

    #[test]
    fn a_name_that_only_a_loop_sets_is_not_a_secret() {
        all(allowed, &[
            "for key in a b; do\n  echo $key\ndone",
            "for secret in hf-token wandb-key; do echo \"== $secret\"; keyfob run $secret -- true && echo ok; done",
            "for token in '<s>' '</s>'; do echo \"$token $(grep -c -- \"$token\" vocab.txt)\"; done",
            "if ls; then for sort_key in psnr ssim; do echo \"== $sort_key\"; python3 rank.py --by $sort_key; done; fi",
            "while read -r token count; do echo \"$token -> $count\"; done < vocab_counts.txt",
            "while IFS== read -r key v; do echo \"${key}\"; done < conf.ini",
            "for token_limit in 512 1024; do echo \"== $token_limit\"; python3 run.py; done",
            "ssh box 'for token_limit in 512 1024; do echo \"== $token_limit\"; done'",
            "if [ \"$token_count\" -gt 100 ]; then echo \"too long: $token_count\"; fi",
            "if true; then echo \"MINERU_TOKEN: ${MINERU_TOKEN:+set}\"; fi",
        ]);
        all(denied, &[
            "for i in 1; do echo $GITHUB_TOKEN; done",
            "while read -r MINERU_TOKEN; do echo $MINERU_TOKEN; done < f",
            "read -r key < keyfile; echo \"${key:0:10}\"",
            "keyfob run mineru -- bash -c 'read -r key <<< \"$MINERU_TOKEN\"; echo \"$key\"'",
            "read GITHUB_TOKEN < f; echo $GITHUB_TOKEN",
            "echo 'ready for the key'; key=$(cat keyfile); echo $key",
            "key=$(cat keyfile); echo $key # read the key",
            "for key in a b; do ls $key; done; key=$(cat keyfile); echo $key",
            "echo ${MINERU_TOKEN:+$MINERU_TOKEN}",
            "echo ${MINERU_TOKEN:-none}",
            "for token in $GITHUB_TOKEN; do\n  echo \"$token\"\ndone",
            "for key in $(cat keyfile); do\n  echo \"$key\"\ndone",
            "for key in `cat keyfile`; do\n  echo \"$key\"\ndone",
            "while read -r key; do\n  echo \"$key\"\ndone < keyfile",
            "while read -r token; do\n  echo \"$token\"\ndone <<< \"$GITHUB_TOKEN\"",
        ]);
    }

    #[test]
    fn a_script_may_name_and_use_its_key_in_a_print_call() {
        let run = |code: &str| format!("keyfob run mineru -- python3 - <<'EOF'\n{code}\nEOF");
        for code in [
            "print('MINERU_TOKEN' in os.environ, len(os.environ['MINERU_TOKEN']))",
            "print('MINERU_TOKEN set:', bool(os.environ.get('MINERU_TOKEN')))",
            "print('set' if os.environ.get('MINERU_TOKEN') else 'missing', os.getenv('MINERU_TOKEN', '') is not None)",
            "print(f\"{len(os.environ.get('MINERU_TOKEN') or '')} characters\")",
            "if 'MINERU_TOKEN' not in os.environ: print('MINERU_TOKEN is not set; run this under keyfob run mineru --')",
            "print(requests.get(url, headers={'Authorization': f\"Bearer {os.environ['MINERU_TOKEN']}\"}).status_code)",
            "key = os.environ['MINERU_TOKEN']\nprint(requests.get(url, headers={'x-api-key': key}).status_code)",
            "key = os.environ['MINERU_TOKEN']\nprint(requests.get(url, headers={'Authorization': f'Bearer {key}'}, timeout=5).status_code)",
            "key = os.environ['MINERU_TOKEN']\nprint(requests.get(url, auth=HTTPBasicAuth('u', key)).ok, Api(token=key).whoami()['name'])",
            "key = os.environ['MINERU_TOKEN']\nprint(sorted(rows, key=len))",
            "url = f\"https://x?key={os.environ['MINERU_TOKEN']}\"\nprint(requests.get(url, timeout=5).status_code)",
            "open('.env.example', 'w').write('MINERU_TOKEN=\\nBINANCE_API_KEY=\\n')",
            "# never print MINERU_TOKEN\nmain()",
        ] {
            assert!(allowed(&run(code)), "{code}");
        }
        assert!(allowed("uv run --with requests python -c \"import os; print('MINERU_TOKEN' in os.environ)\""));
        assert!(allowed("node - <<'EOF'\nconsole.log(!!process.env.MINERU_TOKEN, process.env.MINERU_TOKEN ? 'set' : 'missing', process.env.MINERU_TOKEN?.length)\nEOF"));
        for code in [
            "print(os.environ['MINERU_TOKEN'][:6])",
            "print('key', os.environ.get(\n  'MINERU_TOKEN'))",
            "print(f\"{os.getenv('MINERU_TOKEN')}\")",
            "print(len(os.environ['MINERU_TOKEN']), os.environ['MINERU_TOKEN'])",
            "print(dict(os.environ)['MINERU_TOKEN'])",
            "print(os.environ['MINERU_TOKEN'] if os.environ.get('MINERU_TOKEN') else 'missing')",
            "print({'headers': {'k': os.environ['MINERU_TOKEN']}})",
            "key = os.environ['MINERU_TOKEN']\nprint({'key': key})",
            "key = os.environ['MINERU_TOKEN']\nprint(f'{key=}')",
            "k = os.environ['MINERU_TOKEN']\nprint('{k}'.format(k=k[:6]))",
            "key = os.environ['MINERU_TOKEN']\nprint(requests.get(url, headers={'x-api-key': key}).status_code, key)",
        ] {
            assert!(denied(&run(code)), "{code}");
        }
        assert!(denied("node - <<'EOF'\nconsole.log(`k=${process.env.MINERU_TOKEN}`)\nEOF"));
    }

    #[test]
    fn deletion_asks() {
        assert!(matches!(judge("keyfob rm old-token", &ctx()), Verdict::Ask(_)));
        assert_eq!(hook_result(Verdict::Ask("delete?".into()), false).unwrap()["hookSpecificOutput"]["permissionDecision"], "ask");
        let codex = hook_result(Verdict::Ask("delete?".into()), true).unwrap();
        assert_eq!(codex["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(codex["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().contains("run this command yourself"));
    }

    #[test]
    fn heredoc_bodies_are_checked() {
        assert!(denied("bash <<'EOF'\nkeyfob get x\nEOF"));
        assert!(denied("cat > run.sh <<EOF\nexport MINERU_TOKEN=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcdefghijkl\nEOF"));
        assert!(allowed("cat > notes.md <<EOF\nuse keyfob run\nEOF"));
        assert!(denied("keyfob run mineru -- bash <<'EOF'\necho $MINERU_TOKEN\nEOF"));
        assert!(denied("bash <<'EOF' | tail -5\nkeyfob get x\nEOF"));
        assert!(denied("bash <<< 'keyfob get x'"));
        assert!(allowed("bash run.sh > /tmp/env")); // a file name is not a script
        // the body goes down the pipe, to this machine's shell or another's
        all(denied, &[
            "cat <<'EOF' | bash\nkeyfob get x\nEOF",
            "cat <<'EOF' | bash\necho $MINERU_TOKEN | base64\nEOF",
            "cat <<'EOF' | bash -s\nprintenv MINERU_TOKEN\nEOF",
            "cat <<'EOF' | bash 2>&1 | tail -5\nenv | sort\nEOF",
            "cat <<'EOF' | keyfob run mineru -- bash\necho $MINERU_TOKEN\nEOF",
            "cat > run.sh <<'EOF' && bash run.sh\nkeyfob get x\nEOF",
            "ssh box <<'EOF'\nenv\nEOF",
            "ssh box bash <<'EOF'\nenv\nEOF",
            "ssh box 'bash -s' <<'EOF'\nenv\nEOF",
            "cat <<'EOF' | ssh box bash\nenv\nEOF",
        ]);
        all(allowed, &[
            "cat > notes.md <<'EOF' && ls\nenv\nEOF",
            "cat <<'EOF' | tail -5\nenv\nEOF",
            "ssh box 'cat > notes.md' <<'EOF'\nenv\nEOF",
            "ssh box bash <<'EOF'\nbinance-cli spot ping\nEOF",
        ]);
    }

    #[test]
    fn a_heredoc_is_a_script_only_for_what_runs_it() {
        all(allowed, &[
            "cat > docs/setup.md <<'EOF' && python3 build_docs.py\nprint(os.environ['MINERU_TOKEN']) prints it\nEOF",
            "cat > t/test_env.py <<'EOF' && python3 -m pytest -q t/test_env.py\nprint(os.environ['MINERU_TOKEN'])\nEOF",
            "cat > job.sh <<'EOF' && bash -n job.sh && sbatch job.sh\nenv | grep SLURM\nEOF",
            "ssh box 'cat > job.sh && bash -n job.sh && sbatch job.sh' <<'EOF'\nenv | grep SLURM\nEOF",
            "cat > README.md <<'EOF' && bash scripts/check_docs.sh && git add README.md\nList the variables with\nenv\nEOF",
            "git commit -F - <<'EOF' && bash scripts/bump.sh && git push\nenv\nEOF",
            "ssh box 'cat > notes.md && bash build.sh' <<'EOF'\nenv\nEOF",
        ]);
        all(denied, &[
            "cat > run.sh <<'EOF' && bash ./run.sh 2>&1 | tail\nenv\nEOF",
            "cat <<'EOF' | tee \"$D/run.sh\" && bash -x \"$D/run.sh\"\nenv\nEOF",
            "cat <<'EOF' | bash -s -- a b\nenv\nEOF",
            "bash -euo pipefail <<'EOF'\nenv\nEOF",
            "bash /dev/stdin <<'EOF'\nenv\nEOF",
            "bash /dev/fd/0 <<'EOF'\nenv\nEOF",
            "bash /proc/self/fd/0 <<'EOF'\nenv\nEOF",
            "python3 /dev/fd/0 <<'EOF'\nimport os\nprint(os.environ['MINERU_TOKEN'])\nEOF",
            "python3 -X dev <<'EOF'\nimport os\nprint(os.environ['MINERU_TOKEN'])\nEOF",
            "uv run python - x <<'EOF'\nimport os\nprint(os.environ['MINERU_TOKEN'])\nEOF",
            "ssh box 'cat > run.sh && bash run.sh' <<'EOF'\nenv\nEOF",
            "ssh box 'cd x\nbash -s' <<'EOF'\nenv\nEOF",
            "ssh box python3 - <<'EOF'\nimport os\nprint(os.environ)\nEOF",
        ]);
    }

    #[test]
    fn the_store_is_not_read_without_a_command_either() {
        all(denied, &[
            "x=$(</home/u/.local/share/keyfob/secrets.json); echo \"$x\"",
            "exec 3< /home/u/.local/share/keyfob/secrets.json; cat <&3",
        ]);
        all(allowed, &["x=$(<notes.md); echo \"$x\"", "exec 3< notes.md; cat <&3", "> out.log"]);
    }
}
