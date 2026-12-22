//! The binary end to end, on the file store in a scratch home. `KEYFOB_TEST_KEYCHAIN=1` also runs the
//! macOS Keychain round trip (it stores, reads and deletes one item named keyfob-selftest-<pid>).

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let e = Env { dir: tempfile::tempdir().unwrap() };
        std::fs::create_dir_all(e.home().join(".claude")).unwrap();
        e
    }
    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }
    fn decl(&self, body: &str) -> PathBuf {
        let p = self.dir.path().join("decl/keyfob.json");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        p
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_keyfob"));
        c.args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("HOME", self.home())
            .env("KEYFOB_BACKEND", "file")
            .env("KEYFOB_NO_PLUGINS", "1")
            .env("KEYFOB_DECLARATIONS", self.dir.path().join("decl"));
        c
    }
    fn run(&self, args: &[&str], stdin: Option<&str>) -> Output {
        let mut c = self.cmd(args);
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        // a child that refuses its arguments can exit before reading stdin; the write then meets a
        // closed pipe (flaky on the ubuntu-24.04-arm runner), and the exit status is what the test checks
        if let Err(err) = child.stdin.take().unwrap().write_all(stdin.unwrap_or("").as_bytes()) {
            assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe, "{err}");
        }
        child.wait_with_output().unwrap()
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

const DECL: &str = r#"{
  "name": "demo-plugin",
  "secrets": { "demo-key": { "description": "a demo key", "obtain": "https://example.com/keys" } },
  "groups": {
    "demo": { "env": { "DEMO_KEY": "demo-key", "DEMO_SECRET": "demo-secret" }, "require_for": ["(^|\\s)demo-cli\\b"] }
  }
}"#;

#[test]
fn store_read_run_delete() {
    let e = Env::new();
    let o = e.run(&["add", "demo-key", "--stdin"], Some("value-123456789\n"));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!out(&o).contains("value-123456789"));

    // the file store is private
    let data = e.home().join(".local/share/keyfob");
    assert_eq!(mode(&data), 0o700);
    assert_eq!(mode(&data.join("secrets.json")), 0o600);
    assert_eq!(mode(&e.home().join(".config/keyfob/index.json")), 0o600);

    // ls never shows a value
    let ls = e.run(&["ls", "--json"], None);
    assert!(out(&ls).contains("demo-key") && !out(&ls).contains("value-123456789"));

    assert_eq!(out(&e.run(&["get", "demo-key"], None)), "value-123456789");

    // run hands it to one command, under its declared or default variable
    let ok = e.run(&["run", "demo-key", "--", "sh", "-c", "test \"$DEMO_KEY\" = value-123456789"], None);
    assert!(ok.status.success());
    let renamed = e.run(&["run", "demo-key=OTHER", "--", "sh", "-c", "test \"$OTHER\" = value-123456789"], None);
    assert!(renamed.status.success());

    // a missing secret stops the run before the command starts
    let miss = e.run(&["run", "nope", "--", "sh", "-c", "echo ran"], None);
    assert_eq!(miss.status.code(), Some(3));
    assert!(!out(&miss).contains("ran"));

    assert!(e.run(&["rename", "demo-key", "demo-key2"], None).status.success());
    assert_eq!(out(&e.run(&["get", "demo-key2"], None)), "value-123456789");
    assert!(e.run(&["rm", "demo-key2", "--yes"], None).status.success());
    assert_eq!(e.run(&["get", "demo-key2"], None).status.code(), Some(1));
}

#[test]
fn bad_input_is_refused() {
    let e = Env::new();
    assert!(!e.run(&["add", "Bad Name", "--stdin"], Some("x")).status.success());
    assert!(!e.run(&["add", "ok", "--stdin"], Some("   \n")).status.success());
    assert!(!e.run(&["add", "ok", "--stdin"], Some("two\nlines")).status.success());
    // no terminal and no --stdin: refuses instead of hanging
    assert!(!e.run(&["add", "ok"], None).status.success());
}

#[test]
fn groups_from_declarations() {
    let e = Env::new();
    e.decl(DECL);
    let c = e.run(&["check", "--json"], None);
    assert_eq!(c.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_str(&out(&c)).unwrap();
    assert_eq!(v["groups"]["demo"]["complete"], false);
    e.run(&["add", "demo-key", "--stdin"], Some("aaaaaaaaaa"));
    e.run(&["add", "demo-secret", "--stdin"], Some("bbbbbbbbbb"));
    let c = e.run(&["check", "--json"], None);
    assert!(c.status.success());
    let ok = e.run(&["run", "demo", "--", "sh", "-c", "test \"$DEMO_KEY$DEMO_SECRET\" = aaaaaaaaaabbbbbbbbbb && test \"$KEYFOB_ACTIVE\" = demo"], None);
    assert!(ok.status.success());
    assert!(out(&e.run(&["which", "DEMO_SECRET"], None)).contains("group demo, secret demo-secret"));
}

#[test]
fn capture_stores_and_scrubs() {
    let e = Env::new();
    e.decl(DECL);
    let msg = "here is my key\nkeyfob: demo-key k-1234567890abc DEMO_KEY\nand a github one ghp_abcdefghijklmnopqrstuvwxyz0123456789AB thanks";
    let o = e.run(&["capture"], Some(msg));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    let text = v["text"].as_str().unwrap();
    assert!(!text.contains("k-1234567890abc") && !text.contains("ghp_abcdef"));
    assert!(text.contains("keyfob: demo-key [stored in keyfob]") && text.contains("[keyfob:pasted-1]"));
    assert_eq!(v["stored"][0]["name"], "demo-key");
    assert_eq!(v["pending"][0]["name"], "pasted-1");
    assert_eq!(out(&e.run(&["get", "demo-key"], None)), "k-1234567890abc");
    // scrub replaces any stored value in a later output
    let s = e.run(&["scrub"], Some("log: token=k-1234567890abc ok"));
    assert_eq!(out(&s), "log: token=[keyfob:demo-key] ok");
}

#[test]
fn scrub_covers_the_stored_form() {
    let e = Env::new();
    e.run(&["add", "demo-key", "--stdin"], Some("value-123456789"));
    let file = std::fs::read_to_string(e.home().join(".local/share/keyfob/secrets.json")).unwrap();
    assert!(file.contains("b64:dmFsdWUtMTIzNDU2Nzg5"));
    let s = out(&e.run(&["scrub"], Some(&file)));
    assert!(s.contains("[keyfob:demo-key]") && !s.contains("dmFsdWUtMTIzNDU2Nzg5"), "{s}");
}

#[test]
fn scrub_covers_url_json_and_base64_forms() {
    use base64::{engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}, Engine};
    let e = Env::new();
    let value = "kfDEMO+abc/123=\"q\\z'9 é?>";
    let long = "kf-long_".repeat(20);
    e.run(&["add", "demo-key", "--stdin"], Some(value));
    e.run(&["add", "long-key", "--stdin"], Some(&long));
    let scrub = |text: &str| out(&e.run(&["scrub"], Some(text)));
    assert_eq!(scrub("GET /v1?key=kfDEMO%2Babc%2F123%3D%22q%5Cz%279+%C3%A9%3F%3E&n=1"), "GET /v1?key=[keyfob:demo-key]&n=1");
    assert_eq!(scrub("GET /v1?key=kfDEMO%2babc/123%3d%22q%5cz'9%20%c3%a9%3f%3e&n=1"), "GET /v1?key=[keyfob:demo-key]&n=1");
    assert_eq!(scrub(&serde_json::json!({ "k": value }).to_string()), r#"{"k":"[keyfob:demo-key]"}"#);
    assert_eq!(scrub(r#"{"k": "kfDEMO+abc\/123=\"q\\z'9 \u00e9?\u003e"}"#), r#"{"k": "[keyfob:demo-key]"}"#);
    assert_eq!(scrub(r#"['kfDEMO+abc/123="q\\z\'9 é?>']"#), "['[keyfob:demo-key]']");
    for before in ["", "u:", "us:", "user:"] {
        for text in [STANDARD.encode(format!("{before}{value}")), URL_SAFE_NO_PAD.encode(format!("{before}{value}:end"))] {
            let s = scrub(&format!("Authorization: Basic {text}\n"));
            assert!(s.contains("[keyfob:demo-key]") && !s.contains(&text[8..20]), "{s}");
        }
    }
    // `base64` breaks its lines after 76 characters
    let lines = STANDARD.encode(&long).as_bytes().chunks(76).map(|l| std::str::from_utf8(l).unwrap()).collect::<Vec<_>>().join("\n");
    assert_eq!(scrub(&format!("a line\n{lines}\nthe end\n")), "a line\n[keyfob:long-key]\nthe end\n");
    for broken in ["\r\n", "\\n"] {
        assert_eq!(scrub(&lines.replace('\n', broken)), "[keyfob:long-key]");
    }
    // other text, encoded or not, stays as it is
    let plain = format!("/usr/lib/kf/long/x.so %2B \\\"q\\\" {}\n", STANDARD.encode("nothing of note in this one"));
    assert_eq!(scrub(&plain), plain);
    // a shell trace, shlex.join, HTML, CSV, JSON in JSON
    for text in [
        r#"kfDEMO+abc/123="q\z'\''9 é?>"#,
        r#"kfDEMO+abc/123="q\z'"'"'9 é?>"#,
        r#"kfDEMO+abc/123=\&quot;q\\z&#x27;9 é?&gt;"#,
        r#"kfDEMO&#43;abc&#x2F;123&#x3D;&#34;q\z&apos;9 é?&gt;"#,
        r#"kfDEMO+abc/123=""q\z'9 é?>"#,
        r#"kfDEMO+abc/123=\\\"q\\\\z'9 \\u00e9?>"#,
    ] {
        assert_eq!(scrub(&format!("k {text} end")), "k [keyfob:demo-key] end");
    }
}

#[test]
fn scrub_covers_parts_of_a_value_and_its_hex() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let e = Env::new();
    let hex = |s: &str| s.bytes().map(|b| format!("{b:02x}")).collect::<String>();
    let (key, signs, user) = ("Zk3Vt8Rw1Yp6Bn4Hq9Lc2Xj7Md5Fg0Ts", "kfDEMO+abc/123=Q9zXw7Lm", "demoUser4f7K");
    let (like, url) = ("sk-ant-api03-Zk3Vt8Rw1Yp6Bn4Hq9LcZZZZ", "https://hooks.example.com/Ab3dEf6hIj");
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJhIjoxMjM0NTY3ODl9.Rt5yUi8oP";
    for (name, value) in [("key", key), ("signs", signs), ("user", user), ("like", like), ("url", url), ("jwt", jwt), ("pw", "p\"a\\ss'w0rd&<kf>%7 Zq")] {
        assert!(e.run(&["add", name, "--stdin"], Some(value)).status.success());
    }
    let scrub = |text: &str| out(&e.run(&["scrub"], Some(text)));
    assert_eq!(scrub("200 http://127.0.0.1/?key=Zk3Vt8Rw1Yp6 cut"), "200 http://127.0.0.1/?key=[keyfob:like] cut");
    assert_eq!(scrub("set kfDEMO+a***"), "set [keyfob:signs]***");
    assert_eq!(scrub("/?key=kfDEMO%2Babc%2F12"), "/?key=[keyfob:signs]");
    assert_eq!(scrub("pw p\"a\\ss'w and p%22a%5Css%27w cut"), "pw [keyfob:pw] and [keyfob:pw] cut");
    assert_eq!(scrub(&format!("{}\n{}", &key[..20], &key[20..])), "[keyfob:like]\n[keyfob:key]");
    // two secrets that share a part are still told apart when they are whole
    assert_eq!(scrub(&format!("{key} {like}")), "[keyfob:key] [keyfob:like]");
    for shown in [hex(signs), hex(signs).to_uppercase(), hex(&signs[3..15])] {
        assert_eq!(scrub(&format!("h={shown}.")), "h=[keyfob:signs].");
    }
    // joined, then encoded: each keeps its own letters
    let both = STANDARD.encode(format!("{user}{signs}"));
    assert_eq!(scrub(&both), "[keyfob:user][keyfob:signs]");
    assert_eq!(scrub(&STANDARD.encode(&key[..12])), "[keyfob:like]");
    // what many other texts share with a value is none of it
    let plain = format!("https://hooks.example.com/ sk-ant-api03-... eyJhbGciOiJIUzI1NiJ9 {}\n", hex("nothing here"));
    assert_eq!(scrub(&plain), plain);
}

#[test]
fn run_puts_a_lost_index_entry_back_so_that_scrub_knows_the_value() {
    let e = Env::new();
    e.run(&["add", "demo-key", "--stdin"], Some("value-123456789"));
    std::fs::remove_file(e.home().join(".config/keyfob/index.json")).unwrap();
    let o = e.run(&["run", "demo-key", "--", "sh", "-c", "echo $DEMO_KEY"], None);
    assert_eq!(out(&o), "value-123456789\n");
    assert_eq!(out(&e.run(&["scrub"], Some(&out(&o)))), "[keyfob:demo-key]\n");
}

/// A made-up token in GitHub's format.
fn token(n: usize) -> String {
    format!("ghp_{:036}", n)
}

#[test]
fn a_damaged_file_is_never_replaced() {
    let e = Env::new();
    e.run(&["add", "alpha", "--stdin"], Some("value-123456789"));
    let secrets = e.home().join(".local/share/keyfob/secrets.json");
    let index = e.home().join(".config/keyfob/index.json");
    let read = || [&secrets, &index].map(|p| std::fs::read(p).unwrap());
    let good = read();
    for damaged in [&secrets, &index] {
        let whole = std::fs::read(damaged).unwrap();
        std::fs::write(damaged, &whole[..whole.len() - 20]).unwrap();
        let before = read();

        let o = e.run(&["add", "gamma", "--stdin"], Some("value-gamma-1"));
        assert_eq!(o.status.code(), Some(2), "{}", out(&o));
        assert!(String::from_utf8_lossy(&o.stderr).contains("damaged"));
        // output that cannot be checked is not passed on
        let s = e.run(&["scrub"], Some("value-123456789"));
        assert!(s.status.code() == Some(2) && out(&s).is_empty());
        // a pasted token is not stored, and still does not get through
        let c = e.run(&["capture"], Some(&format!("keyfob: beta {}\nand {}", token(1), token(2))));
        assert!(c.status.success() && !out(&c).contains("ghp_"), "{}", out(&c));
        assert!(out(&c).contains("\"stored\":[]") && out(&c).contains("\"pending\":[]"), "{}", out(&c));
        // the guard still answers
        let g = e.run(&["guard"], Some(r#"{"tool_name":"Bash","tool_input":{"command":"keyfob get x"}}"#));
        assert!(out(&g).contains("\"permissionDecision\":\"deny\""));

        assert!(read() == before, "a damaged file or its neighbour was changed");
        std::fs::write(&secrets, &good[0]).unwrap();
        std::fs::write(&index, &good[1]).unwrap();
    }
    assert_eq!(out(&e.run(&["get", "alpha"], None)), "value-123456789");
}

#[test]
fn parallel_writes_lose_nothing() {
    let e = Env::new();
    for round in 0..3 {
        let children: Vec<_> = (0..8)
            .map(|i| {
                let n = round * 8 + i;
                let name = format!("k-{n}");
                let args = if i < 5 { vec!["add", &name, "--stdin"] } else { vec!["capture"] };
                let mut child = e.cmd(&args).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
                child.stdin.take().unwrap().write_all(token(n).as_bytes()).unwrap();
                child
            })
            .collect();
        for mut c in children {
            assert!(c.wait().unwrap().success());
        }
    }
    let ls: serde_json::Value = serde_json::from_str(&out(&e.run(&["ls", "--json"], None))).unwrap();
    assert_eq!(ls["secrets"].as_array().unwrap().iter().filter(|s| s["stored"] == true).count(), 24);
    // every value is there: no two pasted tokens took the same name
    let names: Vec<String> = ls["secrets"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap().to_string()).collect();
    let values: std::collections::BTreeSet<String> = names.iter().map(|n| out(&e.run(&["get", n], None))).collect();
    assert_eq!(values, (0..24).map(token).collect());
}

#[test]
fn doctor_names_plaintext_without_values() {
    let e = Env::new();
    std::fs::create_dir_all(e.home()).unwrap();
    std::fs::write(e.home().join(".zshrc"), "export PATH=/x\nexport OPENAI_API_KEY=sk-abcdefghijklmnopqrstuvwxyz\n").unwrap();
    std::fs::write(e.home().join(".claude/settings.json"), r#"{"env":{"MINERU_TOKEN":"eyJabcdefghijklmnop"}}"#).unwrap();
    let o = e.run(&["doctor", "--json"], None);
    let s = out(&o);
    assert!(s.contains("OPENAI_API_KEY") && s.contains("MINERU_TOKEN"));
    assert!(!s.contains("sk-abcdefghij") && !s.contains("eyJabcdefghij"));
}

#[test]
fn guard_hook_speaks_claude_codes_json() {
    let e = Env::new();
    e.decl(DECL);
    let ask = |cmd: &str| -> String { out(&e.run(&["guard"], Some(&serde_json::json!({ "tool_name": "Bash", "tool_input": { "command": cmd } }).to_string()))) };
    assert!(ask("keyfob get demo-key").contains("\"permissionDecision\":\"deny\""));
    assert!(ask("keyfob rm demo-key").contains("\"permissionDecision\":\"ask\""));
    assert_eq!(ask("ls -la"), "");
    // the group is not complete yet: demo-cli is not forced under keyfob run
    assert_eq!(ask("demo-cli ping"), "");
    e.run(&["add", "demo-key", "--stdin"], Some("aaaaaaaaaa"));
    e.run(&["add", "demo-secret", "--stdin"], Some("bbbbbbbbbb"));
    assert!(ask("demo-cli ping").contains("keyfob run demo --"));
    assert_eq!(ask("keyfob run demo -- demo-cli ping"), "");
    assert!(ask("/opt/bin/demo-cli ping").contains("keyfob run demo --"));
    assert_eq!(ask("which demo-cli"), "");
    // anything else, or broken input, passes untouched
    assert_eq!(out(&e.run(&["guard"], Some(r#"{"tool_name":"Read","tool_input":{}}"#))), "");
    assert_eq!(out(&e.run(&["guard"], Some(r#"{"tool_name":"Read","tool_input":{"file_path":"/tmp/readme.md"}}"#))), "");
    let read_secret = serde_json::json!({
        "tool_name": "Read",
        "tool_input": { "file_path": e.home().join(".local/share/keyfob/secrets.json") }
    });
    assert!(out(&e.run(&["guard"], Some(&read_secret.to_string()))).contains("\"permissionDecision\":\"deny\""));
    assert_eq!(out(&e.run(&["guard"], Some("not json"))), "");
}

#[test]
fn on_every_host_an_inline_script_that_names_a_key_may_not_print() {
    let e = Env::new();
    e.decl(DECL);
    let ask = |host: &str, cmd: &str| -> String {
        let mut c = e.cmd(&["guard"]);
        c.env("KEYFOB_HOOK_HOST", host).stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = c.spawn().unwrap();
        child.stdin.take().unwrap().write_all(serde_json::json!({ "tool_name": "Bash", "tool_input": { "command": cmd } }).to_string().as_bytes()).unwrap();
        out(&child.wait_with_output().unwrap())
    };
    let shows = "keyfob run demo -- python3 -c \"import os,requests;r=requests.get('https://x',headers={'k':os.environ['DEMO_KEY']});print(r.request.headers)\"";
    let heredoc = "keyfob run demo -- python3 - <<'EOF'\nimport os, requests\nr = requests.get('https://x', headers={'k': os.environ['DEMO_KEY']})\nprint(r.status_code)\nEOF";
    // DEMO_KEY is declared but not stored, so Claude Code's output filter does not know its value either
    let by_name = "python3 -c \"import os\nfor k in ('DEMO_KEY','DEMO_SECRET'):\n    print(k, os.environ.get(k))\"";
    let a_part = "python3 -c \"import os\nfor k in ('DEMO_KEY','DEMO_SECRET'):\n    v = os.environ.get(k, ''); print(k, v[:6], len(v))\"";
    let list_loop = "for token in $GITHUB_TOKEN; do\necho \"$token\"\ndone";
    let read_loop = "while read -r token; do\necho \"$token\"\ndone < tokens.txt";
    for host in ["", "codex", "antigravity"] {
        for c in [shows, by_name, a_part, list_loop, read_loop] {
            assert!(ask(host, c).contains("\"deny\""), "{host}: {c}");
        }
        assert!(!ask(host, heredoc).contains("\"deny\""), "{host}");
    }
}

#[test]
fn guard_hook_speaks_antigravity_json() {
    let e = Env::new();
    e.decl(DECL);
    let check = |tool: &str, cmd: &str| -> serde_json::Value {
        let payload = serde_json::json!({
            "toolCall": {
                "name": tool,
                "args": {
                    "CommandLine": cmd
                }
            }
        });
        serde_json::from_str(&out(&e.run(&["guard"], Some(&payload.to_string())))).unwrap_or(serde_json::Value::Null)
    };
    let denied = check("run_command", "keyfob get demo-key");
    assert_eq!(denied["decision"], "deny");
    assert!(denied["reason"].as_str().unwrap().contains("keyfob get"));

    let asked = check("run_command", "keyfob rm demo-key");
    assert_eq!(asked["decision"], "ask");

    let allowed = check("run_command", "ls -la");
    assert_eq!(allowed["decision"], "allow");

    // non-run_command tool is allowed
    let other_tool = check("view_file", "keyfob get demo-key");
    assert_eq!(other_tool["decision"], "allow");

    // incomplete group allows
    assert_eq!(check("run_command", "demo-cli ping")["decision"], "allow");

    // complete group forces keyfob run
    e.run(&["add", "demo-key", "--stdin"], Some("aaaaaaaaaa"));
    e.run(&["add", "demo-secret", "--stdin"], Some("bbbbbbbbbb"));
    let group_denied = check("run_command", "demo-cli ping");
    assert_eq!(group_denied["decision"], "deny");
    assert!(group_denied["reason"].as_str().unwrap().contains("keyfob run demo --"));

    assert_eq!(check("run_command", "keyfob run demo -- demo-cli ping")["decision"], "allow");

    // read_file / view_file targeting the secret store are denied; normal files are allowed
    let read_secret = serde_json::json!({
        "toolCall": {
            "name": "read_file",
            "args": { "Path": e.home().join(".local/share/keyfob/secrets.json") }
        }
    });
    let read_denied: serde_json::Value = serde_json::from_str(&out(&e.run(&["guard"], Some(&read_secret.to_string())))).unwrap();
    assert_eq!(read_denied["decision"], "deny");

    let view_secret = serde_json::json!({
        "toolCall": {
            "name": "view_file",
            "args": { "AbsolutePath": e.home().join(".local/share/keyfob/secrets.json") }
        }
    });
    let view_denied: serde_json::Value = serde_json::from_str(&out(&e.run(&["guard"], Some(&view_secret.to_string())))).unwrap();
    assert_eq!(view_denied["decision"], "deny");

    let read_ok = serde_json::json!({
        "toolCall": {
            "name": "read_file",
            "args": { "Path": "/tmp/readme.md" }
        }
    });
    let read_allowed: serde_json::Value = serde_json::from_str(&out(&e.run(&["guard"], Some(&read_ok.to_string())))).unwrap();
    assert_eq!(read_allowed["decision"], "allow");
}

#[test]
fn doctor_follows_sourced_files_and_reads_mcp_config() {
    let e = Env::new();
    std::fs::create_dir_all(e.home().join(".config")).unwrap();
    std::fs::write(e.home().join(".bashrc"), "[ -f \"$HOME/.config/api-keys.env\" ] && . \"$HOME/.config/api-keys.env\"\n").unwrap();
    std::fs::write(e.home().join(".config/api-keys.env"), "export S2_API_KEY=abcdefghijklmnop\nexport OPENALEX_API_KEY=qrstuvwxyz123456\n").unwrap();
    std::fs::write(e.home().join(".claude.json"), r#"{"mcpServers":{"mineru":{"type":"http","url":"https://x","env":{"MINERU_API_TOKEN":"eyJabcdefghijklmnopqrstu"},"headers":{"Key":"eyJabcdefghijklmnopqrstu"}}}}"#).unwrap();
    let s = out(&e.run(&["doctor", "--json"], None));
    assert!(s.contains("S2_API_KEY") && s.contains("OPENALEX_API_KEY") && s.contains("api-keys.env"), "{s}");
    assert!(s.contains("mcpServers.mineru.env") && s.contains("MINERU_API_TOKEN") && s.contains("mcpServers.mineru.headers"), "{s}");
    assert!(!s.contains("abcdefghij") && !s.contains("eyJabcdef"));
}

#[test]
fn keychain_round_trip() {
    if !cfg!(target_os = "macos") || std::env::var("KEYFOB_TEST_KEYCHAIN").as_deref() != Ok("1") {
        return;
    }
    let e = Env::new();
    let name = format!("keyfob-selftest-{}", std::process::id());
    let kc = |args: &[&str], stdin: Option<&str>| {
        let mut c = e.cmd(args);
        // `security` finds the login Keychain through the real HOME; keyfob's own files stay in the scratch dir
        c.env("KEYFOB_BACKEND", "keychain")
            .env("HOME", std::env::var("HOME").unwrap())
            .env("KEYFOB_CONFIG_DIR", e.home().join(".config/keyfob"))
            .env("KEYFOB_DATA_DIR", e.home().join(".local/share/keyfob"));
        c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        child.stdin.take().unwrap().write_all(stdin.unwrap_or("").as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    };
    let value = "p@ss \"quoted\" 'and' spaces ✓ $HOME";
    let a = kc(&["add", &name, "--stdin"], Some(value));
    assert!(a.status.success(), "{}", String::from_utf8_lossy(&a.stderr));
    assert_eq!(out(&kc(&["get", &name], None)), value);
    assert!(kc(&["rm", &name, "--yes"], None).status.success());
    assert_eq!(kc(&["get", &name], None).status.code(), Some(1));
}

#[test]
fn declarations_of_a_folder_marketplace_come_from_its_source() {
    // installed_plugins.json points at a stale cached copy without keyfob.json; the marketplace is a local
    // folder that Claude Code loads in place, and the declaration lives in that source.
    let e = Env::new();
    let root = e.dir.path();
    let claude = root.join("claude");
    let market = root.join("market");
    let stale = root.join("cache/desk/0.1.0");
    std::fs::create_dir_all(market.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(market.join("plugins/desk")).unwrap();
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::create_dir_all(claude.join("plugins")).unwrap();
    std::fs::write(market.join(".claude-plugin/marketplace.json"), r#"{"name":"m","plugins":[{"name":"desk","source":"./plugins/desk"}]}"#).unwrap();
    std::fs::write(market.join("plugins/desk/keyfob.json"), r#"{"name":"desk","groups":{"g":{"env":{"G_KEY":"g-key"}}}}"#).unwrap();
    std::fs::write(claude.join("plugins/installed_plugins.json"), serde_json::json!({"version":2,"plugins":{"desk@m":[{"installPath": stale}]}}).to_string()).unwrap();
    std::fs::write(claude.join("plugins/known_marketplaces.json"), serde_json::json!({"m":{"source":{"source":"directory","path": market}}}).to_string()).unwrap();
    std::fs::write(claude.join("settings.json"), r#"{"enabledPlugins":{"desk@m":true}}"#).unwrap();
    let mut c = e.cmd(&["decls", "--json"]);
    c.env_remove("KEYFOB_NO_PLUGINS").env("CLAUDE_CONFIG_DIR", &claude);
    let o = c.output().unwrap();
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["groups"]["g"]["env"]["G_KEY"], "g-key", "{}", out(&o));
    // disabled: not read
    std::fs::write(claude.join("settings.json"), r#"{"enabledPlugins":{"desk@m":false}}"#).unwrap();
    let mut c = e.cmd(&["decls", "--json"]);
    c.env_remove("KEYFOB_NO_PLUGINS").env("CLAUDE_CONFIG_DIR", &claude);
    let v: serde_json::Value = serde_json::from_str(&out(&c.output().unwrap())).unwrap();
    assert!(v["groups"]["g"].is_null());
}

#[test]
fn declarations_are_read_from_the_codex_plugin_cache() {
    let e = Env::new();
    let codex = e.dir.path().join("codex");
    let plugin = codex.join("plugins/cache/local/literature/1.2.3");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("keyfob.json"),
        r#"{"name":"literature","groups":{"search":{"env":{"S2_API_KEY":"s2-key"}}}}"#,
    )
    .unwrap();
    let mut c = e.cmd(&["decls", "--json"]);
    c.env_remove("KEYFOB_NO_PLUGINS").env("CODEX_HOME", &codex);
    let o = c.output().unwrap();
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["groups"]["search"]["env"]["S2_API_KEY"], "s2-key", "{}", out(&o));
}

#[test]
fn declarations_are_read_from_antigravity_plugins() {
    let e = Env::new();
    let gemini = e.dir.path().join("gemini_config");
    let plugin = gemini.join("plugins/scholar");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("keyfob.json"),
        r#"{"name":"scholar","groups":{"papers":{"env":{"S2_API_KEY":"s2-key"}}}}"#,
    )
    .unwrap();
    let mut c = e.cmd(&["decls", "--json"]);
    c.env_remove("KEYFOB_NO_PLUGINS").env("GEMINI_CONFIG_DIR", &gemini);
    let o = c.output().unwrap();
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["groups"]["papers"]["env"]["S2_API_KEY"], "s2-key", "{}", out(&o));
}

#[test]
fn doctor_reads_antigravity_mcp_config() {
    let e = Env::new();
    let gemini = e.dir.path().join("gemini_config");
    std::fs::create_dir_all(&gemini).unwrap();
    std::fs::write(
        gemini.join("mcp_config.json"),
        r#"{"mcpServers":{"analytics":{"command":"node","env":{"ANALYTICS_API_KEY":"abcdef1234567890"}}}}"#,
    )
    .unwrap();
    let mut c = e.cmd(&["doctor", "--json"]);
    c.env("GEMINI_CONFIG_DIR", &gemini);
    let s = out(&c.output().unwrap());
    assert!(s.contains("mcpServers.analytics.env") && s.contains("ANALYTICS_API_KEY"), "{s}");
    assert!(!s.contains("abcdef1234567890"));
}

const OPTIONAL_DECL: &str = r#"{
  "name": "litrev",
  "groups": {
    "lit": { "env": { "OPENALEX_API_KEY": "openalex-key", "S2_API_KEY": "s2-key", "MUST": "must-key" },
             "optional": ["OPENALEX_API_KEY", "S2_API_KEY"] },
    "odd": { "env": { "A": "a-key" }, "optional": ["NOT_A_VAR"] }
  }
}"#;

fn check_json(e: &Env) -> serde_json::Value {
    serde_json::from_str(&out(&e.run(&["check", "--json"], None))).unwrap()
}

#[test]
fn optional_group_members() {
    let e = Env::new();
    e.decl(OPTIONAL_DECL);
    // only a required member decides completeness and whether run starts
    let v = check_json(&e);
    assert_eq!(v["groups"]["lit"]["complete"], false);
    assert_eq!(v["groups"]["lit"]["missing"], serde_json::json!(["must-key"]));
    assert_eq!(v["groups"]["lit"]["optional_missing"], serde_json::json!(["openalex-key", "s2-key"]));
    let miss = e.run(&["run", "lit", "--", "sh", "-c", "echo ran"], None);
    assert_eq!(miss.status.code(), Some(3));
    let err = String::from_utf8_lossy(&miss.stderr).into_owned();
    assert!(err.contains("must-key") && !err.contains("s2-key"), "{err}");
    e.run(&["add", "must-key", "--stdin"], Some("mmmmmmmm"));
    e.run(&["add", "openalex-key", "--stdin"], Some("oooooooo"));
    let v = check_json(&e);
    assert_eq!(v["groups"]["lit"]["complete"], true);
    assert_eq!(v["groups"]["lit"]["optional_missing"], serde_json::json!(["s2-key"]));
    // a stored optional member is passed, a missing one is simply absent
    let ok = e.run(&["run", "lit", "--", "sh", "-c", "test \"$MUST\" = mmmmmmmm && test \"$OPENALEX_API_KEY\" = oooooooo && test -z \"${S2_API_KEY+x}\""], None);
    assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
    // an optional name that is not one of the group's variables is a problem line
    assert!(v["problems"].to_string().contains("NOT_A_VAR"), "{}", v["problems"]);
}

#[test]
fn request_records_a_wanted_secret_without_a_value() {
    let e = Env::new();
    let o = e.run(&["request", "openreview-password", "--env", "OPENREVIEW_PASSWORD", "--reason", "log in to OpenReview",
                    "--obtain", "https://openreview.net", "--json"], None);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["name"], "openreview-password");
    assert_eq!(v["env"], "OPENREVIEW_PASSWORD");
    assert_eq!(v["stored"], false);
    assert_eq!(v["declared_by"], "requested");
    let file = e.home().join(".config/keyfob/declarations.d/requested.json");
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(file.parent().unwrap()), 0o700);
    // a second request merges; the first stays
    assert!(e.run(&["request", "s2-key", "--reason", "search"], None).status.success());
    let f: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(f["secrets"]["openreview-password"]["description"], "log in to OpenReview");
    assert_eq!(f["secrets"]["s2-key"]["env"], "S2_KEY");
    // ls shows what is wanted and why
    let ls: serde_json::Value = serde_json::from_str(&out(&e.run(&["ls", "--json"], None))).unwrap();
    let row = ls["secrets"].as_array().unwrap().iter().find(|s| s["name"] == "openreview-password").unwrap().clone();
    assert_eq!(row["stored"], false);
    assert_eq!(row["declared_by"], "requested");
    assert_eq!(row["obtain"], "https://openreview.net");
    // asking again replaces the reason
    assert!(e.run(&["request", "s2-key", "--reason", "search again"], None).status.success());
    let f: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(f["secrets"]["s2-key"]["description"], "search again");
    // a name a plugin already declares is not written again
    e.decl(DECL);
    let o = e.run(&["request", "demo-key", "--reason", "x", "--json"], None);
    assert!(o.status.success());
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["declared_by"], "demo-plugin");
    let f: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert!(f["secrets"]["demo-key"].is_null());
    // bad input is refused
    assert!(!e.run(&["request", "Bad Name", "--reason", "x"], None).status.success());
    assert!(!e.run(&["request", "ok-name", "--env", "1BAD", "--reason", "x"], None).status.success());
    assert!(!e.run(&["request", "ok-name"], None).status.success());
    assert!(!e.run(&["request", "ok-name", "--reason", "  "], None).status.success());
}
