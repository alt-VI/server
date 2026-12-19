use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const HOST_JS: &str = concat!(include_str!("js_api.js"), "\n", include_str!("js_host.js"));

pub const MIN_NODE: u32 = 18;

pub const MIN_DOTNET: u32 = 10;

const CALL: u8 = 1;
const REPLY: u8 = 2;
const FAIL: u8 = 3;
/// The largest frame taken from Node or .NET (64 MiB). A length past it is not a frame: a resource that writes to
/// the host's stdout itself would otherwise have the server allocate up to 4 GiB; the host is then taken as gone.
const MAX_FRAME: usize = 64 << 20;

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub kind: u8,
    pub id: u32,
    pub fields: Vec<Vec<u8>>,
}

impl Frame {
    pub fn encode(&self) -> Vec<u8> {
        let body: usize = 6 + self.fields.iter().map(|f| 4 + f.len()).sum::<usize>();
        let mut out = Vec::with_capacity(4 + body);
        out.extend_from_slice(&(body as u32).to_le_bytes());
        out.push(self.kind);
        out.extend_from_slice(&self.id.to_le_bytes());
        out.push(self.fields.len() as u8);
        for f in &self.fields {
            out.extend_from_slice(&(f.len() as u32).to_le_bytes());
            out.extend_from_slice(f);
        }
        out
    }

    pub fn decode(b: &[u8]) -> Option<Frame> {
        let kind = *b.first()?;
        let id = u32::from_le_bytes(b.get(1..5)?.try_into().ok()?);
        let n = *b.get(5)? as usize;
        let mut fields = Vec::with_capacity(n);
        let mut at = 6;
        for _ in 0..n {
            let len = u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize;
            fields.push(b.get(at + 4..at + 4 + len)?.to_vec());
            at += 4 + len;
        }
        Some(Frame { kind, id, fields })
    }
}

enum Msg {
    Frame(Frame),
    Gone,
}

struct Proc {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Msg>,
    next_id: u32,
    stash: HashMap<u32, Frame>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct State {
    proc: Option<Proc>,
    gone: Option<String>,
    told: bool,
    lines: Option<Receiver<String>>,
}

pub type Serve<'a> = dyn FnMut(&str, &str, &[u8], &[u8], &[u8]) -> Result<Vec<u8>, String> + 'a;

pub struct Bridge {
    s: Mutex<State>,
    label: &'static str,
}

static HOST_FILES: AtomicU64 = AtomicU64::new(0);

impl Bridge {
    pub fn node() -> Bridge {
        Bridge { s: Mutex::default(), label: "Node.js" }
    }

    pub fn dotnet() -> Bridge {
        Bridge { s: Mutex::default(), label: ".NET" }
    }

    pub fn running(&self) -> bool {
        self.s.lock().unwrap().proc.is_some()
    }

    pub fn start(&self, node: &str) -> Result<String, String> {
        if self.running() {
            return Ok(String::new());
        }
        self.not_gone("JS")?;
        let file = std::env::temp_dir().join(format!("vimp-js-host-{}-{}.js", std::process::id(), HOST_FILES.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&file, HOST_JS).map_err(|e| format!("cannot write {}: {e}", file.display()))?;
        let mut cmd = Command::new(node);
        cmd.arg(&file);
        let r = self.launch(cmd, format!("Node.js not found ({node}): extract the release's VI-MP-runtimes zip into VI:MP's folder (its node folder goes beside vimp-server), install Node.js {MIN_NODE} or newer, or set vimp_js_node"));
        let _ = std::fs::remove_file(&file);
        let r = r.and_then(|version| {
            let major: u32 = version.trim_start_matches('v').split('.').next().and_then(|m| m.parse().ok()).unwrap_or(0);
            if major < MIN_NODE {
                return Err(format!("Node.js {version} is too old: VI:MP needs {MIN_NODE} or newer"));
            }
            Ok(version)
        });
        self.started(r)
    }

    pub fn start_dotnet(&self, dotnet: &str, host: &Path) -> Result<String, String> {
        if self.running() {
            return Ok(String::new());
        }
        self.not_gone("C#")?;
        if !host.is_file() {
            return Err(format!(
                "the C# host is not there ({}): put VI:MP's cs folder beside vimp-server, build it with `dotnet build dotnet\\CitizenFX.Core.Server -c Release -o <the server's folder>\\cs`, or set vimp_csharp_host",
                host.display()
            ));
        }
        let mut cmd = Command::new(dotnet);
        cmd.arg(host);
        let not_found = format!(".NET not found ({dotnet}): extract the release's VI-MP-runtimes zip into VI:MP's folder (its dotnet folder goes beside vimp-server), install the .NET {MIN_DOTNET} runtime or newer, or set vimp_dotnet");
        let r = self.launch(cmd, not_found);
        self.started(r)
    }

    fn not_gone(&self, what: &str) -> Result<(), String> {
        match self.s.lock().unwrap().gone.clone() {
            Some(why) => Err(format!("{why}: restart the server to run {what} again")),
            None => Ok(()),
        }
    }

    fn started(&self, r: Result<String, String>) -> Result<String, String> {
        if r.is_err() {
            let mut s = self.s.lock().unwrap();
            s.proc = None;
            s.gone = None;
            s.told = false;
        }
        r
    }

    fn launch(&self, mut cmd: Command, not_found: String) -> Result<String, String> {
        let label = self.label;
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => not_found,
                _ => format!("cannot start {label}: {e}"),
            })?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let mut stdout = child.stdout.take().ok_or("no stdout")?;
        let stderr = child.stderr.take().ok_or("no stderr")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut len = [0u8; 4];
            loop {
                if stdout.read_exact(&mut len).is_err() {
                    break;
                }
                let n = u32::from_le_bytes(len) as usize;
                if n > MAX_FRAME {
                    break;
                }
                let mut body = vec![0u8; n];
                if stdout.read_exact(&mut body).is_err() {
                    break;
                }
                match Frame::decode(&body) {
                    Some(f) => {
                        if tx.send(Msg::Frame(f)).is_err() {
                            return;
                        }
                    }
                    None => break,
                }
            }
            let _ = tx.send(Msg::Gone);
        });
        let (ltx, lrx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if ltx.send(line).is_err() {
                    break;
                }
            }
        });
        {
            let mut s = self.s.lock().unwrap();
            s.proc = Some(Proc { child, stdin, rx, next_id: 0, stash: HashMap::new() });
            s.lines = Some(lrx);
        }
        let mut refuse = |op: &str, _: &str, _: &[u8], _: &[u8], _: &[u8]| -> Result<Vec<u8>, String> { Err(format!("{op} before the start")) };
        let hello = self.call(&[b"hello"], &mut refuse).map_err(|e| format!("{label} did not answer: {e}"))?;
        Ok(String::from_utf8_lossy(&hello).to_string())
    }

    fn lost(&self, why: String) -> String {
        let mut s = self.s.lock().unwrap();
        s.proc = None;
        if s.gone.is_none() {
            s.gone = Some(why.clone());
        }
        why
    }

    pub fn take_lines(&self) -> Vec<String> {
        let s = self.s.lock().unwrap();
        match &s.lines {
            Some(rx) => rx.try_iter().collect(),
            None => Vec::new(),
        }
    }

    fn write(&self, f: &Frame) -> Result<(), String> {
        let r = {
            let mut s = self.s.lock().unwrap();
            let Some(n) = s.proc.as_mut() else { return Err(self.why_not(&s)) };
            n.stdin.write_all(&f.encode()).and_then(|_| n.stdin.flush())
        };
        r.map_err(|e| self.lost(format!("{} stopped ({e})", self.label)))
    }

    fn why_not(&self, s: &State) -> String {
        s.gone.clone().unwrap_or_else(|| format!("{} is not running", self.label))
    }

    fn serve(&self, f: Frame, serve: &mut Serve) -> Result<(), String> {
        let field = |i: usize| f.fields.get(i).map(|x| x.as_slice()).unwrap_or(&[]);
        let op = String::from_utf8_lossy(field(0)).to_string();
        let res = String::from_utf8_lossy(field(1)).to_string();
        let answer = match serve(&op, &res, field(2), field(3), field(4)) {
            Ok(b) => Frame { kind: REPLY, id: f.id, fields: vec![b] },
            Err(e) => Frame { kind: FAIL, id: f.id, fields: vec![e.into_bytes()] },
        };
        self.write(&answer)
    }

    pub fn call(&self, fields: &[&[u8]], serve: &mut Serve) -> Result<Vec<u8>, String> {
        let id = {
            let mut s = self.s.lock().unwrap();
            let Some(n) = s.proc.as_mut() else { return Err(self.why_not(&s)) };
            n.next_id = n.next_id.wrapping_add(1);
            n.next_id
        };
        self.write(&Frame { kind: CALL, id, fields: fields.iter().map(|f| f.to_vec()).collect() })?;
        loop {
            let msg = {
                let mut s = self.s.lock().unwrap();
                let Some(n) = s.proc.as_mut() else { return Err(self.why_not(&s)) };
                match n.stash.remove(&id) {
                    Some(f) => Msg::Frame(f),
                    None => n.rx.recv().unwrap_or(Msg::Gone),
                }
            };
            let f = match msg {
                Msg::Frame(f) => f,
                Msg::Gone => return Err(self.lost(self.exit_text())),
            };
            match f.kind {
                CALL => self.serve(f, serve)?,
                _ if f.id == id => {
                    let text = f.fields.into_iter().next().unwrap_or_default();
                    return if f.kind == FAIL { Err(String::from_utf8_lossy(&text).to_string()) } else { Ok(text) };
                }
                _ => {
                    if let Some(n) = self.s.lock().unwrap().proc.as_mut() {
                        n.stash.insert(f.id, f);
                    }
                }
            }
        }
    }

    pub fn pump(&self, serve: &mut Serve, budget: Duration) -> usize {
        let start = Instant::now();
        let mut served = 0;
        loop {
            let wait = if served == 0 { Duration::ZERO } else { Duration::from_millis(1) };
            let msg = {
                let mut s = self.s.lock().unwrap();
                let Some(n) = s.proc.as_mut() else { return served };
                match n.rx.recv_timeout(wait) {
                    Ok(m) => m,
                    Err(RecvTimeoutError::Timeout) => return served,
                    Err(RecvTimeoutError::Disconnected) => Msg::Gone,
                }
            };
            match msg {
                Msg::Frame(f) if f.kind == CALL => {
                    if self.serve(f, serve).is_err() {
                        return served;
                    }
                    served += 1;
                }
                Msg::Frame(_) => {}
                Msg::Gone => {
                    let why = self.exit_text();
                    self.lost(why);
                    return served;
                }
            }
            if start.elapsed() >= budget {
                return served;
            }
        }
    }

    fn exit_text(&self) -> String {
        let mut s = self.s.lock().unwrap();
        let code = s.proc.as_mut().and_then(|n| {
            for _ in 0..50 {
                if let Ok(Some(st)) = n.child.try_wait() {
                    return Some(st);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            None
        });
        match code {
            Some(c) => format!("{} stopped ({c})", self.label),
            None => format!("{} stopped", self.label),
        }
    }

    pub fn take_gone(&self) -> Option<String> {
        let mut s = self.s.lock().unwrap();
        if s.told {
            return None;
        }
        let g = s.gone.clone()?;
        s.told = true;
        Some(g)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let f = Frame { kind: CALL, id: 7, fields: vec![b"call".to_vec(), Vec::new(), vec![0, 1, 255]] };
        let b = f.encode();
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()) as usize, b.len() - 4);
        assert_eq!(Frame::decode(&b[4..]), Some(f));
        assert_eq!(Frame::decode(&[1, 0, 0]), None);
    }
}
