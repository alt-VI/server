//! Game files: which program files a player's game has loaded, and whether this server takes them.
//!
//! A client that says HELLO_INTEGRITY reports the files of its game process (KIND_INTEGRITY, `vimp_proto::blob`):
//! every .asi / .dll / .exe in the mods folder, and every module loaded from outside Windows' own folder, each with
//! its SHA-256. The server compares the client's own files (vimp.asi, ViceHook.dll, the loader) with the hashes of
//! the release the client says it is (SHA256SUMS.txt of that release on GitHub, or a file the owner put beside
//! server.cfg), and refuses anything else in mods and any unsigned module loaded from elsewhere, unless server.cfg
//! allows it (`vimp_allowed_files`). `vimp_blocked_files` refuses a file wherever it is.
//!
//! "Elsewhere" is outside the game layer's own folders, and only a client that says INTEGRITY_LAYER can tell: larp
//! and its forks load the game images they prepare as unsigned DLLs from their cache, and their own DLLs from
//! folders under their own. The client of 0.3.3 called all of that "elsewhere", so its unsigned modules from
//! elsewhere are logged and not refused (0.3.3 put every player of every layer out for them).
//!
//! What this is not: proof. The report is made by the client, and a client changed on purpose can send the report
//! of a clean game. It stops the common case (a trainer .asi dropped in mods, a patched vimp.asi, an injected DLL
//! with an unchanged client) and nothing more; what players may do is still decided by the server's own checks
//! (docs/SECURITY.md, "Modified clients").
//!
//! For now the server only writes what it would refuse to its log and puts nobody out (`PUTS_OUT`).
//!
//! This file has no clock and no network of its own but `fetch`, which `vimp-server` runs on a thread.

use std::collections::HashMap;

use vimp_proto::blob::{IntegrityFile, FILE_LOADED, FILE_SIGNED, FILE_UNREAD, PLACE_GAME, PLACE_MODS, PLACE_OTHER};

/// Whether a player whose game is not taken is put out. Not for now: the check of 0.3.3 put out players whose game
/// was clean (a layer's own files, another multiplayer's client beside ours), so until the game of every build is
/// known to pass, the server only writes to its log what it would refuse (`integrity: ... would be refused`).
pub const PUTS_OUT: bool = false;

/// The client's own files, by the name they have in the game (lower case).
pub const CLIENT_FILES: [&str; 3] = ["vimp.asi", "vicehook.dll", "xinput1_4.dll"];
/// A client of this server's version or newer has this long after it joined to send its first report.
pub const REPORT_MS: u64 = 120_000;
/// How long an answer about a release is used before it is asked again (a release's files can be replaced).
pub const KNOWN_MS: u64 = 30 * 60_000;
pub const NOT_A_RELEASE_MS: u64 = 10 * 60_000;
pub const UNKNOWN_MS: u64 = 2 * 60_000;
/// The most releases remembered: a client names its version, and each new one costs a request.
pub const MAX_VERSIONS: usize = 64;

/// One entry of vimp_allowed_files / vimp_blocked_files: a file by its SHA-256 or by its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rule {
    Hash([u8; 32]),
    Name(String),
}

impl Rule {
    fn fits(&self, f: &IntegrityFile) -> bool {
        match self {
            Rule::Hash(h) => f.flags & FILE_UNREAD == 0 && *h == f.sha256,
            Rule::Name(n) => *n == f.name,
        }
    }
}

/// server.cfg's lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lists {
    pub allowed: Vec<Rule>,
    pub blocked: Vec<Rule>,
}

fn hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

pub fn hex(h: &[u8; 32]) -> String {
    h.iter().map(|b| format!("{b:02x}")).collect()
}

/// Reads a list: entries apart by spaces, commas or semicolons, each 64 hex digits (a SHA-256) or a file name
/// ("mymenu.asi"). The second value: the entries that are neither (a path, a control character).
pub fn parse_rules(text: &str) -> (Vec<Rule>, Vec<String>) {
    let (mut rules, mut bad) = (Vec::new(), Vec::new());
    for e in text.split(|c: char| c.is_whitespace() || c == ',' || c == ';').filter(|e| !e.is_empty()) {
        if let Some(h) = hex32(e) {
            rules.push(Rule::Hash(h));
        } else if e.len() <= vimp_proto::blob::MAX_INTEGRITY_NAME && !e.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':')) {
            rules.push(Rule::Name(e.to_lowercase()));
        } else {
            bad.push(e.to_string());
        }
    }
    (rules, bad)
}

/// What is known of the release a client says it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Official {
    /// Its client files: name (lower case, no folder) to the hashes it may have.
    Known(HashMap<String, Vec<[u8; 32]>>),
    /// There is no such release (or the client named none).
    NotARelease,
    /// It could not be asked (no network, no curl): the client's own files go unchecked, the rest is checked.
    Unknown(String),
}

/// Reads the client files' hashes out of a release's SHA256SUMS.txt or a client.sha256: lines of a SHA-256, blanks
/// or a tab, and a path; only `CLIENT_FILES` are kept, by their name without the folder. None: none of them is there.
pub fn parse_sums(text: &str) -> Option<Official> {
    let mut m: HashMap<String, Vec<[u8; 32]>> = HashMap::new();
    for line in text.lines() {
        let Some((hash, path)) = line.trim().split_once(char::is_whitespace) else { continue };
        let Some(h) = hex32(&hash.to_ascii_lowercase()) else { continue };
        let path = path.trim().replace('\\', "/").to_lowercase();
        // The release's own copies only: vimp.asi and ViceHook.dll at its root, the loader in loader/.
        let name = match path.as_str() {
            "vimp.asi" | "vicehook.dll" => path.as_str(),
            "loader/xinput1_4.dll" => "xinput1_4.dll",
            _ => continue,
        };
        let v = m.entry(name.to_string()).or_default();
        if !v.contains(&h) {
            v.push(h);
        }
    }
    (!m.is_empty()).then_some(Official::Known(m))
}

/// A version a URL may be made of: what `version_cmp` reads, short, and only letters, digits, dots and dashes.
pub fn valid_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 32
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && vimp_proto::version_cmp(v, "0.0.0").is_some()
}

/// Where a release's hashes are.
pub fn sums_url(version: &str) -> Option<String> {
    valid_version(version).then(|| format!("https://github.com/VI-MP/VI-MP/releases/download/v{version}/SHA256SUMS.txt"))
}

/// Asks GitHub for a release's hashes (20 s at most). Blocking: run it off the tick.
pub fn fetch(version: &str) -> Official {
    let Some(url) = sums_url(version) else { return Official::NotARelease };
    let out = crate::master::curl()
        .args(["-sS", "-L", "--proto", "=https", "--proto-redir", "=https", "--max-time", "20", "--max-filesize", "1048576"])
        .args(["-w", "\n%{http_code}", "-A"])
        .arg(format!("VI-MP-server/{}", env!("CARGO_PKG_VERSION")))
        .arg(&url)
        .stdin(std::process::Stdio::null())
        .output();
    let out = match out {
        Ok(o) => o,
        Err(e) => return Official::Unknown(format!("cannot run curl ({e})")),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let (body, code) = crate::master::split_status(&text);
    match code {
        200 => parse_sums(body).unwrap_or_else(|| Official::Unknown("that release's SHA256SUMS.txt names no client file".into())),
        404 => Official::NotARelease,
        _ => {
            let err = String::from_utf8_lossy(&out.stderr);
            let err = err.trim().trim_start_matches("curl: ");
            Official::Unknown(if err.is_empty() { format!("HTTP {code}") } else { err.chars().take(120).collect() })
        }
    }
}

/// Folder beside server.cfg where the owner may put a release's hashes by hand, as `<version>.txt` (that release's
/// SHA256SUMS.txt or client.sha256): a server without a way out to GitHub, or a build of one's own.
pub const HASHES_DIR: &str = "client-hashes";

/// Answers the core's questions about releases (`Core::take_integrity_wants`), one request at a time, off the tick.
pub struct Lookups {
    dir: std::path::PathBuf,
    queue: std::collections::VecDeque<String>,
    pending: Option<(String, std::sync::mpsc::Receiver<Official>)>,
}

impl Lookups {
    /// `cfg_dir`: the folder of server.cfg.
    pub fn new(cfg_dir: &std::path::Path) -> Lookups {
        Lookups { dir: cfg_dir.join(HASHES_DIR), queue: Default::default(), pending: None }
    }

    /// The hashes on this machine, if any: `client-hashes/<version>.txt`, or for this server's own version the
    /// client.sha256 of the release folder it runs from (beside the exe, or one folder up).
    fn local(&self, version: &str) -> Option<Official> {
        if !valid_version(version) {
            return None;
        }
        let mut files = vec![self.dir.join(format!("{version}.txt"))];
        if version == env!("CARGO_PKG_VERSION") {
            if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.to_path_buf())) {
                files.push(dir.join("client.sha256"));
                if let Some(up) = dir.parent() {
                    files.push(up.join("client.sha256"));
                }
            }
        }
        files.iter().find_map(|f| parse_sums(&std::fs::read_to_string(f).ok()?))
    }

    /// Call every loop with what the core wants: returns the answers that are ready, for `Core::set_official`.
    pub fn poll(&mut self, wants: Vec<String>) -> Vec<(String, Official)> {
        let mut out = Vec::new();
        for v in wants {
            match self.local(&v) {
                Some(o) => out.push((v, o)),
                None => self.queue.push_back(v),
            }
        }
        if let Some((v, rx)) = &self.pending {
            match rx.try_recv() {
                Ok(o) => out.push((v.clone(), o)),
                Err(std::sync::mpsc::TryRecvError::Empty) => return out,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => out.push((v.clone(), Official::Unknown("the lookup thread stopped".into()))),
            }
            self.pending = None;
        }
        if let Some(v) = self.queue.pop_front() {
            let (tx, rx) = std::sync::mpsc::channel();
            let version = v.clone();
            match std::thread::Builder::new().name("integrity".into()).spawn(move || {
                let _ = tx.send(fetch(&version));
            }) {
                Ok(_) => self.pending = Some((v, rx)),
                Err(e) => out.push((v, Official::Unknown(format!("cannot start a thread: {e}")))),
            }
        }
        out
    }
}

/// What came of a report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verdict {
    /// Why the game is not taken, one line a file, for the player and the log. Empty: it is taken.
    pub problems: Vec<String>,
    /// For the log only.
    pub notes: Vec<String>,
}

impl Verdict {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

fn short_hash(f: &IntegrityFile) -> String {
    if f.flags & FILE_UNREAD != 0 {
        "unreadable".to_string()
    } else {
        hex(&f.sha256)[..12].to_string()
    }
}

/// Judges a report of a client that says it is `version`. `layer`: the client said INTEGRITY_LAYER, so its
/// PLACE_OTHER is really outside the game layer's folders; without it an unsigned module from there is only noted.
pub fn judge(files: &[IntegrityFile], version: &str, official: &Official, lists: &Lists, layer: bool) -> Verdict {
    let mut v = Verdict::default();
    let (mut own, mut game, mut signed, mut allowed) = (0, 0, 0, 0);
    let mut unplaced: Vec<String> = Vec::new();
    let mut has_client = false;
    for f in files {
        if lists.blocked.iter().any(|r| r.fits(f)) {
            v.problems.push(format!("{} ({}) is blocked by this server", f.name, short_hash(f)));
            continue;
        }
        let is_client = CLIENT_FILES.contains(&f.name.as_str()) && f.place != PLACE_OTHER;
        if f.name == "vimp.asi" && f.place == PLACE_MODS && f.flags & FILE_LOADED != 0 {
            has_client = true;
        }
        if lists.allowed.iter().any(|r| r.fits(f)) {
            allowed += 1;
            continue;
        }
        if is_client {
            match official {
                Official::Known(m) => {
                    let fits = f.flags & FILE_UNREAD == 0 && m.get(&f.name).is_some_and(|hs| hs.contains(&f.sha256));
                    if fits {
                        own += 1;
                    } else {
                        v.problems.push(format!("{} ({}) is not the file of VI:MP {version}", f.name, short_hash(f)));
                    }
                }
                Official::NotARelease => {
                    v.problems.push(format!("{} ({}): VI:MP {version} is not a published release", f.name, short_hash(f)))
                }
                Official::Unknown(_) => own += 1,
            }
            continue;
        }
        match f.place {
            PLACE_MODS => v.problems.push(format!("mods\\{} ({}) is not part of VI:MP", f.name, short_hash(f))),
            PLACE_GAME => game += 1,
            _ if f.flags & FILE_SIGNED != 0 => signed += 1,
            _ if !layer => unplaced.push(format!("{} ({})", f.name, short_hash(f))),
            _ => v.problems.push(format!("{} ({}), loaded from outside the game's folder, is not signed", f.name, short_hash(f))),
        }
    }
    if !has_client {
        v.problems.push("the report does not name a loaded mods\\vimp.asi".to_string());
    }
    if let Official::Unknown(why) = official {
        v.notes.push(format!("the files of VI:MP {version} could not be looked up ({why}): the client's own files went unchecked"));
    }
    if !unplaced.is_empty() {
        const SHOWN: usize = 12;
        let more = if unplaced.len() > SHOWN { format!(" and {} more", unplaced.len() - SHOWN) } else { String::new() };
        v.notes.push(format!(
            "{} unsigned module(s) from outside the folder of the game's exe, not judged (this client cannot tell the layer's own folders from elsewhere; one newer than 0.3.3 can): {}{more}",
            unplaced.len(),
            unplaced.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    v.notes.push(format!(
        "{own} client file(s), {game} of the game's folder, {signed} signed from elsewhere, {allowed} allowed by server.cfg"
    ));
    v
}

/// The text a refused player reads: the first problems, and what to do.
pub fn refusal(problems: &[String]) -> String {
    const SHOWN: usize = 4;
    let mut s = String::from("This server checks the game's program files and does not take: ");
    s.push_str(&problems.iter().take(SHOWN).cloned().collect::<Vec<_>>().join("; "));
    if problems.len() > SHOWN {
        s.push_str(&format!("; and {} more", problems.len() - SHOWN));
    }
    s.push_str(". Remove other mods from the game's mods folder, close programs that add themselves to the game, and start it from the VI:MP launcher (Update first if it offers one).");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(place: u8, flags: u8, hash: u8, name: &str) -> IntegrityFile {
        IntegrityFile { place, flags, sha256: [hash; 32], name: name.into() }
    }

    fn release() -> Official {
        let sums = format!(
            "{}  VI-MP-v1.0.0-windows-x64.zip\n\nFiles in the zip (VI-MP-v1.0.0/):\n\n{}  ViceHook.dll\n{}  loader/xinput1_4.dll\n{}  server/vimp-server.exe\n{}  vimp.asi\n{}  mods/vimp.asi\n",
            hex(&[9; 32]),
            hex(&[2; 32]),
            hex(&[3; 32]),
            hex(&[8; 32]),
            hex(&[1; 32]),
            hex(&[7; 32]),
        );
        parse_sums(&sums).unwrap()
    }

    fn clean() -> Vec<IntegrityFile> {
        vec![
            file(PLACE_MODS, FILE_LOADED, 1, "vimp.asi"),
            file(PLACE_MODS, FILE_LOADED, 2, "vicehook.dll"),
            file(PLACE_GAME, FILE_LOADED, 3, "xinput1_4.dll"),
            file(PLACE_GAME, FILE_LOADED, 40, "vodka.exe"),
            file(PLACE_OTHER, FILE_LOADED | FILE_SIGNED, 41, "discordhook64.dll"),
        ]
    }

    #[test]
    fn sums_keep_only_the_release_s_own_client_files() {
        let Official::Known(m) = release() else { panic!() };
        assert_eq!(m.len(), 3);
        assert_eq!(m["vimp.asi"], vec![[1; 32]], "a vimp.asi in another folder of the zip is not the client's");
        assert_eq!(m["xinput1_4.dll"], vec![[3; 32]]);
        assert_eq!(parse_sums("# nothing\n"), None);
        let digest = format!("# VI:MP\n{}\tvimp.asi\n", hex(&[5; 32]));
        assert_eq!(parse_sums(&digest), Some(Official::Known(HashMap::from([("vimp.asi".to_string(), vec![[5; 32]])]))));
    }

    #[test]
    fn a_clean_game_is_taken() {
        let v = judge(&clean(), "1.0.0", &release(), &Lists::default(), true);
        assert!(v.ok(), "{:?}", v.problems);
    }

    #[test]
    fn a_changed_client_a_trainer_and_an_injected_dll_are_refused() {
        let mut f = clean();
        f[0].sha256 = [99; 32];
        let v = judge(&f, "1.0.0", &release(), &Lists::default(), true);
        assert_eq!(v.problems.len(), 1);
        assert!(v.problems[0].starts_with("vimp.asi (636363636363) is not the file of VI:MP 1.0.0"), "{:?}", v.problems);

        let mut f = clean();
        f.push(file(PLACE_MODS, 0, 50, "trainer.asi"));
        f.push(file(PLACE_OTHER, FILE_LOADED, 51, "inject.dll"));
        let v = judge(&f, "1.0.0", &release(), &Lists::default(), true);
        assert_eq!(v.problems.len(), 2, "{:?}", v.problems);
        assert!(v.problems[0].contains("mods\\trainer.asi") && v.problems[1].contains("inject.dll"));

        // A client file that could not be read has no hash to trust.
        let mut f = clean();
        f[1].flags |= FILE_UNREAD;
        f[1].sha256 = [0; 32];
        assert!(!judge(&f, "1.0.0", &release(), &Lists::default(), true).ok());

        // No vimp.asi in the report: not a report of our client.
        let f: Vec<_> = clean().into_iter().skip(1).collect();
        assert!(!judge(&f, "1.0.0", &release(), &Lists::default(), true).ok());
    }

    /// One game layer as it is on a player's PC: the modules a game of VI:MP loads there besides the client's own
    /// three files, by where they are. `0.3.3`: how the client of 0.3.3 placed them (it only knew the folder of
    /// the layer's program); `now`: how a client that says INTEGRITY_LAYER does (client/integrity_test.cpp has the
    /// same builds, by their paths). A new build is one row.
    struct Build {
        name: &'static str,
        /// Whether ViceHook's loader (xinput1_4.dll) is beside the program.
        loader: bool,
        /// name, signed, its place in 0.3.3's report, its place now.
        modules: &'static [(&'static str, bool, u8, u8)],
    }

    const IMAGE: &str = "larp-image-b99f876b74d4a77f.dll";
    const BUILDS: &[Build] = &[
        // larpCity's release: bin\larp.exe, DLLs in folders under bin\, the cache beside bin\.
        Build {
            name: "larp",
            loader: false,
            modules: &[
                ("larp.exe", false, PLACE_GAME, PLACE_GAME),
                ("msvcp140.dll", true, PLACE_GAME, PLACE_GAME),
                ("d3d12core.dll", true, PLACE_OTHER, PLACE_GAME),
                ("amd_fidelityfx_upscaler_dx12.dll", false, PLACE_OTHER, PLACE_GAME),
                ("nvngx_dlss.dll", true, PLACE_OTHER, PLACE_GAME),
                (IMAGE, false, PLACE_OTHER, PLACE_GAME),
                ("larp-image-2d3fbea0ca5034e7.dll", false, PLACE_OTHER, PLACE_GAME),
            ],
        },
        // skuza's fork: vodka.exe alone in its folder, the cache where its launcher keeps it (%APPDATA%).
        Build {
            name: "VODKA",
            loader: false,
            modules: &[
                ("vodka.exe", false, PLACE_GAME, PLACE_GAME),
                ("sdl3.dll", false, PLACE_GAME, PLACE_GAME),
                ("sl.interposer.dll", true, PLACE_OTHER, PLACE_GAME),
                ("rtxmfg.dll", false, PLACE_OTHER, PLACE_GAME),
                (IMAGE, false, PLACE_OTHER, PLACE_GAME),
            ],
        },
        // An older larp without its own mods loader: ViceHook's loader beside larp.exe, the cache in %LOCALAPPDATA%.
        Build {
            name: "larp with ViceHook's loader",
            loader: true,
            modules: &[("larp.exe", false, PLACE_GAME, PLACE_GAME), (IMAGE, false, PLACE_OTHER, PLACE_GAME)],
        },
        // VIctory and its forks: the loader beside victory.exe, images in %LOCALAPPDATA%\victory.
        Build {
            name: "VIctory",
            loader: true,
            modules: &[("victory.exe", false, PLACE_GAME, PLACE_GAME), ("victory-image-b99f876b74d4a77f.dll", false, PLACE_OTHER, PLACE_GAME)],
        },
    ];

    /// The report of a clean game of `b`: `now` false as 0.3.3 sends it. What every player has loaded from outside
    /// the layer is there too: a signed overlay.
    fn report(b: &Build, now: bool) -> Vec<IntegrityFile> {
        let mut f = vec![file(PLACE_MODS, FILE_LOADED, 1, "vimp.asi"), file(PLACE_MODS, FILE_LOADED, 2, "vicehook.dll")];
        if b.loader {
            f.push(file(PLACE_GAME, FILE_LOADED, 3, "xinput1_4.dll"));
        }
        for (i, &(name, signed, old, new)) in b.modules.iter().enumerate() {
            let flags = FILE_LOADED | if signed { FILE_SIGNED } else { 0 };
            f.push(file(if now { new } else { old }, flags, 100 + i as u8, name));
        }
        f.push(file(PLACE_OTHER, FILE_LOADED | FILE_SIGNED, 41, "discordhook64.dll"));
        f
    }

    #[test]
    fn a_clean_game_of_every_build_is_taken() {
        for b in BUILDS {
            // The client of 0.3.3, which is installed and cannot say INTEGRITY_LAYER: what 0.3.3's server refused.
            let v = judge(&report(b, false), "1.0.0", &release(), &Lists::default(), false);
            assert!(v.ok(), "{} with the client of 0.3.3: {:?}", b.name, v.problems);
            let unsigned_elsewhere = b.modules.iter().filter(|m| !m.1 && m.2 == PLACE_OTHER).count();
            assert_eq!(v.notes.iter().any(|n| n.contains("not judged")), unsigned_elsewhere > 0, "{}: said in the log: {:?}", b.name, v.notes);
            // A client that knows the layer's folders.
            let v = judge(&report(b, true), "1.0.0", &release(), &Lists::default(), true);
            assert!(v.ok(), "{}: {:?}", b.name, v.problems);
            assert!(!v.notes.iter().any(|n| n.contains("not judged")), "{}: {:?}", b.name, v.notes);
        }
    }

    #[test]
    fn every_build_is_still_checked() {
        for b in BUILDS {
            for now in [false, true] {
                // Another mod left in mods (AmericasM's americasm.asi in a larp folder), a changed client.
                let mut f = report(b, now);
                f.push(file(PLACE_MODS, FILE_LOADED, 50, "americasm.asi"));
                f[0].sha256 = [99; 32];
                let v = judge(&f, "1.0.0", &release(), &Lists::default(), now);
                assert_eq!(v.problems.len(), 2, "{} (now {now}): {:?}", b.name, v.problems);
                assert!(v.problems.iter().any(|p| p.contains("mods\\americasm.asi")) && v.problems.iter().any(|p| p.starts_with("vimp.asi")));
            }
            // An unsigned DLL from outside the layer: refused when the client can tell it is outside.
            let mut f = report(b, true);
            f.push(file(PLACE_OTHER, FILE_LOADED, 51, "inject.dll"));
            let v = judge(&f, "1.0.0", &release(), &Lists::default(), true);
            assert_eq!(v.problems.len(), 1, "{}: {:?}", b.name, v.problems);
            assert!(v.problems[0].contains("inject.dll"));
            // The client of 0.3.3 cannot: noted, and still refused when server.cfg blocks it by name.
            let mut f = report(b, false);
            f.push(file(PLACE_OTHER, FILE_LOADED, 51, "inject.dll"));
            let v = judge(&f, "1.0.0", &release(), &Lists::default(), false);
            assert!(v.ok() && v.notes.iter().any(|n| n.contains("inject.dll")), "{}: {:?} {:?}", b.name, v.problems, v.notes);
            let (blocked, _) = parse_rules("inject.dll");
            assert!(!judge(&f, "1.0.0", &release(), &Lists { allowed: Vec::new(), blocked }, false).ok());
        }
    }

    #[test]
    fn the_lists_allow_and_block() {
        let mut f = clean();
        f[0].sha256 = [99; 32];
        f.push(file(PLACE_MODS, FILE_LOADED, 50, "mymenu.asi"));
        let (allowed, bad) = parse_rules(&format!("MyMenu.asi, {} ..\\x.dll", hex(&[99; 32])));
        assert_eq!(bad, vec!["..\\x.dll".to_string()]);
        let lists = Lists { allowed, blocked: Vec::new() };
        assert!(judge(&f, "1.0.0", &release(), &lists, true).ok());

        // Blocked wins over allowed, and reaches the game's folder too.
        let (blocked, _) = parse_rules(&format!("vodka.exe {}", hex(&[50; 32])));
        let v = judge(&f, "1.0.0", &release(), &Lists { allowed: lists.allowed.clone(), blocked }, true);
        assert_eq!(v.problems.len(), 2, "{:?}", v.problems);
    }

    #[test]
    fn an_unpublished_version_is_refused_and_an_unreachable_one_is_not() {
        let v = judge(&clean(), "9.9.9", &Official::NotARelease, &Lists::default(), true);
        assert_eq!(v.problems.len(), 3, "its three client files: {:?}", v.problems);
        let (allowed, _) = parse_rules("vimp.asi vicehook.dll xinput1_4.dll");
        assert!(judge(&clean(), "9.9.9", &Official::NotARelease, &Lists { allowed, blocked: Vec::new() }, true).ok(), "a build of one's own, allowed by name");

        let mut f = clean();
        f.push(file(PLACE_MODS, 0, 50, "trainer.asi"));
        let v = judge(&f, "1.0.0", &Official::Unknown("no network".into()), &Lists::default(), true);
        assert_eq!(v.problems.len(), 1, "the rest is still checked: {:?}", v.problems);
        assert!(v.notes[0].contains("could not be looked up"));
    }

    #[test]
    fn hashes_put_beside_server_cfg_answer_without_the_network() {
        let d = std::env::temp_dir().join(format!("vimp-integrity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(HASHES_DIR)).unwrap();
        std::fs::write(d.join(HASHES_DIR).join("7.7.7.txt"), format!("{}  vimp.asi\n", hex(&[4; 32]))).unwrap();
        let mut l = Lookups::new(&d);
        let got = l.poll(vec!["7.7.7".into()]);
        assert_eq!(got.len(), 1);
        assert!(matches!(&got[0].1, Official::Known(m) if m["vimp.asi"] == vec![[4; 32]]));
        assert!(l.local("../7.7.7").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn versions_and_urls() {
        assert_eq!(sums_url("0.3.3-beta.13").as_deref(), Some("https://github.com/VI-MP/VI-MP/releases/download/v0.3.3-beta.13/SHA256SUMS.txt"));
        for bad in ["", "1.0", "1.0.0/../x", "1.0.0?x", "1.0.0 ", "v1.0.0/"] {
            assert_eq!(sums_url(bad), None, "{bad}");
        }
        assert!(refusal(&["a".into(), "b".into(), "c".into(), "d".into(), "e".into(), "f".into()]).contains("and 2 more"));
    }
}
