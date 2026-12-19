//! The ban list: who may not join, with why, by whom and until when. It lives in bans.json beside
//! server.cfg, written again whole after every change (to a temporary file, then renamed over the
//! old one), so it survives a restart and a crash in the middle of a write. A file that cannot be
//! read is an error at start: carrying on with an empty list and writing it back would lose every
//! ban in it.
//!
//! Adapted from SixM (https://github.com/DerpyLeader/SixM), crates/sixm-server/src/bans.rs,
//! commit da49ccc. Copyright (c) 2026 SixM contributors, MIT licence
//! (third_party/licenses/SixM-LICENSE.txt).
//!
//! Modified for VI:MP: a ban is one record with all of a player's identifiers, a name, who made it
//! and when it ends (SixM keeps one permanent entry per identifier); records are numbered; the JSON
//! is read and written with VI:MP's own code instead of serde.

use std::path::{Path, PathBuf};

use mlua::{Lua, Table};

use crate::luaval;

/// Longest identifier and reason kept, in characters.
pub const MAX_IDENTIFIER_LENGTH: usize = 128;
pub const MAX_REASON_LENGTH: usize = 256;
/// The reason when none is given.
pub const DEFAULT_REASON: &str = "Banned by the server.";
/// The longest ban with an end, in minutes (100 years).
const MAX_MINUTES: u64 = 100 * 365 * 24 * 60;

/// One ban.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ban {
    /// Its number, for `unban #n`.
    pub id: u64,
    /// As GetPlayerIdentifiers gives them: `license:..`, `ip:..`, `vimp:..`.
    pub identifiers: Vec<String>,
    pub name: String,
    pub reason: String,
    /// "console", "resource <name>" or a player's name.
    pub by: String,
    /// Unix seconds.
    pub created: u64,
    /// Unix seconds; None: permanent.
    pub expires: Option<u64>,
}

impl Ban {
    pub fn active(&self, now: u64) -> bool {
        self.expires.is_none_or(|e| now < e)
    }

    /// "permanently" or "until 2026-12-11 15:00 UTC".
    pub fn until(&self) -> String {
        match self.expires {
            None => "permanently".into(),
            Some(e) => format!("until {}", utc(e)),
        }
    }
}

/// The bans, and where they are kept (None: in memory only).
#[derive(Debug, Default)]
pub struct Bans {
    list: Vec<Ban>,
    path: Option<PathBuf>,
    last: u64,
}

/// An identifier as the list keeps it: trimmed, and refused when empty, too long, or holding
/// control characters.
pub fn clean_identifier(identifier: &str) -> Option<String> {
    let identifier = identifier.trim();
    let ok = !identifier.is_empty()
        && identifier.chars().count() <= MAX_IDENTIFIER_LENGTH
        && !identifier.chars().any(char::is_control);
    // license2 is the same key as license (ident.rs): one entry for both.
    ok.then(|| match identifier.strip_prefix("license2:") {
        Some(l) => format!("license:{l}"),
        None => identifier.to_string(),
    })
}

fn clean_reason(reason: &str) -> String {
    let reason: String = reason.chars().filter(|c| !c.is_control()).take(MAX_REASON_LENGTH).collect();
    let reason = reason.trim();
    if reason.is_empty() {
        DEFAULT_REASON.to_string()
    } else {
        reason.to_string()
    }
}

/// Unix seconds as "YYYY-MM-DD HH:MM UTC".
pub fn utc(secs: u64) -> String {
    let (days, secs) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02} UTC", secs / 3600, secs / 60 % 60)
}

fn parse(text: &str) -> mlua::Result<Vec<Ban>> {
    let lua = Lua::new();
    let mlua::Value::Table(top) = luaval::json_decode(&lua, text)? else {
        return Err(mlua::Error::runtime("not an object"));
    };
    let mut out = Vec::new();
    for entry in top.get::<Table>("bans")?.sequence_values::<Table>() {
        let b = entry?;
        out.push(Ban {
            id: b.get("id")?,
            identifiers: b.get::<Vec<String>>("identifiers")?.iter().filter_map(|i| clean_identifier(i)).collect(),
            name: b.get::<Option<String>>("name")?.unwrap_or_default(),
            reason: clean_reason(&b.get::<Option<String>>("reason")?.unwrap_or_default()),
            by: b.get::<Option<String>>("by")?.unwrap_or_default(),
            created: b.get::<Option<u64>>("created")?.unwrap_or_default(),
            expires: b.get::<Option<u64>>("expires")?,
        });
    }
    Ok(out)
}

fn quoted(s: &str) -> String {
    let mut out = String::new();
    luaval::json_str(&mut out, s);
    out
}

impl Bans {
    /// The bans kept in `path`; none when the file does not exist yet. An error when it exists but
    /// cannot be read as a ban list.
    pub fn load(path: &Path) -> Result<Bans, String> {
        let mut bans = Bans { list: Vec::new(), path: Some(path.to_path_buf()), last: 0 };
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(bans),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        bans.list = parse(text.trim_start_matches('\u{feff}'))
            .map_err(|e| format!("{}: not a ban list ({e}); fix the file or move it away", path.display()))?;
        bans.last = bans.list.iter().map(|b| b.id).max().unwrap_or(0);
        Ok(bans)
    }

    /// Is it written to a file?
    pub fn kept(&self) -> bool {
        self.path.is_some()
    }

    /// The ban in force on any of `identifiers`, if there is one: the one that ends last.
    pub fn find(&self, identifiers: &[String], now: u64) -> Option<&Ban> {
        let ids: Vec<String> = identifiers.iter().filter_map(|i| clean_identifier(i)).collect();
        self.list
            .iter()
            .filter(|b| b.active(now) && b.identifiers.iter().any(|i| ids.contains(i)))
            .max_by_key(|b| b.expires.unwrap_or(u64::MAX))
    }

    /// Bans `identifiers` for `minutes` (None or 0: permanently). Gives the ban and whether the list
    /// could be saved (the ban holds until the server stops even when not).
    pub fn add(&mut self, identifiers: &[String], name: &str, reason: &str, by: &str, minutes: Option<u64>, now: u64) -> (Ban, Result<(), String>) {
        let mut ids: Vec<String> = Vec::new();
        for i in identifiers.iter().filter_map(|i| clean_identifier(i)) {
            if !ids.contains(&i) {
                ids.push(i);
            }
        }
        self.last += 1;
        let ban = Ban {
            id: self.last,
            identifiers: ids,
            name: name.to_string(),
            reason: clean_reason(reason),
            by: by.to_string(),
            created: now,
            expires: minutes.filter(|&m| m > 0).map(|m| now + m.min(MAX_MINUTES) * 60),
        };
        self.list.push(ban.clone());
        let saved = self.save(now);
        (ban, saved)
    }

    /// Lifts ban `#n`, or every ban that holds the identifier `what`. Gives how many, or why the
    /// list could not be saved.
    pub fn remove(&mut self, what: &str, now: u64) -> Result<usize, String> {
        let before = self.list.len();
        if let Some(n) = what.trim().strip_prefix('#').and_then(|n| n.parse::<u64>().ok()) {
            self.list.retain(|b| b.id != n);
        } else if let Some(id) = clean_identifier(what) {
            self.list.retain(|b| !b.identifiers.contains(&id));
        }
        let removed = before - self.list.len();
        if removed > 0 {
            self.save(now)?;
        }
        Ok(removed)
    }

    /// The bans in force, oldest first.
    pub fn active(&self, now: u64) -> Vec<&Ban> {
        self.list.iter().filter(|b| b.active(now)).collect()
    }

    /// Writes the list, dropping the bans that are over.
    fn save(&mut self, now: u64) -> Result<(), String> {
        self.list.retain(|b| b.active(now));
        let Some(path) = &self.path else {
            return Ok(());
        };
        let entries: Vec<String> = self
            .list
            .iter()
            .map(|b| {
                format!(
                    "    {{\n      \"id\": {},\n      \"identifiers\": [{}],\n      \"name\": {},\n      \"reason\": {},\n      \"by\": {},\n      \"created\": {},\n      \"expires\": {}\n    }}",
                    b.id,
                    b.identifiers.iter().map(|i| quoted(i)).collect::<Vec<_>>().join(", "),
                    quoted(&b.name),
                    quoted(&b.reason),
                    quoted(&b.by),
                    b.created,
                    b.expires.map_or("null".to_string(), |e| e.to_string())
                )
            })
            .collect();
        let text = format!("{{\n  \"bans\": [\n{}\n  ]\n}}\n", entries.join(",\n"));
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, text)
            .and_then(|()| std::fs::rename(&temporary, path))
            .map_err(|e| format!("could not save the ban list to {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(i: &[&str]) -> Vec<String> {
        i.iter().map(|s| s.to_string()).collect()
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vimp-bans-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("bans.json")
    }

    #[test]
    fn bans_hold_until_they_end() {
        let mut b = Bans::default();
        let (ban, saved) = b.add(&ids(&["license:aa", "ip:10.0.0.1", "license2:aa"]), "Ana", "  rude\n ", "console", Some(10), 1000);
        saved.unwrap();
        assert_eq!((ban.id, ban.expires, ban.reason.as_str()), (1, Some(1600), "rude"));
        assert_eq!(ban.identifiers, ids(&["license:aa", "ip:10.0.0.1"]));
        assert!(b.find(&ids(&["license2:aa"]), 1599).is_some());
        assert!(b.find(&ids(&["ip:10.0.0.1"]), 1000).is_some());
        assert!(b.find(&ids(&["license:bb"]), 1000).is_none());
        assert!(b.find(&ids(&["license:aa"]), 1600).is_none(), "over");
        assert!(b.active(1600).is_empty());
        let (ban, _) = b.add(&ids(&["ip:10.0.0.2"]), "", "", "console", Some(0), 1000);
        assert_eq!((ban.expires, ban.reason.as_str()), (None, DEFAULT_REASON));
    }

    #[test]
    fn the_file_keeps_them_and_unban_lifts_them() {
        let path = tmp("file");
        let mut b = Bans::load(&path).unwrap();
        b.add(&ids(&["license:aa", "ip:10.0.0.1"]), "Ana \"la\\\" ñ", "r", "console", None, 1000).1.unwrap();
        b.add(&ids(&["license:bb"]), "Eva", "s", "resource x", Some(1), 1000).1.unwrap();
        let again = Bans::load(&path).unwrap();
        assert_eq!(again.active(1000), b.active(1000));
        assert_eq!(again.active(1000).len(), 2);
        let mut again = Bans::load(&path).unwrap();
        assert_eq!(again.remove("#1", 1000).unwrap(), 1);
        assert_eq!(again.remove("ip:10.0.0.9", 1000).unwrap(), 0);
        assert_eq!(again.remove("license2:bb", 1000).unwrap(), 1);
        assert!(Bans::load(&path).unwrap().active(1000).is_empty());
        // A number is not used again while a ban of it is kept.
        assert_eq!(again.add(&ids(&["license:cc"]), "", "", "console", None, 1000).0.id, 3);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_broken_file_is_an_error() {
        let path = tmp("broken");
        for bad in ["not json", "{}", "[1]", "{\"bans\": [ {\"id\": 1"] {
            std::fs::write(&path, bad).unwrap();
            assert!(Bans::load(&path).is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn dates() {
        assert_eq!(utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc(951_827_696), "2000-02-29 12:34 UTC");
        assert_eq!(utc(1_798_761_599), "2026-12-31 23:59 UTC");
    }
}
