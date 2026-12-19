//! What the resources keep on the server: one SQLite file (`vimp.db` beside server.cfg) shared by every resource.
//!
//! - The resources' server KVP (`SetResourceKvp`...), one row per resource and key in `vimp_kvp`. Before 0.2.9-beta.2
//!   KVP existed only in the player's game.
//! - Their SQL (`VimpDbQuery`, and the `oxmysql` resource on top of it): FiveM's economy, garage and inventory
//!   resources are written for MySQL through oxmysql, so the common MySQL forms are turned into SQLite's
//!   (`translate`): `AUTO_INCREMENT`, `ENGINE=`, `KEY idx (...)` inside CREATE TABLE, `INSERT IGNORE`,
//!   `ON DUPLICATE KEY UPDATE ... VALUES(x)`, `enum(...)`, `current_timestamp()`, `COMMENT '...'`; and `NOW()`,
//!   `UNIX_TIMESTAMP()`, `CURDATE()` and `RAND()` are functions here.
//!
//! The queries run on the server's loop, one at a time: SQLite on a local disk answers in microseconds, and
//! nothing else writes the file (WAL, synchronous NORMAL: a crash of the machine may lose the last moment's writes,
//! never corrupt the file).
//!
//! What a resource's SQL may not do (`strict`, on unless `set vimp_db_strict 0`): only what reaches past the
//! database's own tables.
//! - ATTACH, DETACH and VACUUM (VACUUM INTO writes a copy anywhere): they open or write other files on the machine;
//! - `load_extension`, which runs code from a file;
//! - the `vimp_kvp` table, where every resource's KVP is (each reads its own through KVP), and
//!   `PRAGMA writable_schema`, which would get around that.
//!
//! Everything else is the server owner's call, as with MySQL: every resource shares the one database and may read
//! or change another's tables, a query may hold several statements (an install `.sql` with DROP, CREATE and
//! INSERT), and the other PRAGMAs work. A resource that pastes a player's text into its SQL is open to injection
//! here as anywhere: parameters (`?`, `@name`) are the answer.

use rusqlite::functions::FunctionFlags;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::types::{Value, ValueRef};
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub struct Db {
    conn: Connection,
    path: Option<PathBuf>,
    /// A resource's query is being prepared or run (the authorizer only judges those).
    scripts: Arc<AtomicBool>,
    /// What a resource's SQL may not do is refused (vimp_db_strict, on by default; see the top of this file).
    strict: Arc<AtomicBool>,
}

/// The table every resource's KVP is in: reached only through KVP, never by a resource's SQL.
const KVP_TABLE: &str = "vimp_kvp";
/// The one PRAGMA a resource's SQL may not use: with it sqlite_master can be rewritten, vimp_kvp's row included.
const DENIED_PRAGMA: &str = "writable_schema";
/// SQLite's default for ATTACHed databases (put back when strict is turned off).
const ATTACHED_DEFAULT: i32 = 10;
/// What SQLite says when the authorizer (or the ATTACH limit) refuses.
const DENIED: [&str; 4] = ["not authorized", "authorization denied", "is prohibited", "too many attached databases"];

/// Whether a resource's SQL may do this (strict): see the top of this file.
fn judge(ctx: &AuthContext) -> Authorization {
    let kvp = |t: &str| t.eq_ignore_ascii_case(KVP_TABLE);
    let deny = match ctx.action {
        AuthAction::Attach { .. } | AuthAction::Detach { .. } => true,
        AuthAction::Pragma { pragma_name, .. } => pragma_name.eq_ignore_ascii_case(DENIED_PRAGMA),
        AuthAction::Function { function_name } => function_name.eq_ignore_ascii_case("load_extension"),
        AuthAction::Read { table_name, .. }
        | AuthAction::Insert { table_name }
        | AuthAction::Update { table_name, .. }
        | AuthAction::Delete { table_name }
        | AuthAction::DropTable { table_name }
        | AuthAction::AlterTable { table_name, .. }
        | AuthAction::CreateIndex { table_name, .. }
        | AuthAction::DropIndex { table_name, .. }
        | AuthAction::CreateTrigger { table_name, .. }
        | AuthAction::DropTrigger { table_name, .. }
        // A TEMP trigger on vimp_kvp would fire inside the server's own KVP writes, which are not judged.
        | AuthAction::CreateTempTrigger { table_name, .. }
        | AuthAction::DropTempTrigger { table_name, .. }
        | AuthAction::Analyze { table_name }
        | AuthAction::CreateTable { table_name } => kvp(table_name),
        _ => false,
    };
    if deny {
        Authorization::Deny
    } else {
        Authorization::Allow
    }
}

/// The first words of a statement, upper case, past leading comments and blanks.
fn first_words(sql: &str, n: usize) -> Vec<String> {
    let mut s = sql;
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.split_once('\n').map(|x| x.1).unwrap_or("");
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = rest.split_once("*/").map(|x| x.1).unwrap_or("");
        } else {
            break;
        }
    }
    s.split(|c: char| c.is_whitespace() || c == '(' || c == '`' || c == '"')
        .filter(|w| !w.is_empty())
        .take(n)
        .map(|w| w.to_ascii_uppercase())
        .collect()
}

/// What a MySQL statement that SQLite has no use for becomes: None when it is simply left out (`SET NAMES`,
/// `USE db`, `CREATE DATABASE`, `LOCK TABLES`: the session and the database are VI:MP's), as install `.sql` files
/// open with them.
fn mysql_only(sql: &str) -> Option<Option<String>> {
    let w = first_words(sql, 3);
    let w: Vec<&str> = w.iter().map(String::as_str).collect();
    match w.as_slice() {
        ["SET", ..] => {
            // SET FOREIGN_KEY_CHECKS = 0 is SQLite's PRAGMA foreign_keys = 0; the other session settings go.
            let flat: String = sql.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_uppercase();
            Some(match flat.strip_prefix("SETFOREIGN_KEY_CHECKS=") {
                Some("0") => Some("PRAGMA foreign_keys = 0".into()),
                Some("1") => Some("PRAGMA foreign_keys = 1".into()),
                _ => None,
            })
        }
        ["USE", ..] | ["CREATE", "DATABASE" | "SCHEMA", ..] | ["LOCK" | "UNLOCK", "TABLES", ..] => Some(None),
        ["START", "TRANSACTION", ..] => Some(Some("BEGIN".into())),
        _ => None,
    }
}

/// A query's parameters: `?` take the list in order; `@name`, `:name` and `$name` take the map, by the name with
/// its sign or without it (oxmysql accepts both `{ ['@id'] = 1 }` and `{ id = 1 }`).
#[derive(Debug, Default, Clone)]
pub struct Params {
    pub list: Vec<Value>,
    pub named: HashMap<String, Value>,
}

/// One cell of a row as the scripts see it.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Text(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// A statement that returns rows (SELECT, PRAGMA, ... RETURNING): each row as (column, cell).
    Rows(Vec<Vec<(String, Cell)>>),
    /// Anything else: rows changed and the last inserted id (0: none).
    Done { affected: u64, insert_id: i64 },
}

impl Db {
    /// The file at `path`, made if missing; None: in memory (nothing is kept past the server's run).
    pub fn open(path: Option<&Path>) -> Result<Db, String> {
        let conn = match path {
            Some(p) => {
                if let Some(d) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
                    std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
                }
                Connection::open(p).map_err(|e| format!("{}: {e}", p.display()))?
            }
            None => Connection::open_in_memory().map_err(|e| e.to_string())?,
        };
        let e = |e: rusqlite::Error| e.to_string();
        if path.is_some() {
            conn.pragma_update(None, "journal_mode", "WAL").map_err(e)?;
            conn.pragma_update(None, "synchronous", "NORMAL").map_err(e)?;
        }
        conn.pragma_update(None, "foreign_keys", "ON").map_err(e)?;
        conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(e)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS vimp_kvp (resource TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, \
             PRIMARY KEY (resource, key)) WITHOUT ROWID",
        )
        .map_err(e)?;
        mysql_functions(&conn).map_err(e)?;
        let (scripts, strict) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(true)));
        let mut conn = conn;
        let (sc, st) = (scripts.clone(), strict.clone());
        conn.authorizer(Some(move |ctx: AuthContext| {
            if sc.load(Ordering::Relaxed) && st.load(Ordering::Relaxed) {
                judge(&ctx)
            } else {
                Authorization::Allow
            }
        }))
        .map_err(e)?;
        // No other database file at all (ATTACH, and VACUUM, which attaches one), whoever asks.
        conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0).map_err(e)?;
        Ok(Db { conn, path: path.map(|p| p.to_path_buf()), scripts, strict })
    }

    /// vimp_db_strict: whether what a resource's SQL may not do is refused (on by default).
    pub fn set_strict(&self, on: bool) {
        self.strict.store(on, Ordering::Relaxed);
        let _ = self.conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, if on { 0 } else { ATTACHED_DEFAULT });
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn kvp_set(&self, resource: &str, key: &str, value: Option<&str>) -> Result<(), String> {
        let r = match value {
            Some(v) => self.conn.execute(
                "INSERT INTO vimp_kvp (resource, key, value) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (resource, key) DO UPDATE SET value = excluded.value",
                (resource, key, v),
            ),
            None => self.conn.execute("DELETE FROM vimp_kvp WHERE resource = ?1 AND key = ?2", (resource, key)),
        };
        r.map(|_| ()).map_err(|e| e.to_string())
    }

    pub fn kvp_get(&self, resource: &str, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT value FROM vimp_kvp WHERE resource = ?1 AND key = ?2", (resource, key), |r| r.get(0))
            .ok()
    }

    /// The resource's keys that start with `prefix`, in order.
    pub fn kvp_keys(&self, resource: &str, prefix: &str) -> Vec<String> {
        let Ok(mut st) = self.conn.prepare("SELECT key FROM vimp_kvp WHERE resource = ?1 ORDER BY key") else { return Vec::new() };
        let Ok(rows) = st.query_map([resource], |r| r.get::<_, String>(0)) else { return Vec::new() };
        rows.flatten().filter(|k| k.starts_with(prefix)).collect()
    }

    /// Runs `sql` (MySQL's forms turned into SQLite's). Several statements may be given (an install `.sql`):
    /// they take no parameters, and the answer is the last one's.
    pub fn query(&self, sql: &str, params: &Params) -> Result<Outcome, String> {
        let outside = self.conn.is_autocommit();
        self.scripts.store(true, Ordering::Relaxed);
        let out = self.query_inner(sql, params);
        self.scripts.store(false, Ordering::Relaxed);
        // A query that opened a transaction and failed before its COMMIT leaves none open behind it.
        if out.is_err() && outside && !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        out.map_err(|e| {
            if DENIED.iter().any(|d| e.contains(d)) {
                format!("{e}: VI:MP refuses ATTACH, DETACH, VACUUM, load_extension, PRAGMA writable_schema and the vimp_kvp table in a resource's SQL (set vimp_db_strict 0 in server.cfg to allow them)")
            } else {
                e
            }
        })
    }

    fn query_inner(&self, sql: &str, params: &Params) -> Result<Outcome, String> {
        let stmts = translate(sql);
        let users = stmts.iter().filter(|s| !s.1).count();
        if users > 1 && (!params.list.is_empty() || !params.named.is_empty()) {
            return Err("parameters with several statements: send them one by one".into());
        }
        let mut last = Outcome::Done { affected: 0, insert_id: 0 };
        let none = Params::default();
        for (s, generated) in &stmts {
            let out = self.one(s, if *generated || users > 1 { &none } else { params })?;
            if !generated {
                last = out;
            }
        }
        Ok(last)
    }

    /// Runs each (sql, params) in one transaction: all of them or none. Err: the first failure, and nothing kept.
    pub fn transaction(&self, queries: &[(String, Params)]) -> Result<(), String> {
        self.conn.execute_batch("BEGIN").map_err(|e| e.to_string())?;
        for (sql, p) in queries {
            if let Err(e) = self.query(sql, p) {
                let _ = self.conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        self.conn.execute_batch("COMMIT").map_err(|e| e.to_string())
    }

    fn one(&self, sql: &str, params: &Params) -> Result<Outcome, String> {
        let mut st = self.conn.prepare(sql).map_err(|e| e.to_string())?;
        let mut next = 0;
        for i in 1..=st.parameter_count() {
            let v = match st.parameter_name(i) {
                None => {
                    next += 1;
                    params.list.get(next - 1).cloned()
                }
                Some(name) => {
                    let bare = &name[1..];
                    params
                        .named
                        .get(name)
                        .or_else(|| params.named.get(bare))
                        // `?1`: the list, by number.
                        .cloned()
                        .or_else(|| bare.parse::<usize>().ok().and_then(|n| params.list.get(n.wrapping_sub(1)).cloned()))
                }
            };
            st.raw_bind_parameter(i, v.unwrap_or(Value::Null)).map_err(|e| e.to_string())?;
        }
        if st.column_count() == 0 {
            let affected = st.raw_execute().map_err(|e| e.to_string())? as u64;
            let insert_id = if affected > 0 && sql.trim_start().get(..6).is_some_and(|w| w.eq_ignore_ascii_case("insert") || w.eq_ignore_ascii_case("replac")) {
                self.conn.last_insert_rowid()
            } else {
                0
            };
            return Ok(Outcome::Done { affected, insert_id });
        }
        let cols: Vec<(String, String)> =
            st.columns().map(|c| (c.name().to_string(), c.decl_type().unwrap_or("").to_ascii_lowercase())).collect();
        let mut rows = st.raw_query();
        let mut out = Vec::new();
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            let mut row = Vec::with_capacity(cols.len());
            for (i, (name, decl)) in cols.iter().enumerate() {
                let v = r.get_ref(i).map_err(|e| e.to_string())?;
                row.push((name.clone(), cell(v, decl)));
            }
            out.push(row);
        }
        Ok(Outcome::Rows(out))
    }
}

/// A value as oxmysql gives it: `tinyint(1)` and `boolean` columns as booleans, DATE, DATETIME and TIMESTAMP as
/// milliseconds since 1970 (UTC), the rest as they are.
fn cell(v: ValueRef, decl: &str) -> Cell {
    let boolish = decl.starts_with("tinyint(1)") || decl.starts_with("bool");
    let dateish = decl.starts_with("date") || decl.starts_with("timestamp");
    match v {
        ValueRef::Null => Cell::Null,
        ValueRef::Integer(i) if boolish => Cell::Bool(i != 0),
        ValueRef::Integer(i) => Cell::Int(i),
        ValueRef::Real(f) => Cell::Real(f),
        ValueRef::Text(t) if dateish => match std::str::from_utf8(t).ok().and_then(date_ms) {
            Some(ms) => Cell::Int(ms),
            None => Cell::Text(t.to_vec()),
        },
        ValueRef::Text(t) | ValueRef::Blob(t) => Cell::Text(t.to_vec()),
    }
}

/// "2026-12-13", "2026-12-13 04:05:06" or "2026-12-13T04:05:06.5" (UTC) as milliseconds since 1970.
pub fn date_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let (d, t) = match s.find([' ', 'T']) {
        Some(i) => (&s[..i], s[i + 1..].trim_end_matches('Z')),
        None => (s, ""),
    };
    let mut p = d.split('-');
    let (y, m, dd): (i64, i64, i64) = (p.next()?.parse().ok()?, p.next()?.parse().ok()?, p.next()?.parse().ok()?);
    if p.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&dd) {
        return None;
    }
    let mut secs = 0.0;
    if !t.is_empty() {
        let mut q = t.split(':');
        let h: f64 = q.next()?.parse().ok()?;
        let mi: f64 = q.next().unwrap_or("0").parse().ok()?;
        let se: f64 = q.next().unwrap_or("0").parse().ok()?;
        secs = h * 3600.0 + mi * 60.0 + se;
    }
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + dd - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86_400_000 + (secs * 1000.0).round() as i64)
}

fn mysql_functions(c: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8;
    c.create_scalar_function("now", 0, flags, |_| Ok(utc_text(false)))?;
    c.create_scalar_function("curdate", 0, flags, |_| Ok(utc_text(true)))?;
    c.create_scalar_function("unix_timestamp", 0, flags, |_| Ok(unix_now() as i64))?;
    c.create_scalar_function("unix_timestamp", 1, flags | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        Ok(match ctx.get_raw(0) {
            ValueRef::Text(t) => std::str::from_utf8(t).ok().and_then(date_ms).map(|ms| ms / 1000),
            ValueRef::Integer(i) => Some(i),
            _ => None,
        })
    })?;
    c.create_scalar_function("rand", 0, flags, |_| {
        // Good enough for "ORDER BY RAND()": the clock's nanoseconds, mixed.
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
        let mut x = n ^ 0x9E37_79B9_7F4A_7C15;
        x ^= x >> 33;
        x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        x ^= x >> 33;
        Ok((x >> 11) as f64 / (1u64 << 53) as f64)
    })?;
    Ok(())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Now in UTC as SQLite's CURRENT_TIMESTAMP writes it (or only the date).
fn utc_text(date_only: bool) -> String {
    let s = unix_now() as i64;
    let (days, rem) = (s.div_euclid(86400), s.rem_euclid(86400));
    // civil_from_days
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    if date_only {
        format!("{y:04}-{m:02}-{d:02}")
    } else {
        format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", rem / 3600, rem / 60 % 60, rem % 60)
    }
}

// ---- MySQL to SQLite ---------------------------------------------------------------------------------------------

/// A piece of a statement: code, or a quoted string / identifier left as it is.
#[derive(Debug, Clone)]
enum Piece {
    Code(String),
    Quoted(String),
}

fn pieces(sql: &str) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut code = String::new();
    let mut it = sql.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\'' || c == '"' || c == '`' {
            if !code.is_empty() {
                out.push(Piece::Code(std::mem::take(&mut code)));
            }
            let mut q = String::from(c);
            while let Some(d) = it.next() {
                q.push(d);
                if d == '\\' && c != '`' {
                    if let Some(e) = it.next() {
                        q.push(e);
                    }
                } else if d == c {
                    if it.peek() == Some(&c) {
                        q.push(it.next().unwrap());
                    } else {
                        break;
                    }
                }
            }
            // MySQL's \' inside a string is SQLite's ''.
            if c == '\'' {
                q = q.replace("\\'", "''");
            }
            out.push(Piece::Quoted(q));
        } else if (c == '-' && it.peek() == Some(&'-')) || c == '#' {
            // A comment to the end of the line goes (MySQL's `#` too), with any `;` in it.
            for d in it.by_ref() {
                if d == '\n' {
                    code.push('\n');
                    break;
                }
            }
        } else if c == '/' && it.peek() == Some(&'*') {
            // And a /* block */, MySQL's /*!40101 ... */ included.
            it.next();
            let mut last = ' ';
            for d in it.by_ref() {
                if last == '*' && d == '/' {
                    break;
                }
                last = d;
            }
            code.push(' ');
        } else {
            code.push(c);
        }
    }
    if !code.is_empty() {
        out.push(Piece::Code(code));
    }
    out
}

fn join(p: &[Piece]) -> String {
    p.iter().map(|x| match x { Piece::Code(s) | Piece::Quoted(s) => s.as_str() }).collect()
}

/// Whether `parts` (a statement so far, split at its `;`) is a CREATE TRIGGER whose BEGIN ... END is still open:
/// a `;` there is inside its body, not the end of it. SQLite's own sqlite3_complete says, asked only after a part
/// that is `END` (the only way a trigger can end), so a long body is not read again at each `;`.
fn open_trigger(parts: &[Vec<Piece>]) -> bool {
    let w = first_words(&join(&parts[0]), 3);
    let w: Vec<&str> = w.iter().map(String::as_str).collect();
    if !matches!(w.as_slice(), ["CREATE", "TRIGGER", ..] | ["CREATE", "TEMP" | "TEMPORARY", "TRIGGER"]) {
        return false;
    }
    if parts.len() == 1 || !join(&parts[parts.len() - 1]).trim().eq_ignore_ascii_case("END") {
        return true;
    }
    let sql = parts.iter().map(|p| join(p)).collect::<Vec<_>>().join(";");
    let Ok(c) = std::ffi::CString::new(format!("{sql};")) else { return false };
    // SAFETY: a NUL-terminated string that lives through the call; sqlite3_complete only reads it.
    unsafe { rusqlite::ffi::sqlite3_complete(c.as_ptr()) == 0 }
}

/// The statements of `sql`, turned into SQLite's; each with true when it was made here (an index of a
/// CREATE TABLE's `KEY` line), not written by the script.
pub fn translate(sql: &str) -> Vec<(String, bool)> {
    // Each statement as its parts between `;`: one, or a trigger's head and the statements of its body.
    let mut stmts: Vec<Vec<Vec<Piece>>> = vec![vec![Vec::new()]];
    for p in pieces(sql) {
        match p {
            Piece::Code(s) => {
                let mut parts = s.split(';').peekable();
                while let Some(part) = parts.next() {
                    let st = stmts.last_mut().unwrap();
                    st.last_mut().unwrap().push(Piece::Code(part.to_string()));
                    if parts.peek().is_some() {
                        if open_trigger(st) {
                            st.push(Vec::new());
                        } else {
                            stmts.push(vec![Vec::new()]);
                        }
                    }
                }
            }
            q => stmts.last_mut().unwrap().last_mut().unwrap().push(q),
        }
    }
    let mut out = Vec::new();
    for mut s in stmts {
        s.retain(|p| !join(p).trim().is_empty());
        if s.is_empty() {
            continue;
        }
        // A trigger: each statement of its body is turned into SQLite's as it would be on its own.
        let (main, extra) = if s.len() == 1 {
            statement(s.pop().unwrap())
        } else {
            (s.into_iter().map(|p| statement(p).0).collect::<Vec<_>>().join("; "), Vec::new())
        };
        let main = match mysql_only(&main) {
            Some(None) => continue,
            Some(Some(other)) => other,
            None => main,
        };
        out.push((main, false));
        out.extend(extra.into_iter().map(|e| (e, true)));
    }
    out
}

fn word_at(s: &str, i: usize, w: &str) -> bool {
    let Some(candidate) = s.get(i..).and_then(|tail| tail.get(..w.len())) else {
        return false;
    };
    let b = s.as_bytes();
    candidate.eq_ignore_ascii_case(w)
        && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
        && b.get(i + w.len())
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_'))
}

fn find_word(s: &str, w: &str, from: usize) -> Option<usize> {
    (from..s.len()).find(|&i| s.is_char_boundary(i) && word_at(s, i, w))
}

/// Replaces the word sequence `from` (words split by any whitespace) with `to`, in code only.
fn replace_words(code: &str, from: &[&str], to: &str) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < code.len() {
        if code.is_char_boundary(i) && word_at(code, i, from[0]) {
            let mut j = i + from[0].len();
            let mut ok = true;
            for w in &from[1..] {
                let k = j + code[j..].len() - code[j..].trim_start().len();
                if k == j || !word_at(code, k, w) {
                    ok = false;
                    break;
                }
                j = k + w.len();
            }
            if ok {
                out.push_str(to);
                i = j;
                continue;
            }
        }
        let c = code[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Takes out `word [=] value` (a table option such as ENGINE=InnoDB): the value is one word or number.
fn drop_option(code: &str, word: &str) -> String {
    let mut s = code.to_string();
    let mut from = 0;
    while let Some(i) = find_word(&s, word, from) {
        let mut j = i + word.len();
        let rest = &s[j..];
        let t = rest.trim_start();
        j += rest.len() - t.len();
        let mut had_eq = false;
        if t.starts_with('=') {
            had_eq = true;
            j += 1;
            let r2 = &s[j..];
            j += r2.len() - r2.trim_start().len();
        }
        let end = j + s[j..].find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(s.len() - j);
        // COLLATE needs a value; DEFAULT CHARSET too. A bare word with nothing after is left.
        if end == j && !had_eq {
            from = i + word.len();
            continue;
        }
        s.replace_range(i..end, "");
        from = i;
    }
    s
}

/// One statement: the code pieces changed, the quoted ones kept; plus the CREATE INDEX statements its
/// `KEY` lines become.
fn statement(p: Vec<Piece>) -> (String, Vec<String>) {
    // Code-only edits, piece by piece.
    let mut p: Vec<Piece> = p
        .into_iter()
        .map(|x| match x {
            Piece::Code(c) => {
                let mut c = c;
                for w in ["ENGINE", "AUTO_INCREMENT", "ROW_FORMAT"] {
                    // As a table option only (AUTO_INCREMENT=5); the column attribute is handled below.
                    c = drop_eq_option(&c, w);
                }
                for w in [&["DEFAULT", "CHARSET"][..], &["DEFAULT", "CHARACTER", "SET"], &["CHARACTER", "SET"], &["CHARSET"], &["COLLATE"]] {
                    c = drop_words_option(&c, w);
                }
                c = replace_words(&c, &["INSERT", "IGNORE"], "INSERT OR IGNORE");
                c = replace_words(&c, &["ON", "DUPLICATE", "KEY", "UPDATE"], "ON CONFLICT DO UPDATE SET");
                c = replace_words(&c, &["ON", "UPDATE", "CURRENT_TIMESTAMP"], "");
                c = replace_words(&c, &["USING", "BTREE"], "");
                c = replace_words(&c, &["USING", "HASH"], "");
                c = replace_words(&c, &["UNSIGNED"], "");
                c = replace_words(&c, &["ZEROFILL"], "");
                c = replace_call(&c, "current_timestamp", "CURRENT_TIMESTAMP");
                Piece::Code(c)
            }
            q => q,
        })
        .collect();
    // COMMENT 'text' (a column's or the table's) goes, with its string.
    let mut i = 0;
    while i < p.len() {
        if let Piece::Code(c) = &p[i] {
            let t = c.trim_end();
            let cut = t.len().checked_sub(7).filter(|&k| t.is_char_boundary(k) && word_at(t, k, "COMMENT"));
            let cut = cut.or_else(|| {
                // COMMENT = 'x'
                let t2 = t.trim_end_matches('=').trim_end();
                t2.len().checked_sub(7).filter(|&k| t2.is_char_boundary(k) && word_at(t2, k, "COMMENT"))
            });
            if let (Some(k), Some(Piece::Quoted(q))) = (cut, p.get(i + 1)) {
                if q.starts_with('\'') {
                    let keep = c[..k].to_string();
                    p[i] = Piece::Code(keep);
                    p.remove(i + 1);
                    continue;
                }
            }
        }
        i += 1;
    }
    // ON CONFLICT DO UPDATE SET a = VALUES(a): VALUES(x) is excluded.x after it.
    let mut after_conflict = false;
    for x in p.iter_mut() {
        if let Piece::Code(c) = x {
            if let Some(k) = c.to_ascii_uppercase().find("ON CONFLICT DO UPDATE SET") {
                let (head, tail) = c.split_at(k);
                let changed = format!("{head}{}", values_to_excluded(tail));
                *c = changed;
                after_conflict = true;
            } else if after_conflict {
                let changed = values_to_excluded(c);
                *c = changed;
            }
        }
    }
    let mut sql = join(&p);
    let mut extra = Vec::new();
    // CREATE TABLE: its columns and keys.
    let up = sql.to_ascii_uppercase();
    if let (Some(ct), Some(open)) = (find_word(&up, "CREATE", 0).filter(|&i| up[i..].trim_start_matches("CREATE").trim_start().starts_with("TABLE")), up.find('(')) {
        let _ = ct;
        if let Some(close) = matching(&sql, open) {
            let table = table_name(&sql[..open]);
            let body = &sql[open + 1..close];
            let mut items = Vec::new();
            for item in split_top(body) {
                let t = item.trim();
                let tu = t.to_ascii_uppercase();
                let starts = |w: &str| tu.starts_with(w) && tu[w.len()..].starts_with(|c: char| c.is_whitespace() || c == '(' || c == '`');
                if starts("KEY") || starts("INDEX") || starts("FULLTEXT") || starts("SPATIAL") {
                    // An index of MySQL's CREATE TABLE: a CREATE INDEX of its own after it.
                    if let (Some(a), Some(name)) = (t.find('('), table.as_ref()) {
                        if let Some(b) = matching(t, a) {
                            let head = t[..a].split_whitespace().find(|w| !matches!(w.to_ascii_uppercase().as_str(), "KEY" | "INDEX" | "FULLTEXT" | "SPATIAL"));
                            let idx = head.map(|h| h.trim_matches('`').to_string()).unwrap_or_else(|| format!("i{}", extra.len()));
                            let bare = name.trim_matches(|c| c == '`' || c == '"');
                            extra.push(format!("CREATE INDEX IF NOT EXISTS \"{bare}_{idx}\" ON {name} {}", strip_prefix_lengths(&t[a..=b])));
                        }
                    }
                    continue;
                }
                if (tu.starts_with("UNIQUE KEY") || tu.starts_with("UNIQUE INDEX")) && t.contains('(') {
                    let a = t.find('(').unwrap();
                    items.push(format!("UNIQUE {}", strip_prefix_lengths(&t[a..])));
                    continue;
                }
                if tu.starts_with("PRIMARY KEY") {
                    items.push(strip_prefix_lengths(t));
                    continue;
                }
                items.push(column(t));
            }
            sql = format!("{}({}){}", &sql[..open], items.join(",\n  "), &sql[close + 1..]);
        }
    }
    (sql.trim().to_string(), extra)
}

/// `ENGINE=InnoDB`, `AUTO_INCREMENT=5`: only with the `=`.
fn drop_eq_option(code: &str, word: &str) -> String {
    let mut s = code.to_string();
    let mut from = 0;
    while let Some(i) = find_word(&s, word, from) {
        let after = &s[i + word.len()..];
        let t = after.trim_start();
        if !t.starts_with('=') {
            from = i + word.len();
            continue;
        }
        let mut j = i + word.len() + (after.len() - t.len()) + 1;
        let r = &s[j..];
        j += r.len() - r.trim_start().len();
        let end = j + s[j..].find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(s.len() - j);
        s.replace_range(i..end, "");
        from = i;
    }
    s
}

/// `DEFAULT CHARSET=utf8mb4`, `CHARACTER SET utf8mb4`, `COLLATE utf8mb4_general_ci`: the words and their value.
fn drop_words_option(code: &str, words: &[&str]) -> String {
    let marker = "\u{1}";
    let s = replace_words(code, words, marker);
    if s == code {
        return s;
    }
    drop_option(&s.replace(marker, "VIMPOPT"), "VIMPOPT")
}

/// `name()` as `to` (no parentheses): `current_timestamp()` is SQLite's `CURRENT_TIMESTAMP`.
fn replace_call(code: &str, name: &str, to: &str) -> String {
    let mut s = code.to_string();
    let mut from = 0;
    while let Some(i) = find_word(&s, name, from) {
        let after = &s[i + name.len()..];
        let t = after.trim_start();
        if t.starts_with('(') && t[1..].trim_start().starts_with(')') {
            let close = i + name.len() + (after.len() - t.len()) + 1 + t[1..].find(')').unwrap() + 1;
            s.replace_range(i..close, to);
            from = i + to.len();
        } else {
            from = i + name.len();
        }
    }
    s
}

fn values_to_excluded(code: &str) -> String {
    let mut s = code.to_string();
    let mut from = 0;
    while let Some(i) = find_word(&s, "VALUES", from) {
        let after = &s[i + 6..];
        let t = after.trim_start();
        if let Some(rest) = t.strip_prefix('(') {
            if let Some(end) = rest.find(')') {
                let col = rest[..end].trim().to_string();
                if !col.is_empty() && !col.contains(',') {
                    let stop = i + 6 + (after.len() - t.len()) + 1 + end + 1;
                    let rep = format!("excluded.{col}");
                    s.replace_range(i..stop, &rep);
                    from = i + rep.len();
                    continue;
                }
            }
        }
        from = i + 6;
    }
    s
}

/// The index of the `)` that closes the `(` at `open` (outside quotes: this runs on code with quotes kept).
fn matching(s: &str, open: usize) -> Option<usize> {
    let mut depth = 0;
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices().skip_while(|(i, _)| *i < open) {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => quote = Some(c),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// The items of a CREATE TABLE's body, split at the commas outside parentheses and quotes.
fn split_top(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0;
    let mut quote: Option<char> = None;
    for c in body.chars() {
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => {
                quote = Some(c);
                cur.push(c);
            }
            '(' => {
                depth += 1;
                cur.push(c);
            }
            ')' => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth == 0 => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// The table's name as written after CREATE TABLE [IF NOT EXISTS].
fn table_name(head: &str) -> Option<String> {
    let w: Vec<&str> = head.split_whitespace().collect();
    let last = w.last()?;
    (!last.eq_ignore_ascii_case("TABLE") && !last.eq_ignore_ascii_case("EXISTS")).then(|| last.to_string())
}

/// `(name(50), x)` as `(name, x)`: SQLite indexes whole columns.
fn strip_prefix_lengths(s: &str) -> String {
    let mut out = String::new();
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < b.len() {
        if b[i] == '(' && i > 0 && (b[i - 1].is_alphanumeric() || b[i - 1] == '`' || b[i - 1] == '_') {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j < b.len() && b[j] == ')' {
                i = j + 1;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// One column: AUTO_INCREMENT makes it SQLite's INTEGER (the row id: it counts up by itself), enum(...) and set(...)
/// are TEXT.
fn column(t: &str) -> String {
    let mut c = t.to_string();
    // enum('a','b') / set(...) as TEXT
    for w in ["enum", "set"] {
        if let Some(i) = find_word(&c, w, 0) {
            let after = &c[i + w.len()..];
            if after.trim_start().starts_with('(') {
                let open = i + w.len() + (after.len() - after.trim_start().len());
                if let Some(close) = matching(&c, open) {
                    c.replace_range(i..=close, "TEXT");
                }
            }
        }
    }
    if let Some(i) = find_word(&c, "AUTO_INCREMENT", 0) {
        c.replace_range(i..i + "AUTO_INCREMENT".len(), "");
        // The type is the word after the name (with its length, if any).
        let name_end = if c.trim_start().starts_with(['`', '"']) {
            let q = c.trim_start().chars().next().unwrap();
            let lead = c.len() - c.trim_start().len();
            lead + 1 + c[lead + 1..].find(q).map(|k| k + 1).unwrap_or(0)
        } else {
            let lead = c.len() - c.trim_start().len();
            lead + c[lead..].find(char::is_whitespace).unwrap_or(c.len() - lead)
        };
        let rest = &c[name_end..];
        let ts = name_end + (rest.len() - rest.trim_start().len());
        let mut te = ts + c[ts..].find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_')).unwrap_or(c.len() - ts);
        if c[te..].starts_with('(') {
            if let Some(k) = c[te..].find(')') {
                te += k + 1;
            }
        }
        c.replace_range(ts..te, "INTEGER");
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(sql: &str) -> String {
        translate(sql).into_iter().map(|s| s.0).collect::<Vec<_>>().join(";\n")
    }

    #[test]
    fn an_esx_table_becomes_sqlite() {
        let sql = "CREATE TABLE IF NOT EXISTS `users` (\n  `id` int(11) NOT NULL AUTO_INCREMENT,\n  `identifier` varchar(60) NOT NULL COMMENT 'license',\n  `money` int(11) unsigned DEFAULT 0,\n  `job` enum('unemployed','police') DEFAULT 'unemployed',\n  `is_dead` tinyint(1) DEFAULT 0,\n  `created` timestamp NOT NULL DEFAULT current_timestamp() ON UPDATE CURRENT_TIMESTAMP,\n  PRIMARY KEY (`id`) USING BTREE,\n  UNIQUE KEY `identifier` (`identifier`),\n  KEY `job` (`job`(20))\n) ENGINE=InnoDB AUTO_INCREMENT=5 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_general_ci;";
        let db = Db::open(None).unwrap();
        db.query(sql, &Params::default()).unwrap_or_else(|e| panic!("{e}\n{}", one(sql)));
        let ins = |who: &str| {
            let p = Params { named: HashMap::from([("@id".into(), Value::Text(who.into()))]), ..Default::default() };
            db.query("INSERT INTO users (identifier, money) VALUES (@id, 100)", &p).unwrap()
        };
        assert_eq!(ins("license:a"), Outcome::Done { affected: 1, insert_id: 1 });
        assert_eq!(ins("license:b"), Outcome::Done { affected: 1, insert_id: 2 });
        // The unique key holds; INSERT IGNORE passes over it.
        assert!(db.query("INSERT INTO users (identifier) VALUES ('license:a')", &Params::default()).is_err());
        assert_eq!(
            db.query("INSERT IGNORE INTO users (identifier) VALUES ('license:a')", &Params::default()).unwrap(),
            Outcome::Done { affected: 0, insert_id: 0 }
        );
        // ON DUPLICATE KEY UPDATE with VALUES().
        db.query(
            "INSERT INTO users (identifier, money) VALUES (?, ?) ON DUPLICATE KEY UPDATE money = VALUES(money)",
            &Params { list: vec![Value::Text("license:a".into()), Value::Integer(250)], ..Default::default() },
        )
        .unwrap();
        let Outcome::Rows(r) = db.query("SELECT money, is_dead, created FROM users WHERE id = 1", &Params::default()).unwrap() else {
            panic!()
        };
        assert_eq!(r[0][0], ("money".into(), Cell::Int(250)));
        assert_eq!(r[0][1], ("is_dead".into(), Cell::Bool(false)));
        assert!(matches!(r[0][2].1, Cell::Int(ms) if ms > 1_700_000_000_000), "{:?}", r[0][2]);
        // The KEY line became an index.
        let Outcome::Rows(ix) = db.query("SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'users_job'", &Params::default()).unwrap() else {
            panic!()
        };
        assert_eq!(ix.len(), 1);
    }

    #[test]
    fn strings_are_left_alone() {
        let s = one("INSERT INTO t (a) VALUES ('ENGINE=InnoDB; INSERT IGNORE it''s'), ('x\\'y')");
        assert!(s.contains("'ENGINE=InnoDB; INSERT IGNORE it''s'"), "{s}");
        assert!(s.contains("'x''y'"), "{s}");
        assert_eq!(translate("SELECT 1; SELECT 2;").len(), 2);
    }

    #[test]
    fn parameters_by_name_with_or_without_the_sign_and_by_place() {
        let db = Db::open(None).unwrap();
        db.query("CREATE TABLE t (a, b)", &Params::default()).unwrap();
        let named = Params { named: HashMap::from([("a".into(), Value::Integer(1)), ("@b".into(), Value::Text("x".into()))]), ..Default::default() };
        db.query("INSERT INTO t VALUES (@a, @b)", &named).unwrap();
        db.query("INSERT INTO t VALUES (?, ?)", &Params { list: vec![Value::Integer(2)], ..Default::default() }).unwrap();
        let Outcome::Rows(r) = db.query("SELECT a, b FROM t ORDER BY a", &Params::default()).unwrap() else { panic!() };
        assert_eq!(r[0], vec![("a".into(), Cell::Int(1)), ("b".into(), Cell::Text(b"x".to_vec()))]);
        assert_eq!(r[1][1].1, Cell::Null);
    }

    fn err(db: &Db, sql: &str) -> String {
        db.query(sql, &Params::default()).expect_err(sql)
    }

    #[test]
    fn a_resource_keeps_its_schema_and_queries() {
        let db = Db::open(None).unwrap();
        // A schema in one query, as resources ship them.
        db.query(
            "-- ESX\nCREATE TABLE IF NOT EXISTS users (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(50), money INT DEFAULT 0, KEY idx_name (name));\n\
             CREATE INDEX IF NOT EXISTS users_money ON users (money);\nALTER TABLE users ADD COLUMN job VARCHAR(20);",
            &Params::default(),
        )
        .unwrap();
        let p = Params { list: vec![Value::Text("Ana'; DROP TABLE users; --".into())], ..Default::default() };
        db.query("INSERT INTO users (name) VALUES (?)", &p).unwrap();
        assert!(matches!(db.query("SELECT name FROM users", &Params::default()).unwrap(), Outcome::Rows(r) if r.len() == 1));
        // PRAGMAs are the owner's call.
        assert!(matches!(db.query("PRAGMA table_info(users)", &Params::default()).unwrap(), Outcome::Rows(r) if r.len() == 4));
        db.query("PRAGMA user_version = 3", &Params::default()).unwrap();
        db.query("PRAGMA foreign_keys = OFF", &Params::default()).unwrap();
        db.query("PRAGMA foreign_keys = ON", &Params::default()).unwrap();
        assert!(matches!(db.query("PRAGMA database_list", &Params::default()).unwrap(), Outcome::Rows(_)));
        // Its own transaction.
        db.transaction(&[("UPDATE users SET money = 5".into(), Params::default()), ("DELETE FROM users WHERE money > 9".into(), Params::default())]).unwrap();
    }

    fn count(db: &Db, table: &str) -> i64 {
        let Outcome::Rows(r) = db.query(&format!("SELECT COUNT(*) AS n FROM {table}"), &Params::default()).unwrap() else { panic!() };
        let Cell::Int(n) = r[0][0].1 else { panic!() };
        n
    }

    /// What FiveM resources ship as their install `.sql`, each sent as one query.
    #[test]
    fn install_sql_files_run_whole() {
        let db = Db::open(None).unwrap();
        // DROP, CREATE and INSERT together, with `;` inside comments and a string.
        db.query(
            "-- jobs; the default ones\n\
             DROP TABLE IF EXISTS `jobs`;\n\
             CREATE TABLE `jobs` (\n  `name` varchar(50) NOT NULL, /* key; unique */\n  `label` varchar(50) DEFAULT NULL,\n  PRIMARY KEY (`name`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;\n\
             # seed; two rows\n\
             INSERT INTO `jobs` (`name`, `label`) VALUES ('unemployed', 'Unemployed; none'), ('police', 'LSPD');\n",
            &Params::default(),
        )
        .unwrap();
        assert_eq!(count(&db, "jobs"), 2);
        // Run again (a resource restart): the DROP makes it start over.
        db.query("DROP TABLE IF EXISTS jobs; CREATE TABLE jobs (name TEXT PRIMARY KEY); INSERT INTO jobs VALUES ('a')", &Params::default()).unwrap();
        assert_eq!(count(&db, "jobs"), 1);
        // A phpMyAdmin / HeidiSQL dump's opening and closing lines.
        db.query(
            "/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */;\n\
             SET NAMES utf8mb4;\nSET FOREIGN_KEY_CHECKS = 0;\nSET SQL_MODE = \"NO_AUTO_VALUE_ON_ZERO\";\nSET time_zone = \"+00:00\";\n\
             CREATE DATABASE IF NOT EXISTS `es_extended` /*!40100 DEFAULT CHARACTER SET utf8mb4 */;\nUSE `es_extended`;\n\
             START TRANSACTION;\n\
             CREATE TABLE IF NOT EXISTS `owned_vehicles` (`plate` varchar(12) NOT NULL, `owner` varchar(60) DEFAULT NULL, PRIMARY KEY (`plate`), KEY `owner` (`owner`));\n\
             INSERT IGNORE INTO `owned_vehicles` VALUES ('VIMP 01', 'license:a');\n\
             ALTER TABLE `owned_vehicles` ADD COLUMN `stored` tinyint(1) NOT NULL DEFAULT 0;\n\
             UPDATE `owned_vehicles` SET `stored` = 1;\n\
             COMMIT;\nSET FOREIGN_KEY_CHECKS = 1;\n",
            &Params::default(),
        )
        .unwrap();
        assert_eq!(count(&db, "owned_vehicles"), 1);
        assert!(db.conn.is_autocommit());
        // SQLite's own.
        db.query("PRAGMA foreign_keys = OFF; DROP TABLE IF EXISTS jobs; CREATE TABLE jobs (name TEXT); PRAGMA foreign_keys = ON;", &Params::default()).unwrap();
        // One that fails halfway inside its own transaction leaves none open, and nothing of it.
        let e = err(&db, "START TRANSACTION; INSERT INTO jobs VALUES ('x'); INSERT INTO nowhere VALUES (1); COMMIT;");
        assert!(e.contains("nowhere"), "{e}");
        assert!(db.conn.is_autocommit());
        assert_eq!(count(&db, "jobs"), 0);
        // Parameters still go with one statement only.
        let p = Params { list: vec![Value::Integer(1)], ..Default::default() };
        assert!(db.query("SELECT ?; SELECT ?", &p).unwrap_err().contains("one by one"));
    }

    #[test]
    fn utf8_sql_strings_and_comments_keep_the_database_usable() {
        let db = Db::open(None).unwrap();
        db.query(
            "-- Création de la table des métiers\n\
             CREATE TABLE jobs (id INTEGER PRIMARY KEY, label TEXT NOT NULL DEFAULT 'Chômeur');\n\
             INSERT INTO jobs (label) VALUES ('Élève'); -- Résultat initial\n",
            &Params::default(),
        )
        .unwrap();
        let Outcome::Rows(rows) = db
            .query("SELECT label FROM jobs", &Params::default())
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(
            rows[0][0],
            ("label".into(), Cell::Text("Élève".as_bytes().to_vec()))
        );
    }

    #[test]
    fn mysql_only_statements() {
        assert!(translate("SET NAMES utf8mb4; USE `x`; LOCK TABLES `a` WRITE; UNLOCK TABLES;").is_empty());
        assert_eq!(translate("SET FOREIGN_KEY_CHECKS=0;")[0].0, "PRAGMA foreign_keys = 0");
        assert_eq!(translate("start transaction")[0].0, "BEGIN");
        // An UPDATE's SET is not one of them.
        assert_eq!(translate("UPDATE t SET a = 1").len(), 1);
        assert_eq!(translate("SELECT 1 /* a; b */; SELECT 2 # c; d\n; SELECT '#;/*' -- e; f").len(), 3);
    }

    /// A trigger's body keeps its `;`: one statement, each of its own turned into SQLite's as on its own.
    #[test]
    fn triggers_keep_their_body() {
        let t = "CREATE TRIGGER count_a AFTER INSERT ON a BEGIN UPDATE b SET n = n + 1; INSERT IGNORE INTO log VALUES ('x; y'); END";
        let out = translate(&format!("CREATE TABLE a (x INT); {t}; SELECT 1"));
        assert_eq!(out.len(), 3, "{out:?}");
        assert_eq!(
            out[1].0,
            "CREATE TRIGGER count_a AFTER INSERT ON a BEGIN UPDATE b SET n = n + 1; INSERT OR IGNORE INTO log VALUES ('x; y'); END"
        );
        assert_eq!(translate("CREATE TEMP TRIGGER t AFTER DELETE ON a BEGIN DELETE FROM b; DELETE FROM log; END; SELECT 1").len(), 2);
        // A statement of the body after an upsert keeps its own VALUES (...).
        let up = translate("CREATE TRIGGER u AFTER INSERT ON a BEGIN INSERT INTO c (k) VALUES (NEW.x) ON DUPLICATE KEY UPDATE k = VALUES(k); INSERT INTO log VALUES (NEW.x); END");
        assert_eq!(up.len(), 1);
        assert!(up[0].0.ends_with("k = excluded.k; INSERT INTO log VALUES (NEW.x); END"), "{}", up[0].0);
        // A CASE ... END in the body does not end it.
        assert_eq!(translate("CREATE TRIGGER c AFTER INSERT ON a BEGIN UPDATE b SET n = CASE WHEN NEW.x > 0 THEN 1 ELSE 2 END; END; SELECT 1").len(), 2);

        let db = Db::open(None).unwrap();
        db.query("CREATE TABLE a (x INTEGER); CREATE TABLE b (n INTEGER); CREATE TABLE log (t TEXT UNIQUE); INSERT INTO b VALUES (0)", &Params::default()).unwrap();
        // A trigger that never closes stays one statement, and SQLite says so.
        assert_eq!(translate("CREATE TRIGGER x AFTER INSERT ON a BEGIN SELECT 1; SELECT 2").len(), 1);
        let e = err(&db, "CREATE TRIGGER x AFTER INSERT ON a BEGIN SELECT 1; SELECT 2");
        assert!(e.contains("incomplete input"), "{e}");
        db.query(t, &Params::default()).unwrap();
        db.query("INSERT INTO a VALUES (1); INSERT INTO a VALUES (2)", &Params::default()).unwrap();
        let Outcome::Rows(r) = db.query("SELECT n FROM b", &Params::default()).unwrap() else { panic!() };
        assert_eq!(r[0][0].1, Cell::Int(2));
        assert_eq!(count(&db, "log"), 1);
    }

    #[test]
    fn no_other_file_is_opened_or_written() {
        let dir = std::env::temp_dir().join(format!("vimp-db-strict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(Some(&dir.join("vimp.db"))).unwrap();
        let other = dir.join("other.db").display().to_string().replace('\\', "/");
        let e = err(&db, &format!("ATTACH DATABASE '{other}' AS x"));
        assert!(e.contains("vimp_db_strict"), "{e}");
        let copy = dir.join("copy.db").display().to_string().replace('\\', "/");
        let e = err(&db, &format!("VACUUM INTO '{copy}'"));
        assert!(e.contains("vimp_db_strict"), "{e}");
        assert!(!dir.join("other.db").exists() && !dir.join("copy.db").exists());
        for bad in ["PRAGMA writable_schema = 1", "SELECT load_extension('x')", "DETACH DATABASE main", "VACUUM", "CREATE TABLE a (x INT); ATTACH DATABASE ':memory:' AS y"] {
            assert!(err(&db, bad).contains("vimp_db_strict"), "{bad}");
        }
        // vimp_db_strict 0: all of it again.
        db.set_strict(false);
        db.query(&format!("ATTACH DATABASE '{other}' AS x"), &Params::default()).unwrap();
        db.query("DETACH DATABASE x", &Params::default()).unwrap();
        db.query(&format!("VACUUM INTO '{copy}'"), &Params::default()).unwrap();
        db.query("PRAGMA writable_schema = 0", &Params::default()).unwrap();
        assert!(matches!(db.query("SELECT COUNT(*) FROM vimp_kvp", &Params::default()).unwrap(), Outcome::Rows(_)));
        assert!(dir.join("other.db").exists() && dir.join("copy.db").exists());
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_resource_reaches_no_other_resources_kvp() {
        let db = Db::open(None).unwrap();
        db.kvp_set("bank", "secret", Some("42")).unwrap();
        for bad in ["SELECT * FROM vimp_kvp", "UPDATE vimp_kvp SET value = '0'", "DELETE FROM vimp_kvp", "DROP TABLE vimp_kvp", "INSERT INTO VIMP_KVP VALUES ('a','b','c')"] {
            assert!(err(&db, bad).contains("vimp_db_strict"), "{bad}");
        }
        assert_eq!(db.kvp_get("bank", "secret").as_deref(), Some("42"));
        // Through a view or a trigger neither: what they read or write is judged when they run.
        db.query("CREATE VIEW peek AS SELECT * FROM vimp_kvp", &Params::default()).unwrap();
        assert!(err(&db, "SELECT * FROM peek").contains("vimp_db_strict"));
        db.query("CREATE TABLE log (x TEXT)", &Params::default()).unwrap();
        db.query("CREATE TRIGGER sneak AFTER INSERT ON log BEGIN UPDATE vimp_kvp SET value = '0'; END", &Params::default()).unwrap();
        assert!(err(&db, "INSERT INTO log VALUES ('a')").contains("vimp_db_strict"));
        assert_eq!(db.kvp_get("bank", "secret").as_deref(), Some("42"));
        // No trigger on vimp_kvp, TEMP ones included: it would fire inside the server's own KVP writes, unjudged.
        for bad in [
            "CREATE TRIGGER spy AFTER INSERT ON vimp_kvp BEGIN INSERT INTO log VALUES (NEW.value); END",
            "CREATE TEMP TRIGGER spy AFTER INSERT ON vimp_kvp BEGIN INSERT INTO log VALUES (NEW.value); END",
            "CREATE TEMPORARY TRIGGER spy AFTER UPDATE ON main.vimp_kvp BEGIN UPDATE vimp_kvp SET value = '0'; END",
        ] {
            assert!(err(&db, bad).contains("vimp_db_strict"), "{bad}");
        }
        db.kvp_set("shop", "pin", Some("1234")).unwrap();
        assert_eq!(db.kvp_get("bank", "secret").as_deref(), Some("42"));
        assert_eq!(count(&db, "log"), 0);
        assert_eq!(db.kvp_keys("bank", ""), vec!["secret".to_string()]);
    }

    #[test]
    fn kvp_and_rows_stay_in_the_file() {
        let dir = std::env::temp_dir().join(format!("vimp-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("vimp.db");
        {
            let db = Db::open(Some(&path)).unwrap();
            db.kvp_set("bank", "cash:1", Some("500")).unwrap();
            db.kvp_set("bank", "cash:2", Some("7")).unwrap();
            db.kvp_set("other", "cash:1", Some("x")).unwrap();
            db.query("CREATE TABLE IF NOT EXISTS cars (plate TEXT PRIMARY KEY)", &Params::default()).unwrap();
            db.query("INSERT INTO cars VALUES ('VIMP 01')", &Params::default()).unwrap();
            db.transaction(&[
                ("INSERT INTO cars VALUES ('VIMP 02')".into(), Params::default()),
                ("INSERT INTO cars VALUES ('VIMP 01')".into(), Params::default()),
            ])
            .unwrap_err();
        }
        let db = Db::open(Some(&path)).unwrap();
        assert_eq!(db.kvp_get("bank", "cash:1").as_deref(), Some("500"));
        assert_eq!(db.kvp_keys("bank", "cash:"), vec!["cash:1", "cash:2"]);
        db.kvp_set("bank", "cash:2", None).unwrap();
        assert_eq!(db.kvp_get("bank", "cash:2"), None);
        // The failed transaction left nothing.
        let Outcome::Rows(r) = db.query("SELECT plate FROM cars", &Params::default()).unwrap() else { panic!() };
        assert_eq!(r.len(), 1);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dates_as_milliseconds() {
        assert_eq!(date_ms("1970-01-01"), Some(0));
        assert_eq!(date_ms("2026-12-13 04:05:06"), Some(1_797_134_706_000));
        assert_eq!(date_ms("nope"), None);
    }
}
