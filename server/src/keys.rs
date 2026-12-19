//! Per-server keys (docs/SERVER-KEYS.md). A game with `server_keys=1` makes a different key for every server from
//! a secret that never leaves the PC, and says it at the end of HELLO. Here a server key is known by its
//! `license:` form (ident::license), as the install's key is: neither key is kept or shown.
//!
//! A link ties a server key to the license a player already had here (from the install's key, sent as before),
//! so its money, rights and bans stay with it. It is made the first time a game says both: a server it played on
//! already has that install's key, so nothing new is given away. From then on this license comes in only with
//! that server key: someone who took the install's key from another server cannot be that player here.
//!
//! The links live in server-keys.txt beside server.cfg, one per line (`<server key license> <license> <unix
//! seconds>`), written again whole after every change (a temporary file, then renamed over the old one). A file
//! that cannot be read stops the server, as bans.json does: an empty list written over it would lose every link.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::ident;

/// The file beside server.cfg.
pub const FILE: &str = "server-keys.txt";

/// What HELLO_KEYS tells the game (the one byte of its body).
pub const STATE_NEW: u8 = 0;
pub const STATE_LINKED: u8 = 1;
pub const STATE_KNOWN: u8 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// The license the player keeps here (40 hex digits).
    pub license: String,
    /// Unix seconds it was made.
    pub since: u64,
}

/// Who a HELLO is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Who {
    /// No server key: the license of the key, as before (None: no key).
    Plain(Option<String>),
    /// A server key: the license, and what HELLO_KEYS says (STATE_*).
    Keyed(String, u8),
    /// This license is tied to another server key: not let in with it.
    Refused(String),
}

#[derive(Default)]
pub struct Links {
    /// By the server key's license.
    by_key: HashMap<String, Link>,
    path: Option<PathBuf>,
}

fn hex40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

/// `license:abc..` or `abc..`, lower case: the 40 hex digits, if it is one.
pub fn clean(s: &str) -> Option<String> {
    let s = s.trim();
    let s = s.strip_prefix("license:").unwrap_or(s).to_ascii_lowercase();
    hex40(&s).then_some(s)
}

impl Links {
    /// The links in `path` (none if it is not there yet).
    pub fn load(path: &Path) -> Result<Links, String> {
        let mut links = Links { by_key: HashMap::new(), path: Some(path.to_path_buf()) };
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(links),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let w: Vec<&str> = line.split_whitespace().collect();
            match (w.first().and_then(|k| clean(k)), w.get(1).and_then(|l| clean(l))) {
                (Some(key), Some(license)) => {
                    let since = w.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
                    links.by_key.insert(key, Link { license, since });
                }
                _ => return Err(format!("{} line {}: not `<server key license> <license> [unix seconds]`", path.display(), n + 1)),
            }
        }
        Ok(links)
    }

    /// Whether the links outlive a restart (a file was given).
    pub fn kept(&self) -> bool {
        self.path.is_some()
    }

    pub fn len(&self) -> usize {
        self.by_key.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    /// Writes the file again (nothing without one).
    pub fn save(&self) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        let mut rows: Vec<(&String, &Link)> = self.by_key.iter().collect();
        rows.sort_by_key(|(k, l)| (l.since, k.as_str()));
        let mut text = String::from(
            "# VI:MP per-server keys (docs/SERVER-KEYS.md): <server key license> <license> <unix seconds>.\n\
             # A license here comes in only with its server key. Change it with license_link and license_unlink.\n",
        );
        for (k, l) in rows {
            text.push_str(&format!("{k} {} {}\n", l.license, l.since));
        }
        let tmp = path.with_extension("txt.tmp");
        std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    /// Whether some server key is tied to this license.
    pub fn bound(&self, license: &str) -> bool {
        self.by_key.values().any(|l| l.license == license)
    }

    /// Who a HELLO is, from its key and the server key at its end. A link is made (and the file written) when
    /// a game says both for the first time; `saved` gets the error if the file could not be written.
    pub fn who(&mut self, key: Option<&str>, server_key: Option<&str>, now: u64, saved: &mut Option<String>) -> Who {
        let lx = key.map(ident::license);
        let Some(ls) = server_key.map(ident::license) else {
            // An older game, or server_keys off: the license of its key, unless that license is tied to a server key.
            return match lx {
                // The key it said is itself a server key this server knows.
                Some(l) if self.by_key.contains_key(&l) => Who::Keyed(self.by_key[&l].license.clone(), STATE_KNOWN),
                Some(l) if self.bound(&l) => Who::Refused(l),
                other => Who::Plain(other),
            };
        };
        if let Some(link) = self.by_key.get(&ls) {
            return Who::Keyed(link.license.clone(), STATE_KNOWN);
        }
        match lx {
            // The install's key with it (a server this game played on before): link them, unless that license
            // already comes in with another server key.
            Some(l) if l != ls => {
                if self.bound(&l) {
                    return Who::Refused(l);
                }
                self.by_key.insert(ls, Link { license: l.clone(), since: now });
                if let Err(e) = self.save() {
                    *saved = Some(e);
                }
                Who::Keyed(l, STATE_LINKED)
            }
            // The server key alone (a server new to this game): a license of its own here.
            _ => Who::Keyed(ls, STATE_NEW),
        }
    }

    /// license_link: `server_key` (the license a player has here now) comes in as `license` from now on.
    pub fn link(&mut self, server_key: &str, license: &str, now: u64) -> Result<String, String> {
        let (Some(k), Some(l)) = (clean(server_key), clean(license)) else {
            return Err("usage: license_link <license the player has now> <license to give back>  (40 hex digits each)".into());
        };
        if k == l {
            return Err("the two licenses are the same".into());
        }
        self.by_key.insert(k.clone(), Link { license: l.clone(), since: now });
        self.save()?;
        Ok(format!("license:{k} comes in as license:{l} from its next join"))
    }

    /// license_unlink: no server key is tied to `license` any more (it may come in with the install's key again,
    /// and be linked anew). Also takes a server key's license. How many links went.
    pub fn unlink(&mut self, what: &str) -> Result<usize, String> {
        let Some(w) = clean(what) else { return Err("usage: license_unlink <license>  (see license_links)".into()) };
        let before = self.by_key.len();
        self.by_key.retain(|k, l| *k != w && l.license != w);
        let gone = before - self.by_key.len();
        if gone > 0 {
            self.save()?;
        }
        Ok(gone)
    }

    /// license_links: `server key license -> license (since)`, oldest first.
    pub fn list(&self) -> Vec<(String, Link)> {
        let mut rows: Vec<(String, Link)> = self.by_key.iter().map(|(k, l)| (k.clone(), l.clone())).collect();
        rows.sort_by_key(|(k, l)| (l.since, k.clone()));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTALL: &str = "0123456789abcdef0123456789abcdef01234567";
    const HERE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const THIEF: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn who(l: &mut Links, key: Option<&str>, sk: Option<&str>) -> Who {
        let mut saved = None;
        let w = l.who(key, sk, 100, &mut saved);
        assert_eq!(saved, None);
        w
    }

    #[test]
    fn a_player_keeps_the_license_and_a_stolen_key_stops_working() {
        let mut l = Links::default();
        let lic = ident::license(INSTALL);
        // Before: an older game, the license of its key.
        assert_eq!(who(&mut l, Some(INSTALL), None), Who::Plain(Some(lic.clone())));
        // The first join with server_keys=1: the same license, linked.
        assert_eq!(who(&mut l, Some(INSTALL), Some(HERE)), Who::Keyed(lic.clone(), STATE_LINKED));
        assert_eq!(who(&mut l, Some(INSTALL), Some(HERE)), Who::Keyed(lic.clone(), STATE_KNOWN));
        // The server key alone, in the key's place: still that license.
        assert_eq!(who(&mut l, Some(HERE), None), Who::Keyed(lic.clone(), STATE_KNOWN));
        // Someone with the install's key, taken from another server: refused, with or without a server key.
        assert_eq!(who(&mut l, Some(INSTALL), None), Who::Refused(lic.clone()));
        assert_eq!(who(&mut l, Some(INSTALL), Some(THIEF)), Who::Refused(lic.clone()));
        // The owner frees it: the install's key comes in again and may be linked anew.
        assert_eq!(l.unlink(&format!("license:{lic}")), Ok(1));
        assert_eq!(who(&mut l, Some(INSTALL), None), Who::Plain(Some(lic)));
    }

    #[test]
    fn a_new_server_gets_a_license_of_its_own() {
        let mut l = Links::default();
        assert_eq!(who(&mut l, Some(HERE), Some(HERE)), Who::Keyed(ident::license(HERE), STATE_NEW));
        assert!(l.is_empty(), "nothing to link");
        // The owner gives it back the license it had (the player was here before, with a cleared history).
        let old = ident::license(INSTALL);
        l.link(&ident::license(HERE), &old, 5).unwrap();
        assert_eq!(who(&mut l, Some(HERE), Some(HERE)), Who::Keyed(old, STATE_KNOWN));
        assert!(l.link("nope", "x", 0).is_err());
    }

    #[test]
    fn links_are_kept_in_the_file() {
        let dir = std::env::temp_dir().join(format!("vimp-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE);
        let mut l = Links::load(&path).unwrap();
        assert!(l.kept() && l.is_empty());
        who(&mut l, Some(INSTALL), Some(HERE));
        let again = Links::load(&path).unwrap();
        assert_eq!(again.list(), l.list());
        assert_eq!(again.len(), 1);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(INSTALL) && !text.contains(HERE), "no key is written, only licenses");
        std::fs::write(&path, "garbage\n").unwrap();
        assert!(Links::load(&path).is_err(), "a file that cannot be read stops the server");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
