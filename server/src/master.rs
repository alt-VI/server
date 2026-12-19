//! The heartbeat to the public masterlist: with `sv_master 1` in server.cfg the server tells the masterlist,
//! about once a minute, that it is up (name, port, players, max players, version, whether it has a password), so the launcher's
//! Public tab lists it. Off by default, so a private server is never listed by accident.
//!
//! Only those six fields are sent: no user name, path, address or e-mail. The masterlist sees the IP the
//! request comes from, as any server would.
//!
//! Std only: Windows' own curl.exe posts the JSON, as the CLI's updater does, on a thread of its own so the
//! server's tick never waits for the network.

use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crate::http::esc;

pub const DEFAULT_URL: &str = "https://masterlist.vimp.app/heartbeat";
/// Between heartbeats, unless the masterlist's ttl asks for sooner.
pub const INTERVAL: Duration = Duration::from_secs(60);
const MIN_INTERVAL: Duration = Duration::from_secs(15);
/// Longest name sent; the masterlist would cut it anyway.
pub const MAX_NAME: usize = 64;

/// What one heartbeat says.
#[derive(Debug, Clone, PartialEq)]
pub struct Heartbeat {
    pub name: String,
    pub port: u16,
    pub players: usize,
    pub max_players: usize,
    pub version: String,
    /// The server asks for a password (sv_password / --password).
    pub locked: bool,
}

/// The masterlist's answer: `{"ok":true,"verified":bool,"ttl":120}`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reply {
    pub ok: bool,
    pub verified: bool,
    /// Seconds the masterlist keeps the entry without another heartbeat.
    pub ttl: Option<u64>,
}

/// The name as the list shows it: FiveM colour codes (`^0`..`^9`) and control characters out, runs of
/// spaces as one, at most `MAX_NAME` characters; "VI:MP" if nothing is left.
pub fn clean_name(name: &str) -> String {
    let mut out = String::new();
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '^' && chars.peek().is_some_and(|d| d.is_ascii_digit()) {
            chars.next();
            continue;
        }
        let c = if c.is_control() || c.is_whitespace() { ' ' } else { c };
        if c == ' ' && (out.is_empty() || out.ends_with(' ')) {
            continue;
        }
        out.push(c);
    }
    let out: String = out.trim_end().chars().take(MAX_NAME).collect();
    let out = out.trim_end().to_string();
    if out.is_empty() {
        "VI:MP".to_string()
    } else {
        out
    }
}

impl Heartbeat {
    /// The POST body. The name is cleaned; players never above max_players.
    pub fn json(&self) -> String {
        format!(
            "{{\"name\":{},\"port\":{},\"players\":{},\"max_players\":{},\"version\":{},\"locked\":{}}}",
            esc(&clean_name(&self.name)),
            self.port,
            self.players.min(self.max_players),
            self.max_players,
            esc(self.version.trim()),
            self.locked
        )
    }
}

/// The text right after `"key":` in a flat JSON object, up to the next `,` or `}`.
fn field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\"");
    let at = json.find(&pat)? + pat.len();
    let rest = json[at..].trim_start().strip_prefix(':')?.trim_start();
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    Some(rest[..end].trim())
}

/// Reads the masterlist's answer; an error when it is not the expected JSON.
pub fn parse_reply(body: &str) -> Result<Reply, String> {
    let body = body.trim();
    if !body.starts_with('{') {
        return Err(format!("unexpected answer: {}", short(body)));
    }
    let ok = match field(body, "ok") {
        Some("true") => true,
        Some("false") => false,
        _ => return Err(format!("unexpected answer: {}", short(body))),
    };
    Ok(Reply { ok, verified: field(body, "verified") == Some("true"), ttl: field(body, "ttl").and_then(|t| t.parse().ok()) })
}

/// At most 80 characters, on one line, for the log.
fn short(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let s = s.trim();
    if s.chars().count() > 80 {
        format!("{}...", s.chars().take(80).collect::<String>())
    } else {
        s.to_string()
    }
}

/// Splits curl's output, the body then a last line with the HTTP status (`-w "\n%{http_code}"`).
pub fn split_status(out: &str) -> (&str, u16) {
    match out.rsplit_once('\n') {
        Some((body, code)) => (body, code.trim().parse().unwrap_or(0)),
        None => ("", out.trim().parse().unwrap_or(0)),
    }
}

/// One heartbeat's outcome, as a short log line.
pub fn describe(r: &Result<Reply, String>) -> String {
    match r {
        Ok(Reply { ok: true, verified: true, .. }) => "listed (verified)".to_string(),
        Ok(Reply { ok: true, verified: false, .. }) => "listed (not verified)".to_string(),
        Ok(Reply { ok: false, .. }) => "refused by the masterlist".to_string(),
        Err(e) => format!("heartbeat failed: {e}"),
    }
}

/// Only http(s) URLs.
pub fn valid_url(url: &str) -> bool {
    let u = url.trim().to_ascii_lowercase();
    (u.starts_with("https://") || u.starts_with("http://")) && !u.contains(char::is_whitespace) && u.len() > 8
}

pub(crate) fn curl() -> Command {
    // System32's own, not one that happens to be first in PATH.
    let path = std::env::var_os("SystemRoot")
        .map(|r| std::path::PathBuf::from(r).join("System32").join("curl.exe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| "curl".into());
    let mut c = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// Posts one heartbeat and waits for the answer (15 s at most). Blocking: run it off the tick.
pub fn post(url: &str, hb: &Heartbeat) -> Result<Reply, String> {
    use std::io::Write;
    let mut child = curl()
        .args(["-sS", "--proto", "=https,http", "--max-time", "15", "-X", "POST"])
        .args(["-H", "Content-Type: application/json", "--data-binary", "@-", "-w", "\n%{http_code}", "-A"])
        .arg(format!("VI-MP-server/{}", hb.version.trim()))
        .arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run curl.exe ({e})"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(hb.json().as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| format!("curl.exe: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(short(err.trim().trim_start_matches("curl: ")));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (body, code) = split_status(&text);
    if !(200..300).contains(&code) {
        return Err(format!("HTTP {code} {}", short(body)).trim_end().to_string());
    }
    parse_reply(body)
}

/// The heartbeat's clock, polled from the server's loop: sends one at start and then every `INTERVAL`
/// (sooner when the masterlist's ttl is short), never two at once, and logs only when the outcome changes.
pub struct Master {
    url: String,
    next: Instant,
    pending: Option<Receiver<Result<Reply, String>>>,
    last: Option<String>,
}

impl Master {
    pub fn new(url: &str, now: Instant) -> Master {
        Master { url: url.trim().to_string(), next: now, pending: None, last: None }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Call every loop. `make` gives the current heartbeat when one is due. Returns a line for the log
    /// when the outcome differs from the last one (the first always does).
    pub fn poll(&mut self, now: Instant, make: impl FnOnce() -> Heartbeat) -> Option<String> {
        if let Some(rx) = &self.pending {
            let r = match rx.try_recv() {
                Ok(r) => r,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => Err("the heartbeat thread stopped".to_string()),
            };
            self.pending = None;
            return self.done(now, r);
        }
        if now < self.next {
            return None;
        }
        let (tx, rx) = channel();
        let (url, hb) = (self.url.clone(), make());
        let spawned = std::thread::Builder::new().name("masterlist".into()).spawn(move || {
            let _ = tx.send(post(&url, &hb));
        });
        match spawned {
            Ok(_) => {
                self.pending = Some(rx);
                None
            }
            Err(e) => self.done(now, Err(format!("cannot start a thread: {e}"))),
        }
    }

    /// Takes one outcome: plans the next heartbeat, and the log line if it changed.
    pub fn done(&mut self, now: Instant, r: Result<Reply, String>) -> Option<String> {
        let wait = match &r {
            // Half the ttl, so one lost heartbeat does not drop the server from the list.
            Ok(Reply { ttl: Some(t), .. }) => INTERVAL.min(Duration::from_secs(t / 2)).max(MIN_INTERVAL),
            _ => INTERVAL,
        };
        self.next = now + wait;
        let line = describe(&r);
        if self.last.as_deref() == Some(line.as_str()) {
            return None;
        }
        self.last = Some(line.clone());
        Some(format!("masterlist: {line}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hb(name: &str) -> Heartbeat {
        Heartbeat { name: name.into(), port: 30120, players: 3, max_players: 32, version: "0.2.5-beta.4".into(), locked: false }
    }

    #[test]
    fn body_has_the_six_fields_only() {
        assert_eq!(
            hb("My server").json(),
            r#"{"name":"My server","port":30120,"players":3,"max_players":32,"version":"0.2.5-beta.4","locked":false}"#
        );
    }

    #[test]
    fn body_says_locked() {
        let mut h = hb("x");
        h.locked = true;
        assert!(h.json().ends_with(r#","locked":true}"#));
    }

    #[test]
    fn body_escapes_the_name() {
        let j = hb("a \"quoted\" \\ name").json();
        assert!(j.contains(r#""name":"a \"quoted\" \\ name""#), "{j}");
    }

    #[test]
    fn players_never_above_max() {
        let mut h = hb("x");
        h.players = 40;
        assert!(h.json().contains(r#""players":32,"#));
    }

    #[test]
    fn name_is_cleaned() {
        assert_eq!(clean_name("^1Red ^7White"), "Red White");
        assert_eq!(clean_name("  tabs\tand\nlines\r\n  "), "tabs and lines");
        assert_eq!(clean_name("^1^2^3"), "VI:MP");
        assert_eq!(clean_name(""), "VI:MP");
        assert_eq!(clean_name("100^ fun"), "100^ fun");
        let long = "é".repeat(100);
        assert_eq!(clean_name(&long).chars().count(), MAX_NAME);
    }

    #[test]
    fn reply_is_read() {
        assert_eq!(
            parse_reply(r#"{"ok":true,"verified":false,"ttl":120}"#),
            Ok(Reply { ok: true, verified: false, ttl: Some(120) })
        );
        assert_eq!(
            parse_reply("{ \"ttl\" : 90 , \"verified\": true, \"ok\" :true }\n"),
            Ok(Reply { ok: true, verified: true, ttl: Some(90) })
        );
        assert_eq!(parse_reply(r#"{"ok":false}"#), Ok(Reply { ok: false, verified: false, ttl: None }));
        assert!(parse_reply("<html>bad gateway</html>").is_err());
        assert!(parse_reply(r#"{"verified":true}"#).is_err());
    }

    #[test]
    fn status_is_split_off() {
        assert_eq!(split_status("{\"ok\":true}\n200"), ("{\"ok\":true}", 200));
        assert_eq!(split_status("\n502"), ("", 502));
        assert_eq!(split_status("000"), ("", 0));
    }

    #[test]
    fn urls() {
        assert!(valid_url(DEFAULT_URL));
        assert!(valid_url("http://127.0.0.1:8787/heartbeat"));
        assert!(!valid_url("file:///c:/x"));
        assert!(!valid_url("masterlist.vimp.app"));
        assert!(!valid_url("https://a b"));
    }

    #[test]
    fn logs_only_changes_and_follows_the_ttl() {
        let t0 = Instant::now();
        let mut m = Master::new(DEFAULT_URL, t0);
        let ok = || Ok(Reply { ok: true, verified: true, ttl: Some(120) });
        assert_eq!(m.done(t0, ok()), Some("masterlist: listed (verified)".into()));
        assert_eq!(m.next, t0 + INTERVAL);
        assert_eq!(m.done(t0, ok()), None);
        assert_eq!(m.done(t0, Err("timeout".into())), Some("masterlist: heartbeat failed: timeout".into()));
        assert_eq!(m.done(t0, Err("timeout".into())), None);
        assert_eq!(m.done(t0, ok()), Some("masterlist: listed (verified)".into()));
        m.done(t0, Ok(Reply { ok: true, verified: true, ttl: Some(40) }));
        assert_eq!(m.next, t0 + Duration::from_secs(20));
        m.done(t0, Ok(Reply { ok: true, verified: true, ttl: Some(4) }));
        assert_eq!(m.next, t0 + MIN_INTERVAL);
    }

    #[test]
    fn nothing_is_sent_before_it_is_due() {
        let t0 = Instant::now();
        let mut m = Master::new(DEFAULT_URL, t0);
        m.done(t0, Ok(Reply { ok: true, verified: false, ttl: None }));
        let mut called = false;
        assert_eq!(m.poll(t0 + Duration::from_secs(1), || { called = true; hb("x") }), None);
        assert!(!called);
    }
}
