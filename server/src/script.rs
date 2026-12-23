//! The server's script runtime: one Lua 5.4 state per started resource (as FiveM does), each with
//! the FiveM API of `prelude.lua` on top of the host functions here. Values cross between
//! resources, and to and from clients, as msgpack.
//!
//! The runtime knows nothing of sockets: main.rs feeds it what players did (`ScriptIn`) and the
//! players' names and positions, and takes what scripts asked for (`Out`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mlua::{Function, Lua, MultiValue, Value};

use crate::ace::{self, Acl};
use crate::db::{self, Db};
use crate::admin;
use crate::deferral::{Connect, Deferrals};
use crate::entities::{self, EntityView};
use crate::bridge::Bridge;
use crate::luaval;
use crate::resources::{Manifest, Resource, Val};

const PRELUDE: &str = include_str!("prelude.lua");
/// The second layer of the FiveM API (ACE, raw state bags, exports as events, metadata...).
const PRELUDE_COMPAT: &str = include_str!("prelude_compat.lua");
const PRELUDE_RUNTIMES: &str = include_str!("prelude_runtimes.lua");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lang {
    Js,
    Cs,
}

impl Lang {
    const ALL: [Lang; 2] = [Lang::Js, Lang::Cs];

    fn tag(self) -> &'static str {
        match self {
            Lang::Js => "js",
            Lang::Cs => "cs",
        }
    }

    fn of(tag: &str) -> Option<Lang> {
        Lang::ALL.into_iter().find(|l| l.tag() == tag)
    }

    fn owns(self, file: &str) -> bool {
        match self {
            Lang::Js => file.ends_with(".js"),
            Lang::Cs => file.to_ascii_lowercase().ends_with(".net.dll"),
        }
    }

    fn convar(self) -> &'static str {
        match self {
            Lang::Js => "vimp_js",
            Lang::Cs => "vimp_csharp",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Lang::Js => "JavaScript",
            Lang::Cs => "C#",
        }
    }
}

/// What scripts asked the server to do, for main.rs to take.
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    /// A line for the console.
    Print(String),
    /// TriggerClientEvent: to a player, or every player with -1.
    ClientEvent { target: i32, name: String, args: Vec<u8> },
    /// TriggerLatentClientEvent: as ClientEvent, in pieces at `rate` bytes a second (0: the default).
    LatentClientEvent { target: i32, name: String, args: Vec<u8>, rate: i64 },
    /// A replicated state bag key changed (value packed; nil packs as 0xc0).
    State { bag: String, key: String, value: Vec<u8> },
    /// A replicated convar changed.
    Convar { name: String, value: String },
    /// DropPlayer.
    Drop { id: u16, reason: String },
    /// SetPlayerDisplayName: the name the others see on that player ("": its own again).
    ShownName { id: u16, name: String },
    /// kick, ban, unban or banlist (`admin`), by the console (src 0), a player or a resource.
    Admin { words: Vec<String>, by: String, src: u16, allowed: bool },
    /// A line for the chat of a player, or of every player with -1.
    Chat { target: i32, line: String },
    /// What playerConnecting's handlers say of connecting player `id`.
    Connect { id: u16, verdict: Connect },
    /// SetConvar of a `rateLimiter_...` one.
    RateLimit { name: String, value: String },
    /// SetConvar of one of the world's (`world::CONVARS`: vimp_time, vimp_weather, ...).
    World { name: String, value: String },
    /// TempBanPlayer.
    TempBan { id: u16, reason: String, by: String },
    /// MumbleSetPlayerMuted: the player's voice reaches no one (or does again).
    VoiceMuted { id: u16, muted: bool },
    /// SetPlayerChatMuted: block or restore ordinary chat.
    ChatMuted { id: u16, muted: bool, actor: Option<u16> },
    /// VimpPvpCommand: `/passive`, `/pvp` or `/team N` typed by player `id` (the pvp resource).
    Pvp { id: u16, line: String },
    /// SetPlayerRoutingBucket.
    PlayerBucket { id: u16, bucket: i32 },
    /// SetEntityRoutingBucket (network id).
    EntityBucket { net: u16, bucket: i32 },
    /// `start`, `stop`, `restart`, `ensure` or `refresh` (`name` is None for refresh), already
    /// allowed by the access lists. main.rs runs it once the script that asked has returned: a
    /// resource may restart itself with ExecuteCommand, so its Lua state cannot be closed mid-call.
    Resource { verb: String, name: Option<String> },
}

/// The console commands that start and stop resources (FXServer's), allowed by `command.<verb>`.
pub const RESOURCE_COMMANDS: &[&str] = &["start", "stop", "restart", "ensure", "refresh"];

#[derive(Default, Clone)]
pub struct PlayerInfo {
    pub name: String,
    pub pos: Option<[f32; 3]>,
    /// Measured round-trip time in whole milliseconds; 0 while unmeasured (GetPlayerPing).
    pub ping: i64,
    pub endpoint: String,
    pub license: Option<String>,
}

struct Connecting {
    info: PlayerInfo,
    deferrals: Deferrals,
    /// playerConnecting has run: from here each change is acted on at once.
    ran: bool,
}

impl Host {
    /// A player, joined or still connecting.
    fn who(&self, id: u16) -> Option<&PlayerInfo> {
        self.players.get(&id).or_else(|| self.connecting.get(&id).map(|c| &c.info))
    }

    /// Passes on where a connection stands; one that is decided is closed.
    fn decide(&mut self, id: u16, verdict: Connect) {
        if !matches!(verdict, Connect::Wait(_)) {
            self.connecting.remove(&id);
        }
        self.out.push(Out::Connect { id, verdict });
    }

    /// A call on `deferrals` (or setKickReason) from `resource`. One for a connection that is
    /// already decided does nothing, as in FiveM.
    fn deferral(&mut self, resource: &str, id: u16, op: &str, text: &str) {
        let Some(c) = self.connecting.get_mut(&id) else { return };
        match op {
            "defer" => c.deferrals.defer(resource),
            "update" => c.deferrals.update(resource, text),
            "done" => c.deferrals.done(resource),
            "reject" => c.deferrals.reject(resource, text),
            "reason" => return c.deferrals.set_kick_reason(text),
            "card" => {
                if !text.is_empty() {
                    c.deferrals.update(resource, text);
                }
                if !self.card_warned {
                    self.card_warned = true;
                    self.out.push(Out::Print(format!("[{resource}] presentCard: VI:MP shows no cards, only their text, and never calls the callback")));
                }
                if text.is_empty() {
                    return;
                }
                let Some(c) = self.connecting.get(&id) else { return };
                if c.ran {
                    let v = c.deferrals.state();
                    self.decide(id, v);
                }
                return;
            }
            _ => return,
        }
        if c.ran {
            let v = c.deferrals.state();
            self.decide(id, v);
        }
    }
}

struct Vm {
    name: String,
    dir: PathBuf,
    lua: Lua,
    manifest: Manifest,
    langs: Vec<Lang>,
}

/// FiveM's metadata of a manifest: `key 'v'` is an entry of `key`; `keys { 'a', 'b' }` (a table
/// under a name that ends in s) is two entries of `key`.
fn metadata(m: &Manifest, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (k, v) in &m.directives {
        let hit = match v {
            Val::Str(_) => k == key,
            Val::List(_) => k.strip_suffix('s').unwrap_or(k) == key || k == key,
        };
        if hit {
            out.extend(v.strings());
        }
    }
    out
}

#[derive(Default)]
struct Host {
    /// name -> (value, replicated)
    convars: HashMap<String, (String, bool)>,
    players: BTreeMap<u16, PlayerInfo>,
    /// Players still connecting, by their temporary id: GetPlayerName and the identifiers answer
    /// for them, GetPlayers does not list them.
    connecting: HashMap<u16, Connecting>,
    /// presentCard was told of once.
    card_warned: bool,
    /// bag -> key -> (packed value, replicated)
    states: HashMap<String, HashMap<String, (Vec<u8>, bool)>>,
    /// command -> (resource, restricted)
    commands: HashMap<String, (String, bool)>,
    /// The access entries RegisterCommand added: (resource, principal, object), taken away when
    /// the resource stops. Entries that were there before (server.cfg's) are not listed.
    command_aces: Vec<(String, String, String)>,
    out: Vec<Out>,
    acl: Acl,
    /// CancelEvent: one flag per event being dispatched, and the flag of the last one that ended.
    cancel: Vec<bool>,
    was_canceled: bool,
    entities: entities::ScriptEntities,
    /// resource -> the time its Lua took (resmon), and when the second being counted began.
    usage: HashMap<String, Usage>,
    usage_since: Option<Instant>,
}

/// What a resource's Lua took (the F8 console's resmon, the console's `resmon`): every call into it from the server
/// (events, threads, commands, its scripts loading) is timed. A call from one resource into another (an export) counts
/// for the caller.
#[derive(Default, Clone, Copy)]
struct Usage {
    busy: Duration,
    peak: Duration,
    /// The last whole second: milliseconds taken, and the longest call.
    last_ms: f32,
    last_peak_ms: f32,
}

/// Charges `took` to `res`.
fn charge(host: &Arc<Mutex<Host>>, res: &str, took: Duration) {
    let mut h = host.lock().unwrap();
    if !h.usage.contains_key(res) {
        h.usage.insert(res.to_string(), Usage::default());
    }
    let Some(u) = h.usage.get_mut(res) else { return };
    u.busy += took;
    u.peak = u.peak.max(took);
}

pub struct Runtime {
    host: Arc<Mutex<Host>>,
    vms: Arc<Mutex<Vec<Vm>>>,
    start: Instant,
    /// What the resources keep (server KVP, VimpDbQuery and oxmysql): in memory until `set_db` gives a file.
    db: Arc<Mutex<Db>>,
    js: Arc<Bridge>,
    cs: Arc<Bridge>,
}

fn lerr(e: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(e.to_string())
}

/// A query's parameters from Lua: a list (`?`), or names (`@id`, `:id`, `id`), or nothing.
fn sql_params(v: &Value) -> mlua::Result<db::Params> {
    let mut p = db::Params::default();
    let Value::Table(t) = v else { return Ok(p) };
    let n = t.raw_len();
    for i in 1..=n {
        p.list.push(sql_value(&t.raw_get::<Value>(i)?)?);
    }
    for pair in t.pairs::<Value, Value>() {
        let (k, val) = pair?;
        if let Value::String(k) = k {
            p.named.insert(k.to_str()?.to_string(), sql_value(&val)?);
        }
    }
    Ok(p)
}

fn sql_value(v: &Value) -> mlua::Result<rusqlite::types::Value> {
    use rusqlite::types::Value as S;
    Ok(match v {
        Value::Nil => S::Null,
        Value::Boolean(b) => S::Integer(*b as i64),
        Value::Integer(i) => S::Integer(*i),
        Value::Number(f) => S::Real(*f),
        Value::String(s) => match std::str::from_utf8(&s.as_bytes()) {
            Ok(t) => S::Text(t.to_string()),
            Err(_) => S::Blob(s.as_bytes().to_vec()),
        },
        other => return Err(lerr(format!("a query parameter may be nil, a boolean, a number or a string, not {}", other.type_name()))),
    })
}

fn outcome_to_lua(lua: &Lua, o: db::Outcome) -> mlua::Result<Value> {
    let t = lua.create_table()?;
    match o {
        db::Outcome::Rows(rows) => {
            // The columns in order (a Lua table has none): MySQL.scalar takes the first.
            if let Some(first) = rows.first() {
                t.raw_set("__cols", lua.create_sequence_from(first.iter().map(|c| c.0.clone()))?)?;
            }
            for (i, row) in rows.into_iter().enumerate() {
                let r = lua.create_table()?;
                for (name, cell) in row {
                    let v = match cell {
                        db::Cell::Null => continue,
                        db::Cell::Bool(b) => Value::Boolean(b),
                        db::Cell::Int(n) => Value::Integer(n),
                        db::Cell::Real(f) => Value::Number(f),
                        db::Cell::Text(b) => Value::String(lua.create_string(&b)?),
                    };
                    r.raw_set(name, v)?;
                }
                t.raw_set(i + 1, r)?;
            }
            t.raw_set("__rows", true)?;
        }
        db::Outcome::Done { affected, insert_id } => {
            t.raw_set("affectedRows", affected as i64)?;
            t.raw_set("insertId", insert_id)?;
            t.raw_set("changedRows", affected as i64)?;
        }
    }
    Ok(Value::Table(t))
}

fn lua_error_text(e: &mlua::Error) -> String {
    let s = match e {
        mlua::Error::RuntimeError(m) => m.clone(),
        mlua::Error::CallbackError { cause, .. } => return lua_error_text(cause),
        other => other.to_string(),
    };
    match s.find("\nstack traceback:") {
        Some(i) => s[..i].to_string(),
        None => s,
    }
}

/// The game's string hash (joaat), lowercased first as the game does.
pub fn joaat(s: &str) -> u32 {
    let mut h: u32 = 0;
    for b in s.to_ascii_lowercase().bytes() {
        h = h.wrapping_add(b as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

/// FiveM's console colours (^0-^9) out.
fn strip_colors(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '^' && it.peek().is_some_and(|d| d.is_ascii_digit()) {
            it.next();
            continue;
        }
        out.push(c);
    }
    out
}

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.to_path_buf())).unwrap_or_default()
}

fn bundled(dir: &Path, shipped: &[&str]) -> Option<PathBuf> {
    let p = shipped.iter().fold(dir.to_path_buf(), |p, part| p.join(part));
    p.is_file().then_some(p)
}

impl Runtime {
    pub fn new(convars: HashMap<String, (String, bool)>) -> Runtime {
        let host = Host { convars, ..Default::default() };
        let db = Db::open(None).expect("an SQLite database in memory");
        Runtime {
            host: Arc::new(Mutex::new(host)),
            vms: Arc::new(Mutex::new(Vec::new())),
            start: Instant::now(),
            db: Arc::new(Mutex::new(db)),
            js: Arc::new(Bridge::node()),
            cs: Arc::new(Bridge::dotnet()),
        }
    }

    /// The resources keep their data in `db` from now on (vimp.db beside server.cfg): before any resource starts.
    pub fn set_db(&mut self, db: Db) {
        *self.db.lock().unwrap() = db;
    }

    /// vimp_db_strict (db.rs): whether a resource's SQL is kept inside the database (no other files, no vimp_kvp). On unless turned off.
    pub fn set_db_strict(&mut self, on: bool) {
        self.db.lock().unwrap().set_strict(on);
    }

    fn lua_of(vms: &Arc<Mutex<Vec<Vm>>>, res: &str) -> Option<Lua> {
        vms.lock().unwrap().iter().find(|v| v.name == res).map(|v| v.lua.clone())
    }

    fn all_luas(vms: &Arc<Mutex<Vec<Vm>>>) -> Vec<(String, Lua)> {
        vms.lock().unwrap().iter().map(|v| (v.name.clone(), v.lua.clone())).collect()
    }

    /// Calls global `f` with `args` in every resource; errors go to the console.
    fn broadcast(host: &Arc<Mutex<Host>>, vms: &Arc<Mutex<Vec<Vm>>>, f: &str, args: impl Fn(&Lua) -> mlua::Result<MultiValue>) {
        for (name, lua) in Self::all_luas(vms) {
            let t0 = Instant::now();
            let r = (|| -> mlua::Result<()> {
                let func: Function = lua.globals().get(f)?;
                func.call::<()>(args(&lua)?)
            })();
            charge(host, &name, t0.elapsed());
            if let Err(e) = r {
                host.lock().unwrap().out.push(Out::Print(format!("[{name}] error: {e}")));
            }
        }
    }

    fn dispatch(host: &Arc<Mutex<Host>>, vms: &Arc<Mutex<Vec<Vm>>>, name: &str, args: &[u8], src: Option<u16>, net: bool, invoker: Option<&str>) {
        host.lock().unwrap().cancel.push(false);
        Self::dispatch_inner(host, vms, name, args, src, net, invoker);
        let mut h = host.lock().unwrap();
        h.was_canceled = h.cancel.pop().unwrap_or(false);
    }

    fn dispatch_inner(host: &Arc<Mutex<Host>>, vms: &Arc<Mutex<Vec<Vm>>>, name: &str, args: &[u8], src: Option<u16>, net: bool, invoker: Option<&str>) {
        Self::broadcast(host, vms, "__vimp_dispatch", |lua| {
            Ok(MultiValue::from_iter([
                Value::String(lua.create_string(name)?),
                Value::String(lua.create_string(args)?),
                src.map(|s| Value::Integer(s as i64)).unwrap_or(Value::Nil),
                Value::Boolean(net),
                match invoker {
                    Some(i) => Value::String(lua.create_string(i)?),
                    None => Value::Nil,
                },
            ]))
        });
    }

    fn set_state(host: &Arc<Mutex<Host>>, vms: &Arc<Mutex<Vec<Vm>>>, bag: &str, key: &str, value: Vec<u8>, replicated: bool) {
        {
            let mut h = host.lock().unwrap();
            if value == [0xc0] {
                if let Some(b) = h.states.get_mut(bag) {
                    b.remove(key);
                }
            } else {
                h.states.entry(bag.to_string()).or_default().insert(key.to_string(), (value.clone(), replicated));
            }
            if replicated {
                h.out.push(Out::State { bag: bag.to_string(), key: key.to_string(), value: value.clone() });
            }
        }
        Self::broadcast(host, vms, "__vimp_statechange", |lua| {
            Ok(MultiValue::from_iter([
                Value::String(lua.create_string(bag)?),
                Value::String(lua.create_string(key)?),
                Value::String(lua.create_string(&value)?),
                Value::Boolean(replicated),
            ]))
        });
    }

    /// The host functions one resource's prelude builds on.
    fn host_table(&self, lua: &Lua, res: &str) -> mlua::Result<mlua::Table> {
        let t = lua.create_table()?;
        let host = self.host.clone();
        let vms = self.vms.clone();
        let start = self.start;
        let res = res.to_string();

        let r = res.clone();
        t.set("resource_name", lua.create_function(move |_, ()| Ok(r.clone()))?)?;
        t.set("is_server", lua.create_function(|_, ()| Ok(true))?)?;
        self.db_functions(lua, &t, &res)?;
        t.set("now", lua.create_function(move |_, ()| Ok(start.elapsed().as_millis() as i64))?)?;
        let (h, r) = (host.clone(), res.clone());
        t.set(
            "print",
            lua.create_function(move |_, s: String| {
                h.lock().unwrap().out.push(Out::Print(format!("[{r}] {}", strip_colors(&s))));
                Ok(())
            })?,
        )?;
        let (h, r) = (host.clone(), res.clone());
        t.set(
            "error",
            lua.create_function(move |_, s: String| {
                h.lock().unwrap().out.push(Out::Print(format!("[{r}] error: {}", strip_colors(&s))));
                Ok(())
            })?,
        )?;
        let (h, v, r) = (host.clone(), vms.clone(), res.clone());
        t.set(
            "trigger_local",
            lua.create_function(move |_, (name, args): (String, mlua::LuaString)| {
                Self::dispatch(&h, &v, &name, &args.as_bytes(), None, false, Some(&r));
                Ok(())
            })?,
        )?;
        let h = host.clone();
        t.set(
            "trigger_client",
            lua.create_function(move |lua, (name, target, args): (String, String, mlua::LuaString)| {
                let target: i32 = target.trim().parse().unwrap_or(0);
                if target != 0 {
                    // The chat is VI:MP's own, not a resource: what a script says to it with
                    // FiveM's chat:addMessage is shown there. The event is sent too.
                    let said = match name.as_str() {
                        "chat:addMessage" => chat_lines(lua, &args.as_bytes()),
                        _ => Vec::new(),
                    };
                    let mut h = h.lock().unwrap();
                    h.out.extend(said.into_iter().map(|line| Out::Chat { target, line }));
                    h.out.push(Out::ClientEvent { target, name, args: args.as_bytes().to_vec() });
                }
                Ok(())
            })?,
        )?;
        let h = host.clone();
        t.set(
            "trigger_client_latent",
            lua.create_function(move |_, (name, target, args, rate): (String, String, mlua::LuaString, f64)| {
                let target: i32 = target.trim().parse().unwrap_or(0);
                if target != 0 {
                    let rate = rate.clamp(0.0, u32::MAX as f64) as i64;
                    h.lock().unwrap().out.push(Out::LatentClientEvent { target, name, args: args.as_bytes().to_vec(), rate });
                }
                Ok(())
            })?,
        )?;
        let (v, r) = (vms.clone(), res.clone());
        t.set(
            "call_export",
            lua.create_function(move |lua, (target, fname, args): (String, String, mlua::LuaString)| {
                let other = Self::lua_of(&v, &target).ok_or_else(|| lerr(format!("no such resource {target}")))?;
                let f: Function = other.globals().get("__vimp_export")?;
                let packed: mlua::LuaString = f.call((fname, other.create_string(&*args.as_bytes())?, r.clone()))?;
                lua.create_string(&*packed.as_bytes())
            })?,
        )?;
        let v = vms.clone();
        t.set(
            "call_ref",
            lua.create_function(move |lua, (reference, args): (String, mlua::LuaString)| {
                let (target, id) = reference.rsplit_once(':').ok_or_else(|| lerr("bad function reference"))?;
                let other = Self::lua_of(&v, target).ok_or_else(|| lerr(format!("no such resource {target}")))?;
                let f: Function = other.globals().get("__vimp_callref")?;
                let packed: mlua::LuaString = f.call((id.to_string(), other.create_string(&*args.as_bytes())?))?;
                lua.create_string(&*packed.as_bytes())
            })?,
        )?;
        let (h, r) = (host.clone(), res.clone());
        t.set(
            "register_command",
            lua.create_function(move |_, (name, restricted): (String, bool)| {
                let mut h = h.lock().unwrap();
                // FiveM: the resource may always use its own command; everyone may unless restricted.
                let object = format!("command.{name}");
                let mut principals = vec![format!("resource.{r}")];
                if !restricted {
                    principals.push(ace::EVERYONE.to_string());
                }
                for p in principals {
                    if h.acl.add_ace(&p, &object, true) {
                        h.command_aces.push((r.clone(), p, object.clone()));
                    }
                }
                h.commands.insert(name, (r.clone(), restricted));
                Ok(())
            })?,
        )?;
        let (h, v, r) = (host.clone(), vms.clone(), res.clone());
        t.set(
            "execute",
            lua.create_function(move |_, line: String| {
                // ExecuteCommand from a script runs as the resource (FiveM: principal resource.<name>).
                Self::run_command(&h, &v, &line, 0, Some(&format!("resource.{r}")));
                Ok(())
            })?,
        )?;
        let (h, v) = (host.clone(), vms.clone());
        t.set(
            "execute_as",
            lua.create_function(move |_, (id, line): (u16, String)| {
                // A command on behalf of a player in the game (a resource's own chat page): it runs as if they
                // had typed it in the chat, with their access rights, not the resource's.
                if !h.lock().unwrap().players.contains_key(&id) {
                    return Ok(false);
                }
                Ok(Self::run_command(&h, &v, &line, id, None))
            })?,
        )?;
        let h = host.clone();
        t.set(
            "ace_check",
            lua.create_function(move |_, (principal, object): (String, String)| Ok(h.lock().unwrap().acl.check(&principal, &object)))?,
        )?;
        let h = host.clone();
        t.set(
            "ace_player",
            lua.create_function(move |_, (id, object): (u16, String)| {
                let h = h.lock().unwrap();
                Ok(h.acl.check_any(&Self::principals(&h, id), &object))
            })?,
        )?;
        let h = host.clone();
        t.set(
            "cancel_event",
            lua.create_function(move |_, ()| {
                if let Some(c) = h.lock().unwrap().cancel.last_mut() {
                    *c = true;
                }
                Ok(())
            })?,
        )?;
        let h = host.clone();
        t.set("was_canceled", lua.create_function(move |_, ()| Ok(h.lock().unwrap().was_canceled))?)?;
        let v = vms.clone();
        t.set(
            "manifest",
            lua.create_function(move |_, (r, key): (String, String)| {
                Ok(v.lock().unwrap().iter().find(|x| x.name == r).map(|x| metadata(&x.manifest, &key)))
            })?,
        )?;
        let h = host.clone();
        t.set(
            "commands",
            lua.create_function(move |_, ()| {
                let h = h.lock().unwrap();
                let mut v: Vec<(String, String)> = h.commands.iter().map(|(n, (r, _))| (n.clone(), r.clone())).collect();
                v.sort();
                Ok(v.into_iter().map(|(n, r)| vec![n, r]).collect::<Vec<_>>())
            })?,
        )?;
        let h = host.clone();
        t.set(
            "state_keys",
            lua.create_function(move |_, bag: String| {
                let mut v: Vec<String> = h.lock().unwrap().states.get(&bag).map(|b| b.keys().cloned().collect()).unwrap_or_default();
                v.sort();
                Ok(v)
            })?,
        )?;
        let h = host.clone();
        t.set(
            "get_convar",
            lua.create_function(move |_, name: String| Ok(h.lock().unwrap().convars.get(&name).map(|c| c.0.clone())))?,
        )?;
        let (h, vc) = (host.clone(), vms.clone());
        t.set(
            "set_convar",
            lua.create_function(move |_, (name, value, rep): (String, String, bool)| {
                {
                    let sync_var = crate::resources::is_client_sync_convar(&name);
                    let rep = rep || sync_var;
                    let key = if sync_var { name.to_ascii_lowercase() } else { name.clone() };
                    let mut h = h.lock().unwrap();
                    h.convars.insert(key.clone(), (value.clone(), rep));
                    if name.starts_with("rateLimiter_") {
                        h.out.push(Out::RateLimit { name: name.clone(), value: value.clone() });
                    }
                    if crate::world::CONVARS.contains(&name.as_str()) {
                        h.out.push(Out::World { name: name.clone(), value: value.clone() });
                    }
                    if rep {
                        h.out.push(Out::Convar { name: key, value });
                    }
                }
                // AddConvarChangeListener, in every resource.
                Self::broadcast(&h, &vc, "__vimp_convar", |lua| Ok(MultiValue::from_iter([Value::String(lua.create_string(&name)?)])));
                Ok(())
            })?,
        )?;
        let h = host.clone();
        t.set(
            "state_get",
            lua.create_function(move |lua, (bag, key): (String, String)| {
                let v = h.lock().unwrap().states.get(&bag).and_then(|b| b.get(&key)).map(|x| x.0.clone());
                v.map(|b| lua.create_string(&b)).transpose()
            })?,
        )?;
        let (h, v) = (host.clone(), vms.clone());
        t.set(
            "state_set",
            lua.create_function(move |_, (bag, key, value, rep): (String, String, mlua::LuaString, bool)| {
                Self::set_state(&h, &v, &bag, &key, value.as_bytes().to_vec(), rep);
                Ok(())
            })?,
        )?;
        let h = host.clone();
        t.set("players", lua.create_function(move |_, ()| Ok(h.lock().unwrap().players.keys().copied().collect::<Vec<u16>>()))?)?;
        let h = host.clone();
        t.set(
            "player_name",
            lua.create_function(move |_, id: u16| Ok(h.lock().unwrap().who(id).map(|p| p.name.clone())))?,
        )?;
        let h = host.clone();
        t.set(
            "player_pos",
            lua.create_function(move |_, id: u16| Ok(h.lock().unwrap().players.get(&id).and_then(|p| p.pos).map(|p| p.to_vec())))?,
        )?;
        let h = host.clone();
        t.set(
            "player_ping",
            lua.create_function(move |_, id: u16| Ok(h.lock().unwrap().players.get(&id).map_or(0, |p| p.ping)))?,
        )?;
        let h = host.clone();
        t.set(
            "player_endpoint",
            lua.create_function(move |_, id: u16| Ok(h.lock().unwrap().who(id).map(|p| p.endpoint.clone())))?,
        )?;
        let h = host.clone();
        t.set(
            "pvp_command",
            lua.create_function(move |_, (id, line): (u16, String)| {
                h.lock().unwrap().out.push(Out::Pvp { id, line });
                Ok(())
            })?,
        )?;
        let h = host.clone();
        t.set(
            "voice_mute",
            lua.create_function(move |_, (id, muted): (u16, bool)| {
                h.lock().unwrap().out.push(Out::VoiceMuted { id, muted });
                Ok(())
            })?,
        )?;
        let h = host.clone();
        t.set(
            "chat_mute",
            lua.create_function(move |_, (id, muted, actor): (u16, bool, Option<u16>)| {
                let mut h = h.lock().unwrap();
                if !h.players.contains_key(&id) {
                    return Ok(false);
                }
                h.out.push(Out::ChatMuted { id, muted, actor });
                Ok(true)
            })?,
        )?;
        let h = host.clone();
        t.set(
            "player_license",
            lua.create_function(move |_, id: u16| Ok(h.lock().unwrap().who(id).and_then(|p| p.license.clone())))?,
        )?;
        let h = host.clone();
        t.set(
            "drop_player",
            lua.create_function(move |_, (id, reason): (u16, String)| {
                h.lock().unwrap().out.push(Out::Drop { id, reason });
                Ok(())
            })?,
        )?;
        let h = host.clone();
        t.set(
            "set_player_shown_name",
            lua.create_function(move |_, (id, name): (u16, String)| {
                h.lock().unwrap().out.push(Out::ShownName { id, name });
                Ok(())
            })?,
        )?;
        let (h, r) = (host.clone(), res.clone());
        t.set(
            "deferral",
            lua.create_function(move |_, (id, op, text): (u16, String, String)| {
                h.lock().unwrap().deferral(&r, id, &op, &text);
                Ok(())
            })?,
        )?;
        let (h, r) = (host.clone(), res.clone());
        t.set(
            "temp_ban",
            lua.create_function(move |_, (id, reason): (u16, String)| {
                h.lock().unwrap().out.push(Out::TempBan { id, reason, by: format!("resource {r}") });
                Ok(())
            })?,
        )?;
        let v = vms.clone();
        t.set(
            "load_file",
            lua.create_function(move |lua, (r, path): (String, String)| {
                let dir = v.lock().unwrap().iter().find(|x| x.name == r).map(|x| x.dir.clone());
                let Some(dir) = dir else { return Ok(None) };
                if path.contains("..") {
                    return Ok(None);
                }
                Ok(std::fs::read(dir.join(path)).ok().map(|b| lua.create_string(&b)).transpose()?)
            })?,
        )?;
        let v = vms.clone();
        t.set(
            "resource_state",
            lua.create_function(move |_, r: String| {
                Ok(if v.lock().unwrap().iter().any(|x| x.name == r) { "started" } else { "missing" })
            })?,
        )?;
        let v = vms.clone();
        t.set(
            "resource_path",
            lua.create_function(move |_, r: String| {
                Ok(v.lock().unwrap().iter().find(|x| x.name == r).map(|x| x.dir.to_string_lossy().to_string()))
            })?,
        )?;
        let v = vms.clone();
        t.set("resources", lua.create_function(move |_, ()| Ok(v.lock().unwrap().iter().map(|x| x.name.clone()).collect::<Vec<_>>()))?)?;
        t.set("joaat", lua.create_function(|_, s: String| Ok(joaat(&s) as i32 as i64))?)?;
        t.set("my_server_id", lua.create_function(|_, ()| Ok(0))?)?;
        let h = host.clone();
        t.set(
            "entity_exists",
            lua.create_function(move |_, net: u16| Ok(h.lock().unwrap().entities.get(net).is_some()))?,
        )?;
        let h = host.clone();
        t.set(
            "entity_pos",
            lua.create_function(move |_, net: u16| Ok(h.lock().unwrap().entities.get(net).and_then(|e| e.pos).map(|p| p.to_vec())))?,
        )?;
        let h = host.clone();
        t.set(
            "entity_bucket",
            lua.create_function(move |_, net: u16| Ok(h.lock().unwrap().entities.get(net).map(|e| e.bucket).unwrap_or(entities::DEFAULT_BUCKET)))?,
        )?;
        let h = host.clone();
        t.set(
            "player_routing_bucket",
            lua.create_function(move |_, id: u16| {
                Ok(h.lock()
                    .unwrap()
                    .entities
                    .get(id)
                    .map(|e| e.bucket)
                    .unwrap_or(entities::DEFAULT_BUCKET))
            })?,
        )?;
        let h = host.clone();
        t.set(
            "set_player_bucket",
            lua.create_function(move |_, (id, bucket): (u16, i32)| {
                h.lock().unwrap().out.push(Out::PlayerBucket { id, bucket });
                Ok(())
            })?,
        )?;
        let h = host.clone();
        t.set(
            "set_entity_bucket",
            lua.create_function(move |_, (net, bucket): (u16, i32)| {
                h.lock().unwrap().out.push(Out::EntityBucket { net, bucket });
                Ok(())
            })?,
        )?;
        let h = host.clone();
        t.set(
            "entity_kind",
            lua.create_function(move |_, net: u16| Ok(h.lock().unwrap().entities.get(net).map(|e| e.kind as i64).unwrap_or(0)))?,
        )?;
        let h = host.clone();
        t.set(
            "entity_nets",
            lua.create_function(move |_, ()| Ok(h.lock().unwrap().entities.nets().collect::<Vec<u16>>()))?,
        )?;
        let (h, v, j, c) = (host.clone(), vms.clone(), self.js.clone(), self.cs.clone());
        t.set(
            "rt_ref",
            lua.create_function(move |lua, (kind, res, id, src, payload): (String, String, String, Value, mlua::LuaString)| {
                let bridge = match Lang::of(&kind) {
                    Some(Lang::Js) => &j,
                    Some(Lang::Cs) => &c,
                    None => return Err(lerr(format!("no {kind} scripts here"))),
                };
                let src = match src {
                    Value::Integer(i) => i.to_string(),
                    Value::Number(n) if n.fract() == 0.0 => (n as i64).to_string(),
                    Value::String(s) => s.to_str().map(|s| s.to_string()).unwrap_or_default(),
                    _ => String::new(),
                };
                let p = payload.as_bytes();
                let out = Self::rt_call(&h, &v, bridge, &[b"ref", res.as_bytes(), id.as_bytes(), src.as_bytes(), &p]).map_err(lerr)?;
                lua.create_string(&out)
            })?,
        )?;
        Ok(t)
    }

    fn bridge(&self, lang: Lang) -> &Arc<Bridge> {
        match lang {
            Lang::Js => &self.js,
            Lang::Cs => &self.cs,
        }
    }

    fn wanted(&self, lang: Lang) -> bool {
        matches!(self.convar(lang.convar()).map(|v| v.trim().to_ascii_lowercase()).as_deref(), Some("1" | "true" | "on" | "yes"))
    }

    fn rt_call(host: &Arc<Mutex<Host>>, vms: &Arc<Mutex<Vec<Vm>>>, bridge: &Bridge, fields: &[&[u8]]) -> Result<Vec<u8>, String> {
        let mut serve = |op: &str, res: &str, a: &[u8], b: &[u8], p: &[u8]| Self::rt_serve(host, vms, op, res, a, b, p);
        bridge.call(fields, &mut serve)
    }

    fn rt_serve(host: &Arc<Mutex<Host>>, vms: &Arc<Mutex<Vec<Vm>>>, op: &str, res: &str, a: &[u8], b: &[u8], payload: &[u8]) -> Result<Vec<u8>, String> {
        if op == "print" {
            host.lock().unwrap().out.push(Out::Print(format!("[{res}] {}", strip_colors(&String::from_utf8_lossy(a)))));
            return Ok(Vec::new());
        }
        let lua = Self::lua_of(vms, res).ok_or_else(|| format!("resource {res} is not started"))?;
        let r = (|| -> mlua::Result<Vec<u8>> {
            let f: Function = lua.globals().get("__vimp_rt_in")?;
            let out: mlua::LuaString = f.call((op, lua.create_string(a)?, lua.create_string(b)?, lua.create_string(payload)?))?;
            Ok(out.as_bytes().to_vec())
        })();
        r.map_err(|e| lua_error_text(&e))
    }

    fn csharp_host(&self) -> PathBuf {
        if let Some(p) = self.convar("vimp_csharp_host").filter(|s| !s.trim().is_empty()) {
            return PathBuf::from(p.trim());
        }
        exe_dir().join("cs").join("CitizenFX.Core.Server.dll")
    }

    fn program(&self, convar: &str, shipped: &[&str], fallback: &str) -> String {
        if let Some(p) = self.convar(convar).filter(|s| !s.trim().is_empty()) {
            return p.trim().to_string();
        }
        bundled(&exe_dir(), shipped).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| fallback.to_string())
    }

    fn rt_start(&self, lang: Lang, r: &Resource, lua: &Lua) -> Result<(), String> {
        let bridge = self.bridge(lang);
        if !bridge.running() {
            match lang {
                Lang::Js => {
                    let version = bridge.start(&self.program("vimp_js_node", &["node", "node.exe"], "node"))?;
                    self.print(format!("[js] Node.js {version} runs the resources' server JavaScript (vimp_js)"));
                }
                Lang::Cs => {
                    let version = bridge.start_dotnet(&self.program("vimp_dotnet", &["dotnet", "dotnet.exe"], "dotnet"), &self.csharp_host())?;
                    self.print(format!("[cs] .NET {version} runs the resources' server C# (vimp_csharp)"));
                }
            }
        }
        let mut natives = Vec::new();
        for pair in lua.globals().pairs::<Value, Value>() {
            let Ok((Value::String(k), Value::Function(_))) = pair else { continue };
            let Ok(k) = k.to_str() else { continue };
            if k.starts_with(|c: char| c.is_ascii_uppercase()) {
                natives.push(k.to_string());
            }
        }
        natives.sort();
        let dir = std::path::absolute(&r.dir).unwrap_or_else(|_| r.dir.clone()).to_string_lossy().to_string();
        Self::rt_call(&self.host, &self.vms, bridge, &[b"start", r.name.as_bytes(), dir.as_bytes(), natives.join("\n").as_bytes()]).map(|_| ())
    }

    fn rt_lines(&self) {
        for lang in Lang::ALL {
            let bridge = self.bridge(lang);
            for l in bridge.take_lines() {
                self.print(format!("[{}] {l}", lang.tag()));
            }
            if let Some(why) = bridge.take_gone() {
                self.print(format!("[{}] {why}: the resources' {} no longer runs until the server restarts", lang.tag(), lang.name()));
            }
        }
    }

    fn rt_tick(&self) {
        for lang in Lang::ALL {
            let bridge = self.bridge(lang);
            if !bridge.running() {
                continue;
            }
            if let Ok(b) = Self::rt_call(&self.host, &self.vms, bridge, &[b"tick"]) {
                for line in String::from_utf8_lossy(&b).lines() {
                    if let Some((res, us)) = line.split_once('\t') {
                        if let Ok(us) = us.parse::<u64>() {
                            charge(&self.host, res, Duration::from_micros(us));
                        }
                    }
                }
            }
        }
        self.rt_lines();
    }

    pub fn pump(&mut self) -> bool {
        for lang in Lang::ALL {
            let bridge = self.bridge(lang);
            if bridge.running() {
                let (h, v) = (self.host.clone(), self.vms.clone());
                let mut serve = |op: &str, res: &str, a: &[u8], b: &[u8], p: &[u8]| Self::rt_serve(&h, &v, op, res, a, b, p);
                bridge.pump(&mut serve, Duration::from_millis(20));
            }
        }
        self.rt_lines();
        !self.host.lock().unwrap().out.is_empty()
    }

    /// The server's KVP (this resource's keys), SQL and SaveResourceFile.
    fn db_functions(&self, lua: &Lua, t: &mlua::Table, res: &str) -> mlua::Result<()> {
        let (d, r, h) = (self.db.clone(), res.to_string(), self.host.clone());
        t.set(
            "kvp_set",
            lua.create_function(move |_, (k, v): (String, Option<mlua::LuaString>)| {
                let v = v.map(|v| String::from_utf8_lossy(&v.as_bytes()).into_owned());
                if let Err(e) = d.lock().unwrap().kvp_set(&r, &k, v.as_deref()) {
                    h.lock().unwrap().out.push(Out::Print(format!("[{r}] error: SetResourceKvp {k}: {e}")));
                }
                Ok(())
            })?,
        )?;
        let (d, r) = (self.db.clone(), res.to_string());
        t.set("kvp_get", lua.create_function(move |_, k: String| Ok(d.lock().unwrap().kvp_get(&r, &k)))?)?;
        let (d, r) = (self.db.clone(), res.to_string());
        t.set("kvp_keys", lua.create_function(move |_, prefix: String| Ok(d.lock().unwrap().kvp_keys(&r, &prefix)))?)?;
        // (rows?, result): the rows of a SELECT as a list of tables, else { affectedRows, insertId }. Err: SQLite's.
        let d = self.db.clone();
        t.set(
            "db_query",
            lua.create_function(move |lua, (sql, params): (String, Value)| {
                let p = sql_params(&params)?;
                let out = d.lock().unwrap().query(&sql, &p);
                match out {
                    Ok(o) => Ok((true, outcome_to_lua(lua, o)?)),
                    Err(e) => Ok((false, Value::String(lua.create_string(&e)?))),
                }
            })?,
        )?;
        let d = self.db.clone();
        t.set(
            "db_transaction",
            lua.create_function(move |_, list: mlua::Table| {
                let mut qs = Vec::new();
                for pair in list.sequence_values::<mlua::Table>() {
                    let pair = pair?;
                    let sql: String = pair.get(1)?;
                    let params: Value = pair.get(2)?;
                    qs.push((sql, sql_params(&params)?));
                }
                let out = d.lock().unwrap().transaction(&qs);
                Ok(match out {
                    Ok(()) => (true, None),
                    Err(e) => (false, Some(e)),
                })
            })?,
        )?;
        let v = self.vms.clone();
        t.set(
            "save_file",
            lua.create_function(move |_, (r, path, data): (String, String, mlua::LuaString)| {
                let dir = v.lock().unwrap().iter().find(|x| x.name == r).map(|x| x.dir.clone());
                let Some(dir) = dir else { return Ok(false) };
                let clean = path.replace('\\', "/");
                // Inside the resource's folder only.
                if clean.is_empty()
                    || clean.starts_with('/')
                    || clean.contains(':')
                    || clean.split('/').any(|p| p == "..")
                    || data.as_bytes().len() > 64 << 20
                {
                    return Ok(false);
                }
                let to = dir.join(&clean);
                if let Some(parent) = to.parent() {
                    if std::fs::create_dir_all(parent).is_err() {
                        return Ok(false);
                    }
                }
                Ok(std::fs::write(&to, &*data.as_bytes()).is_ok())
            })?,
        )?;
        Ok(())
    }

    /// Starts a resource: a new Lua state, the prelude, then its server scripts in order.
    pub fn start(&mut self, r: &Resource) -> Result<(), String> {
        // FiveM gives scripts `debug` (tracebacks); mlua leaves it out of the safe set.
        let lua = unsafe { Lua::unsafe_new_with(mlua::StdLib::ALL_SAFE | mlua::StdLib::DEBUG, mlua::LuaOptions::default()) };
        // Known before its prelude runs: the second layer reads the manifest.
        self.vms.lock().unwrap().push(Vm { name: r.name.clone(), dir: r.dir.clone(), lua: lua.clone(), manifest: r.manifest.clone(), langs: Vec::new() });
        let files = r.server_files();
        let has: Vec<Lang> = Lang::ALL.into_iter().filter(|l| files.iter().any(|f| l.owns(f))).collect();
        let on: Vec<Lang> = has.iter().copied().filter(|l| self.wanted(*l)).collect();
        let setup = (|| -> mlua::Result<()> {
            luaval::install(&lua)?;
            let host = self.host_table(&lua, &r.name)?;
            lua.globals().set("__host", host.clone())?;
            lua.load(PRELUDE).set_name("@vimp/prelude.lua").exec()?;
            // The prelude takes `__host` away; the second layer gets it again, and takes it away too.
            lua.globals().set("__host", host.clone())?;
            lua.load(PRELUDE_COMPAT).set_name("@vimp/prelude_compat.lua").exec()?;
            if !on.is_empty() {
                lua.globals().set("__host", host)?;
                lua.load(PRELUDE_RUNTIMES).set_name("@vimp/prelude_runtimes.lua").exec()?;
            }
            Ok(())
        })();
        if let Err(e) = setup {
            self.vms.lock().unwrap().retain(|v| v.name != r.name);
            return Err(format!("{}: prelude: {e}", r.name));
        }
        let mut runs = Vec::new();
        for lang in has {
            if !on.contains(&lang) {
                let what = match lang {
                    Lang::Js => "JS scripts",
                    Lang::Cs => "C# assemblies",
                };
                self.print(format!("[{}] {what} skipped: they run with `set {} 1` in server.cfg", r.name, lang.convar()));
                continue;
            }
            match self.rt_start(lang, r, &lua) {
                Ok(()) => runs.push(lang),
                Err(e) => self.print(format!("[{}] its {} does not run: {e}", r.name, lang.name())),
            }
        }
        if let Some(v) = self.vms.lock().unwrap().iter_mut().find(|v| v.name == r.name) {
            v.langs = runs.clone();
        }
        for f in files {
            let lang = Lang::ALL.into_iter().find(|l| l.owns(&f));
            if lang.is_some_and(|l| !runs.contains(&l)) {
                continue;
            }
            // `@other/lib/x.lua` (how oxmysql's lib is loaded): that resource's file, wherever its folder is.
            let path = match f.strip_prefix('@').and_then(|x| x.split_once('/')) {
                Some((other, file)) if !file.split('/').any(|p| p == "..") => {
                    let started = self.vms.lock().unwrap().iter().find(|v| v.name == other).map(|v| v.dir.clone());
                    let dir = started.or_else(|| r.dir.parent().map(|p| p.join(other)).filter(|d| d.is_dir()));
                    match dir {
                        Some(d) => d.join(file),
                        None => {
                            self.print(format!("[{}] {f}: no resource {other} (start it before this one)", r.name));
                            continue;
                        }
                    }
                }
                _ => r.dir.join(&f),
            };
            let src = match std::fs::read(&path) {
                Ok(s) => s,
                Err(e) => {
                    self.print(format!("[{}] {f}: {e}", r.name));
                    continue;
                }
            };
            if let Some(lang) = lang {
                let full = path.to_string_lossy().to_string();
                let t0 = Instant::now();
                let loaded = Self::rt_call(&self.host, &self.vms, self.bridge(lang), &[b"load", r.name.as_bytes(), f.as_bytes(), full.as_bytes(), &src]);
                if lang == Lang::Cs {
                    charge(&self.host, &r.name, t0.elapsed());
                }
                if let Err(e) = loaded {
                    self.print(format!("[{}] {f}: {e}", r.name));
                }
                continue;
            }
            // A script runs as a thread, so its top level may Wait (FiveM allows it).
            let t0 = Instant::now();
            let run = (|| -> mlua::Result<()> {
                // Through the prelude: FiveM's `hash` literals become numbers first.
                let loader: Function = lua.globals().get("__vimp_load")?;
                let (chunk, err): (Option<Function>, Option<String>) =
                    loader.call((lua.create_string(&src)?, format!("@{}/{f}", r.name)))?;
                let chunk = chunk.ok_or_else(|| lerr(err.unwrap_or_default()))?;
                let ct: Function = lua.globals().get("CreateThread")?;
                ct.call::<()>(chunk)
            })();
            charge(&self.host, &r.name, t0.elapsed());
            if let Err(e) = run {
                self.print(format!("[{}] {f}: {e}", r.name));
            }
        }
        let name = r.name.clone();
        let args = luaval_args(&name);
        Self::dispatch(&self.host, &self.vms, "onResourceStart", &args, None, false, Some(&name));
        Self::dispatch(&self.host, &self.vms, "onServerResourceStart", &args, None, false, Some(&name));
        Ok(())
    }

    fn print(&self, s: String) {
        self.host.lock().unwrap().out.push(Out::Print(s));
    }

    pub fn is_started(&self, name: &str) -> bool {
        self.vms.lock().unwrap().iter().any(|v| v.name == name)
    }

    /// Stops a started resource, as FXServer does: onResourceStop and onServerResourceStop run in
    /// every resource (the stopping one too), then its Lua state is closed, which takes its event
    /// handlers, threads, timers and exports with it, and its commands go. State bags and convars
    /// stay: they belong to the server, not to a resource. False if it was not started.
    pub fn stop(&mut self, name: &str) -> bool {
        if !self.is_started(name) {
            return false;
        }
        let args = luaval_args(name);
        Self::dispatch(&self.host, &self.vms, "onResourceStop", &args, None, false, Some(name));
        Self::dispatch(&self.host, &self.vms, "onServerResourceStop", &args, None, false, Some(name));
        let vm = {
            let mut v = self.vms.lock().unwrap();
            let i = v.iter().position(|v| v.name == name);
            i.map(|i| v.remove(i))
        };
        for lang in vm.as_ref().map(|v| v.langs.clone()).unwrap_or_default() {
            let bridge = self.bridge(lang);
            if bridge.running() {
                let _ = Self::rt_call(&self.host, &self.vms, bridge, &[b"stop", name.as_bytes()]);
            }
        }
        {
            let mut h = self.host.lock().unwrap();
            h.usage.remove(name);
            h.commands.retain(|_, (r, _)| r != name);
            let (mine, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut h.command_aces).into_iter().partition(|(r, _, _)| r == name);
            h.command_aces = rest;
            for (_, p, o) in mine {
                h.acl.remove_ace(&p, &o, true);
            }
        }
        // A connection it was still deferring cannot be decided any more.
        {
            let mut h = self.host.lock().unwrap();
            let held: Vec<u16> = h.connecting.iter().filter(|(_, c)| c.deferrals.waits_for(name)).map(|(&id, _)| id).collect();
            for id in held {
                h.decide(id, Connect::Deny(format!("{name} stopped while you were connecting: try again")));
            }
        }
        // The last handle: the state closes here (a script that is running holds its own until it returns).
        drop(vm);
        true
    }

    /// A replicated convar the server itself sets (vimp_features): players who join later get it with the rest.
    /// The caller tells the players who are here.
    pub fn set_replicated(&mut self, name: &str, value: &str) {
        self.host.lock().unwrap().convars.insert(name.to_string(), (value.to_string(), true));
    }

    /// A convar's value.
    pub fn convar(&self, name: &str) -> Option<String> {
        self.host.lock().unwrap().convars.get(name).map(|c| c.0.clone())
    }

    /// A convar a manifest declares (convar_category), if nothing set it yet.
    pub fn default_convar(&mut self, name: &str, value: &str) {
        self.host.lock().unwrap().convars.entry(name.to_string()).or_insert((value.to_string(), false));
    }

    /// What a player is for the access lists: `player.<id>` and `identifier.<each identifier>`.
    fn principals(h: &Host, id: u16) -> Vec<String> {
        let mut v = vec![format!("player.{id}")];
        if let Some(p) = h.who(id) {
            v.push(format!("identifier.vimp:{}", p.name));
            if let Ok(a) = p.endpoint.parse::<std::net::SocketAddr>() {
                v.push(format!("identifier.ip:{}", a.ip()));
            }
            if let Some(l) = &p.license {
                v.push(format!("identifier.license:{l}"));
            }
        }
        v
    }

    /// A command line (from the console, source 0, or a player). True if it is a known command.
    /// `as_principal`: who runs it when it is not the console or a player (a resource's ExecuteCommand).
    fn run_command(host: &Arc<Mutex<Host>>, vms: &Arc<Mutex<Vec<Vm>>>, line: &str, src: u16, as_principal: Option<&str>) -> bool {
        let line = line.trim().trim_start_matches('/');
        let words = crate::resources::words(line);
        let Some(cmd) = words.first().map(|w| w.to_ascii_lowercase()) else { return false };
        if RESOURCE_COMMANDS.contains(&cmd.as_str()) {
            let mut h = host.lock().unwrap();
            let who = match (as_principal, src) {
                (Some(p), _) => vec![p.to_string()],
                (None, 0) => vec![ace::CONSOLE.to_string()],
                (None, id) => Self::principals(&h, id),
            };
            if !h.acl.check_any(&who, &format!("command.{cmd}")) {
                h.out.push(Out::Print(format!("Access denied for command {cmd}.")));
            } else if cmd != "refresh" && words.len() < 2 {
                h.out.push(Out::Print(format!("usage: {cmd} <resource>")));
            } else {
                h.out.push(Out::Resource { verb: cmd, name: words.get(1).cloned() });
            }
            return true;
        }
        let builtin = Acl::is_command(&cmd);
        let owner = host.lock().unwrap().commands.get(&cmd).cloned();
        // The server's own kick and ban, unless a resource has a command of that name.
        let admin = owner.is_none() && admin::COMMANDS.contains(&cmd.as_str());
        if owner.is_none() && !builtin && !admin {
            return false;
        }
        {
            let mut h = host.lock().unwrap();
            let who = match (as_principal, src) {
                (Some(p), _) => vec![p.to_string()],
                (None, 0) => vec![ace::CONSOLE.to_string()],
                (None, id) => Self::principals(&h, id),
            };
            let allowed = h.acl.check_any(&who, &format!("command.{cmd}"));
            if admin {
                let by = match (as_principal, src) {
                    (Some(p), _) => p.replacen("resource.", "resource ", 1),
                    (None, 0) => "console".to_string(),
                    (None, id) => h.players.get(&id).map_or_else(|| format!("player {id}"), |p| p.name.clone()),
                };
                h.out.push(Out::Admin { words, by, src, allowed });
                return true;
            }
            if !allowed {
                let denied = format!("Access denied for command {cmd}.");
                if src != 0 && as_principal.is_none() {
                    h.out.push(Out::Chat { target: src.into(), line: denied.clone() });
                }
                h.out.push(Out::Print(denied));
                return true;
            }
            if builtin {
                match h.acl.command(&words) {
                    Ok(lines) => h.out.extend(lines.into_iter().map(Out::Print)),
                    Err(e) => h.out.push(Out::Print(e)),
                }
                return true;
            }
        }
        let Some((res, _)) = owner else { return true };
        if let Some(lua) = Self::lua_of(vms, &res) {
            let t0 = Instant::now();
            let r = (|| -> mlua::Result<()> {
                let f: Function = lua.globals().get("__vimp_command")?;
                f.call::<()>((cmd.clone(), src as i64, line.to_string()))
            })();
            charge(host, &res, t0.elapsed());
            if let Err(e) = r {
                host.lock().unwrap().out.push(Out::Print(format!("[{res}] error: {e}")));
            }
        }
        true
    }

    pub fn command(&mut self, line: &str, src: u16) -> bool {
        Self::run_command(&self.host, &self.vms, line, src, None)
    }

    /// A player said HELLO (FiveM: playerConnecting, source its temporary id): runs the handlers
    /// and says what they decided, or that they are still at it (Out::Connect).
    pub fn player_connecting(&mut self, id: u16, name: &str, endpoint: &str, license: Option<&str>) {
        {
            let mut h = self.host.lock().unwrap();
            let info = PlayerInfo { name: name.to_string(), pos: None, ping: 0, endpoint: endpoint.to_string(), license: license.map(str::to_string) };
            h.connecting.insert(id, Connecting { info, deferrals: Deferrals::default(), ran: false });
            h.cancel.push(false);
        }
        Self::broadcast(&self.host, &self.vms, "__vimp_connecting", |lua| {
            Ok(MultiValue::from_iter([Value::String(lua.create_string(name)?), Value::Integer(id.into())]))
        });
        let mut h = self.host.lock().unwrap();
        let canceled = h.cancel.pop().unwrap_or(false);
        let Some(c) = h.connecting.get_mut(&id) else { return };
        c.ran = true;
        let verdict = c.deferrals.after_event(canceled);
        h.decide(id, verdict);
    }

    /// A connecting player will not join.
    pub fn connecting_gone(&mut self, id: u16) {
        self.host.lock().unwrap().connecting.remove(&id);
    }

    pub fn player_joined(&mut self, id: u16, name: &str, endpoint: &str, license: Option<&str>) {
        self.player_joined_from(None, id, name, endpoint, license)
    }

    /// `old`: the temporary id it was connecting with.
    pub fn player_joined_from(&mut self, old: Option<u16>, id: u16, name: &str, endpoint: &str, license: Option<&str>) {
        self.host
            .lock()
            .unwrap()
            .players
            .insert(id, PlayerInfo { name: name.to_string(), pos: None, ping: 0, endpoint: endpoint.to_string(), license: license.map(str::to_string) });
        // FiveM: playerJoining, source the new id, argument the old (temporary) one.
        Self::dispatch(&self.host, &self.vms, "playerJoining", &luaval_args(&old.unwrap_or(id).to_string()), Some(id), false, None);
    }

    pub fn player_dropped(&mut self, id: u16, reason: &str) {
        Self::dispatch(&self.host, &self.vms, "playerDropped", &luaval_args(reason), Some(id), false, None);
        self.host.lock().unwrap().players.remove(&id);
        self.clear_bag(&format!("player:{id}"));
    }

    /// An entity is gone (its network id is free to be reused): its state bag goes with it, and every client is
    /// told each replicated key is nil, so the next entity with that id starts clean.
    pub fn entity_removed(&mut self, net: u16) {
        self.clear_bag(&format!("entity:{net}"));
    }

    /// Deletes a whole state bag. Each replicated key goes out as nil (the clients' bags lose it too).
    fn clear_bag(&mut self, bag: &str) {
        let mut h = self.host.lock().unwrap();
        let Some(keys) = h.states.remove(bag) else { return };
        for (key, (_, replicated)) in keys {
            if replicated {
                h.out.push(Out::State { bag: bag.to_string(), key, value: vec![0xc0] });
            }
        }
    }

    /// The replicated keys of one bag, for a player that just came to see its entity.
    pub fn replicated_bag(&self, bag: &str) -> Vec<(String, Vec<u8>)> {
        let h = self.host.lock().unwrap();
        h.states.get(bag).map(|b| b.iter().filter(|(_, (_, rep))| *rep).map(|(k, (v, _))| (k.clone(), v.clone())).collect()).unwrap_or_default()
    }

    pub fn set_player_pos(&mut self, id: u16, pos: Option<[f32; 3]>) {
        if let Some(p) = self.host.lock().unwrap().players.get_mut(&id) {
            p.pos = pos;
        }
    }

    pub fn set_player_ping(&mut self, id: u16, ping: i64) {
        if let Some(p) = self.host.lock().unwrap().players.get_mut(&id) {
            p.ping = ping;
        }
    }

    /// TriggerServerEvent from a player: only handlers of RegisterNetEvent'd names run.
    pub fn net_event(&mut self, from: u16, name: &str, args: &[u8]) {
        Self::dispatch(&self.host, &self.vms, name, args, Some(from), true, None);
    }

    /// A player's hit on another (FiveM: weaponDamageEvent, source the attacker, arguments the sender and a table
    /// of what we know of it: hitGlobalId(s), weaponType, weaponDamage, willKill false). True: a handler called
    /// CancelEvent, and the hit is not delivered.
    pub fn weapon_damage_event(&mut self, from: u16, target: u16, damage: u16, weapon: u64) -> bool {
        let args = weapon_damage_args(from, target, damage, weapon);
        Self::dispatch(&self.host, &self.vms, "weaponDamageEvent", &args, Some(from), false, None);
        self.host.lock().unwrap().was_canceled
    }

    /// A player's chat line that is not a command (FiveM's chat resource: chatMessage, with the player's id, their
    /// name and the line; `source` is the player). True: a handler called CancelEvent, and the line is not sent to
    /// the players (a resource that has its own chat, or that filters lines).
    pub fn chat_message_event(&mut self, from: u16, name: &str, line: &str) -> bool {
        let args = chat_message_args(from, name, line);
        Self::dispatch(&self.host, &self.vms, "chatMessage", &args, Some(from), false, None);
        self.host.lock().unwrap().was_canceled
    }

    /// FiveM: playerEnteredScope / playerLeftScope (the player that entered or left, then who they are scoped for).
    pub fn player_scope(&mut self, for_player: u16, other: u16, entered: bool) {
        let name = if entered { "playerEnteredScope" } else { "playerLeftScope" };
        let args = luaval_two_u16(other, for_player);
        Self::dispatch(&self.host, &self.vms, name, &args, None, false, None);
    }

    /// weaponDropped: the drop's id, the player who dropped it, the weapon as "0x" + 16 hex digits (a Lua number
    /// would lose its upper bits on a client), its rounds, then x, y, z. `source` is the player.
    pub fn weapon_dropped(&mut self, drop: u32, by: u16, weapon: u64, ammo: u16, pos: [f32; 3]) {
        let mut args = vec![0x97, 0xce];
        args.extend_from_slice(&drop.to_be_bytes());
        args.push(0xcd);
        args.extend_from_slice(&by.to_be_bytes());
        args.push(0xa0 | 18);
        args.extend_from_slice(format!("0x{weapon:016X}").as_bytes());
        args.push(0xcd);
        args.extend_from_slice(&ammo.to_be_bytes());
        for v in pos {
            args.push(0xca);
            args.extend_from_slice(&v.to_be_bytes());
        }
        Self::dispatch(&self.host, &self.vms, "weaponDropped", &args, Some(by), false, None);
    }

    /// weaponPickedUp (the drop's id, the player who got it; `source` is that player) or, when nobody did (it lay
    /// too long, or made room for a newer one), weaponDropGone (the drop's id).
    pub fn weapon_drop_gone(&mut self, drop: u32, by: u16) {
        let mut args = vec![if by != 0 { 0x92 } else { 0x91 }, 0xce];
        args.extend_from_slice(&drop.to_be_bytes());
        if by != 0 {
            args.push(0xcd);
            args.extend_from_slice(&by.to_be_bytes());
            Self::dispatch(&self.host, &self.vms, "weaponPickedUp", &args, Some(by), false, None);
        } else {
            Self::dispatch(&self.host, &self.vms, "weaponDropGone", &args, None, false, None);
        }
    }

    /// playerWeaponChanged: the player, then the weapon in hand as "0x" + 16 hex digits ("0x0000000000000000":
    /// nothing). `source` is the player. What the player's game says it holds: a server that hands out the
    /// weapons can tell one it never gave.
    pub fn player_weapon(&mut self, id: u16, weapon: u64) {
        let mut args = vec![0x92, 0xcd];
        args.extend_from_slice(&id.to_be_bytes());
        push_hex64(&mut args, weapon);
        Self::dispatch(&self.host, &self.vms, "playerWeaponChanged", &args, Some(id), false, None);
    }

    /// A model said or changed. A player's own body: playerModelChanged (player, model, model before), `source`
    /// the player. Anything else it owns: entityModelChanged (entity, owner, kind, model, model before). Models
    /// are "0x" + 16 hex digits; the model before is all zeros the first time.
    pub fn entity_model(&mut self, net: u16, owner: u16, kind: u8, model: u64, was: u64) {
        if kind == vimp_proto::ENTITY_PLAYER {
            let mut args = vec![0x93, 0xcd];
            args.extend_from_slice(&owner.to_be_bytes());
            push_hex64(&mut args, model);
            push_hex64(&mut args, was);
            Self::dispatch(&self.host, &self.vms, "playerModelChanged", &args, Some(owner), false, None);
        } else {
            let mut args = vec![0x95, 0xcd];
            args.extend_from_slice(&net.to_be_bytes());
            args.push(0xcd);
            args.extend_from_slice(&owner.to_be_bytes());
            args.push(kind & 0x7f);
            push_hex64(&mut args, model);
            push_hex64(&mut args, was);
            Self::dispatch(&self.host, &self.vms, "entityModelChanged", &args, Some(owner), false, None);
        }
    }

    /// playerDied (the player, the player the kill is credited to or 0, then the weapon's hash, 0 for a vehicle) and playerRevived (the player), as
    /// the player's game says it. `source` is the player.
    pub fn player_life(&mut self, id: u16, dead: bool, killer: Option<u16>, weapon: u64) {
        let args = if dead {
            // [id, killer, weapon]: the weapon's hash, 0 when a vehicle did it.
            let mut a = luaval_two_u16(id, killer.unwrap_or(0));
            a[0] = 0x93;
            a.push(0xcf);
            a.extend_from_slice(&weapon.to_be_bytes());
            a
        } else { let mut a = vec![0x91, 0xcd]; a.extend_from_slice(&id.to_be_bytes()); a };
        Self::dispatch(&self.host, &self.vms, if dead { "playerDied" } else { "playerRevived" }, &args, Some(id), false, None);
    }

    /// FiveM: entityCreated (the entity). Then who claimed it and its kind (2: a vehicle, 3: a person), which
    /// FiveM's does not give. `source` is the owner.
    pub fn entity_created(&mut self, net: u16, owner: u16, kind: u8) {
        let mut args = vec![0x93, 0xcd];
        args.extend_from_slice(&net.to_be_bytes());
        args.push(0xcd);
        args.extend_from_slice(&owner.to_be_bytes());
        args.push(kind & 0x7f);
        Self::dispatch(&self.host, &self.vms, "entityCreated", &args, Some(owner), false, None);
    }

    pub fn sync_entities(&mut self, rows: Vec<EntityView>) {
        self.host.lock().unwrap().entities.replace(rows);
    }

    /// A player set a key of its own state bag (LocalPlayer.state:set(k, v, true)). Only its own bag.
    pub fn client_state(&mut self, from: u16, bag: &str, key: &str, value: Vec<u8>) {
        if bag == format!("player:{from}") {
            Self::set_state(&self.host, &self.vms, bag, key, value, true);
        }
    }

    /// The replicated state of every bag, for a player that just started its scripts.
    pub fn replicated_state(&self) -> Vec<(String, String, Vec<u8>)> {
        let h = self.host.lock().unwrap();
        let mut v = Vec::new();
        for (bag, keys) in &h.states {
            for (k, (val, rep)) in keys {
                if *rep {
                    v.push((bag.clone(), k.clone(), val.clone()));
                }
            }
        }
        v
    }

    pub fn replicated_convars(&self) -> Vec<(String, String)> {
        self.host.lock().unwrap().convars.iter().filter(|(_, v)| v.1).map(|(k, v)| (k.clone(), v.0.clone())).collect()
    }

    /// Wakes the threads that are due, in every resource.
    pub fn tick(&mut self) {
        Self::broadcast(&self.host, &self.vms, "__vimp_tick", |_| Ok(MultiValue::new()));
        self.rt_tick();
        self.roll_usage(Instant::now());
    }

    /// Once a second: what each resource took in it becomes its resmon numbers.
    fn roll_usage(&mut self, now: Instant) {
        let mut h = self.host.lock().unwrap();
        let since = *h.usage_since.get_or_insert(now);
        let span = now.saturating_duration_since(since);
        if span < Duration::from_secs(1) {
            return;
        }
        let secs = span.as_secs_f32();
        for u in h.usage.values_mut() {
            u.last_ms = u.busy.as_secs_f32() * 1000.0 / secs;
            u.last_peak_ms = u.peak.as_secs_f32() * 1000.0;
            u.busy = Duration::ZERO;
            u.peak = Duration::ZERO;
        }
        h.usage_since = Some(now);
    }

    /// Every started resource with what it took in the last second and the memory of its Lua state now, in the
    /// order they started.
    pub fn resmon(&self) -> Vec<vimp_proto::blob::ResUsage> {
        let luas = Self::all_luas(&self.vms);
        let h = self.host.lock().unwrap();
        luas.into_iter()
            .map(|(name, lua)| {
                let u = h.usage.get(&name).copied().unwrap_or_default();
                let mem_kb = (lua.used_memory() / 1024).min(u32::MAX as usize) as u32;
                vimp_proto::blob::ResUsage { name, ms_per_s: u.last_ms, peak_ms: u.last_peak_ms, mem_kb }
            })
            .collect()
    }

    /// May player `id` use `object` (`command.resmon`)? The same access lists as its commands.
    pub fn player_may(&self, id: u16, object: &str) -> bool {
        let h = self.host.lock().unwrap();
        let who = Self::principals(&h, id);
        h.acl.check_any(&who, object)
    }

    pub fn take_out(&mut self) -> Vec<Out> {
        std::mem::take(&mut self.host.lock().unwrap().out)
    }

    pub fn resource_names(&self) -> Vec<String> {
        self.vms.lock().unwrap().iter().map(|v| v.name.clone()).collect()
    }

    /// The commands the server scripts have registered (lower case).
    pub fn command_names(&self) -> Vec<String> {
        self.host.lock().unwrap().commands.keys().cloned().collect()
    }
}

/// The lines of a `chat:addMessage` argument list: a string, or a table with `args` (the author
/// first, when there is more than one). Colours and templates are left out.
fn chat_lines(lua: &Lua, packed: &[u8]) -> Vec<String> {
    let Ok(args) = luaval::unpack_args(lua, packed) else { return Vec::new() };
    let text = |v: Value| lua.coerce_string(v).ok().flatten().map(|s| s.to_string_lossy().to_string());
    let line = match args.into_iter().next() {
        Some(Value::Table(t)) => {
            let Ok(list) = t.get::<mlua::Table>("args") else { return Vec::new() };
            let mut words: Vec<String> = list.sequence_values::<Value>().filter_map(|v| v.ok().and_then(text)).collect();
            if words.len() > 1 {
                let author = words.remove(0);
                format!("{author}: {}", words.join(" "))
            } else {
                words.join(" ")
            }
        }
        Some(v) => text(v).unwrap_or_default(),
        None => return Vec::new(),
    };
    line.lines().filter(|l| !l.trim().is_empty()).map(str::to_string).collect()
}

/// One string argument, packed as an argument list.
/// msgpack of [sender, {damageType = 3, hitGlobalId = target, hitGlobalIds = {target}, weaponDamage = damage,
/// weaponType = weapon, willKill = false}]: FiveM's weaponDamageEvent arguments, with the fields VI:MP has.
fn weapon_damage_args(from: u16, target: u16, damage: u16, weapon: u64) -> Vec<u8> {
    fn uint(v: u64, out: &mut Vec<u8>) {
        if v < 128 {
            out.push(v as u8);
        } else if v <= u16::MAX as u64 {
            out.push(0xcd);
            out.extend_from_slice(&(v as u16).to_be_bytes());
        } else if v <= u32::MAX as u64 {
            out.push(0xce);
            out.extend_from_slice(&(v as u32).to_be_bytes());
        } else {
            out.push(0xcf);
            out.extend_from_slice(&v.to_be_bytes());
        }
    }
    fn key(k: &str, out: &mut Vec<u8>) {
        out.push(0xa0 | k.len() as u8);
        out.extend_from_slice(k.as_bytes());
    }
    let mut v = vec![0x92];
    uint(from as u64, &mut v);
    v.push(0x86);
    key("damageType", &mut v);
    uint(3, &mut v);
    key("hitGlobalId", &mut v);
    uint(target as u64, &mut v);
    key("hitGlobalIds", &mut v);
    v.push(0x91);
    uint(target as u64, &mut v);
    key("weaponDamage", &mut v);
    uint(damage as u64, &mut v);
    key("weaponType", &mut v);
    uint(weapon, &mut v);
    key("willKill", &mut v);
    v.push(0xc2);
    v
}

fn luaval_args(s: &str) -> Vec<u8> {
    let mut v = vec![0x91];
    let b = s.as_bytes();
    if b.len() < 32 {
        v.push(0xa0 | b.len() as u8);
    } else {
        v.push(0xda);
        v.extend_from_slice(&(b.len() as u16).to_be_bytes());
    }
    v.extend_from_slice(b);
    v
}

/// msgpack [from, name, line]: the arguments of chatMessage.
fn chat_message_args(from: u16, name: &str, line: &str) -> Vec<u8> {
    fn text(s: &str, out: &mut Vec<u8>) {
        let b = s.as_bytes();
        match b.len() {
            n if n < 32 => out.push(0xa0 | n as u8),
            n if n <= u8::MAX as usize => out.extend_from_slice(&[0xd9, n as u8]),
            n if n <= u16::MAX as usize => {
                out.push(0xda);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                out.push(0xdb);
                out.extend_from_slice(&(n as u32).to_be_bytes());
            }
        }
        out.extend_from_slice(b);
    }
    let mut v = vec![0x93, 0xcd];
    v.extend_from_slice(&from.to_be_bytes());
    text(name, &mut v);
    text(line, &mut v);
    v
}

/// msgpack: a 64-bit key as the string "0x" + 16 hex digits (a Lua number would lose its upper bits on a client).
fn push_hex64(v: &mut Vec<u8>, n: u64) {
    v.push(0xa0 | 18);
    v.extend_from_slice(format!("0x{n:016X}").as_bytes());
}

fn luaval_two_u16(a: u16, b: u16) -> Vec<u8> {
    let mut v = vec![0x92, 0xcd];
    v.extend_from_slice(&a.to_be_bytes());
    v.push(0xcd);
    v.extend_from_slice(&b.to_be_bytes());
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::parse_manifest;

    fn res(root: &std::path::Path, name: &str, files: &[(&str, &str)]) -> Resource {
        let dir = root.join(name);
        for (p, s) in files {
            let f = dir.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, s).unwrap();
        }
        let m = std::fs::read_to_string(dir.join("fxmanifest.lua")).unwrap();
        Resource { name: name.into(), dir, manifest: parse_manifest(&m) }
    }

    fn prints(rt: &mut Runtime) -> Vec<String> {
        rt.take_out()
            .into_iter()
            .filter_map(|o| if let Out::Print(s) = o { Some(s) } else { None })
            .collect()
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vimp-script-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// The oxmysql resource that comes with the server, copied into `root`.
    fn oxmysql(root: &std::path::Path) -> Resource {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../server-data/resources/oxmysql");
        let m = std::fs::read_to_string(src.join("fxmanifest.lua")).unwrap();
        let lib = std::fs::read_to_string(src.join("lib/MySQL.lua")).unwrap();
        let sv = std::fs::read_to_string(src.join("server.lua")).unwrap();
        res(root, "oxmysql", &[("fxmanifest.lua", &m), ("lib/MySQL.lua", &lib), ("server.lua", &sv)])
    }

    #[test]
    fn chat_moderation_commands_and_api_handle_permissions_and_errors() {
        let root = std::env::temp_dir().join(format!("vimp-script-chat-moderation-{}", std::process::id()));
        let driver = res(&root, "driver", &[
            ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
            ("s.lua", r#"
                RegisterCommand('apimute', function() assert(SetPlayerChatMuted(2, true)) end, true)
                RegisterCommand('apiunmute', function() assert(SetPlayerChatMuted(2, false)) end, true)
                RegisterCommand('apitest', function()
                    for _, id in ipairs({ 'not-an-id', 0, 65536, 1.5, 999 }) do
                        local ok, err = SetPlayerChatMuted(id, true)
                        print(('api %s %s %s'):format(tostring(id), tostring(ok), tostring(err)))
                    end
                    local ok, err = SetPlayerChatMuted(2, 'yes')
                    print(('api boolean %s %s'):format(tostring(ok), tostring(err)))
                    ok, err = SetPlayerChatMuted({}, true)
                    print(('api table %s %s'):format(tostring(ok), tostring(err)))
                    ok, err = VimpModeratePlayerChat('invalid', 2, true)
                    print(('api actor %s %s'):format(tostring(ok), tostring(err)))
                end, true)
            "#),
        ]);
        let admin_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../server-data/resources/admin");
        let admin = Resource::load("admin", &admin_dir).unwrap();
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&driver).unwrap();
        rt.start(&admin).unwrap();
        assert!(rt.command("add_ace group.admin command.mute allow", 0));
        assert!(rt.command("add_ace group.admin command.unmute allow", 0));
        assert!(rt.command("add_principal identifier.license:aa group.admin", 0));
        rt.player_joined(1, "Ana", "127.0.0.1:1", Some("aa"));
        rt.player_joined(2, "Bo", "127.0.0.1:2", Some("bb"));
        rt.player_joined(3, "BO", "127.0.0.1:3", Some("cc"));
        rt.player_joined(4, "Bonnie", "127.0.0.1:4", Some("dd"));
        rt.player_joined(5, "Bonnie Jr", "127.0.0.1:5", Some("ee"));
        rt.take_out();

        for cmd in ["mute", "unmute"] {
            assert!(rt.command(&format!("{cmd} 1"), 2));
            let out = rt.take_out();
            assert!(!out.iter().any(|o| matches!(o, Out::ChatMuted { .. })));
            assert!(out.iter().any(|o| matches!(o, Out::Chat { target: 2, line } if line.contains("Access denied"))));
        }
        assert!(rt.command("mute 2", 1));
        assert!(rt.take_out().iter().any(|o| matches!(o, Out::ChatMuted { id: 2, muted: true, actor: Some(1) })));
        assert!(rt.command("mute bo", 1));
        let out = rt.take_out();
        assert!(!out.iter().any(|o| matches!(o, Out::ChatMuted { .. })));
        assert!(out.iter().any(|o| matches!(o, Out::ClientEvent { args, .. } if String::from_utf8_lossy(args).contains("more than one player is named bo; use an id"))));
        assert!(rt.command("unmute bo", 1));
        assert!(!rt.take_out().iter().any(|o| matches!(o, Out::ChatMuted { .. })));
        assert!(rt.command("mute bon", 1));
        assert!(!rt.take_out().iter().any(|o| matches!(o, Out::ChatMuted { .. })));
        assert!(rt.command("mute bonnie", 1));
        assert!(rt.take_out().iter().any(|o| matches!(o, Out::ChatMuted { id: 4, muted: true, actor: Some(1) })));
        assert!(rt.command("mute bonnie j", 1));
        assert!(rt.take_out().iter().any(|o| matches!(o, Out::ChatMuted { id: 5, muted: true, actor: Some(1) })));
        assert!(rt.command("apimute", 0));
        assert!(rt.take_out().iter().any(|o| matches!(o, Out::ChatMuted { id: 2, muted: true, actor: None })));
        assert!(rt.command("unmute 2", 1));
        assert!(rt.take_out().iter().any(|o| matches!(o, Out::ChatMuted { id: 2, muted: false, actor: Some(1) })));
        assert!(rt.command("apiunmute", 0));
        assert!(rt.take_out().iter().any(|o| matches!(o, Out::ChatMuted { id: 2, muted: false, actor: None })));
        assert!(rt.command("apitest", 0));
        let p = prints(&mut rt);
        for expected in ["api not-an-id false invalid player id", "api 0 false invalid player id",
            "api 65536 false invalid player id", "api 1.5 false invalid player id",
            "api 999 false player is not connected", "api boolean false muted must be a boolean",
            "api table false invalid player id", "api actor false invalid actor id"] {
            assert!(p.iter().any(|s| s.contains(expected)), "{expected}: {p:?}");
        }
        assert!(rt.command("mute 999", 1));
        let out = rt.take_out();
        assert!(out.iter().any(|o| matches!(o, Out::ClientEvent { args, .. } if String::from_utf8_lossy(args).contains("no player 999"))));
        assert!(!out.iter().any(|o| matches!(o, Out::ChatMuted { .. })));
        assert!(rt.command("mute", 1));
        assert!(rt.take_out().iter().any(|o| matches!(o, Out::ClientEvent { args, .. } if String::from_utf8_lossy(args).contains("usage: /mute"))));
        std::fs::remove_file(root.join("driver").join("s.lua")).unwrap();
        std::fs::remove_file(root.join("driver").join("fxmanifest.lua")).unwrap();
        std::fs::remove_dir(root.join("driver")).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn chat_moderation_does_not_replace_preexisting_commands() {
        for existing_command in ["mute", "unmute"] {
            let root = std::env::temp_dir().join(format!("vimp-chat-command-conflicts-{}-{existing_command}", std::process::id()));
            let source = format!("RegisterCommand('{existing_command}', function() print('existing {existing_command}') end, false)\n");
            let existing = res(&root, "existing", &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
                ("s.lua", &source),
            ]);
            let admin_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../server-data/resources/admin");
            let admin = Resource::load("admin", &admin_dir).unwrap();
            let mut rt = Runtime::new(HashMap::new());
            rt.start(&existing).unwrap();
            rt.start(&admin).unwrap();
            assert!(prints(&mut rt).iter().any(|s| s.contains("chat moderation commands not registered") && s.contains(&format!("/{existing_command} (existing)"))));
            assert!(rt.command(&format!("{existing_command} 2"), 0));
            assert!(prints(&mut rt).iter().any(|s| s.contains(&format!("existing {existing_command}"))));
            let other = if existing_command == "mute" { "unmute" } else { "mute" };
            assert!(!rt.command(&format!("{other} 2"), 0), "both moderation commands must remain unregistered");
            assert!(!rt.take_out().iter().any(|o| matches!(o, Out::ChatMuted { .. })));
            for resource in ["existing"] {
                std::fs::remove_file(root.join(resource).join("s.lua")).unwrap();
                std::fs::remove_file(root.join(resource).join("fxmanifest.lua")).unwrap();
                std::fs::remove_dir(root.join(resource)).unwrap();
            }
            std::fs::remove_dir(root).unwrap();
        }
    }

    #[test]
    fn chat_moderation_honors_cross_principal_denies() {
        let admin_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../server-data/resources/admin");
        let admin = Resource::load("admin", &admin_dir).unwrap();
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&admin).unwrap();
        rt.player_joined(1, "Ana", "127.0.0.1:1", Some("aa"));
        rt.player_joined(2, "Bo", "127.0.0.1:2", Some("bb"));
        for cmd in ["mute", "unmute"] {
            assert!(rt.command(&format!("add_ace player.1 command.{cmd} deny"), 0));
            assert!(rt.command(&format!("add_ace identifier.license:aa command.{cmd} allow"), 0));
            rt.take_out();
            assert!(rt.command(&format!("{cmd} 2"), 1));
            let out = rt.take_out();
            assert!(out.iter().any(|o| matches!(o, Out::Chat { target: 1, line } if line.contains("Access denied"))), "{out:?}");
            assert!(!out.iter().any(|o| matches!(o, Out::ChatMuted { .. })));
        }
    }

    #[test]
    fn an_esx_style_resource_keeps_money_in_the_database() {
        let root = tmp("oxmysql");
        let ox = oxmysql(&root);
        let bank = res(
            &root,
            "bank",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_scripts { '@oxmysql/lib/MySQL.lua', 's.lua' }\n"),
                (
                    "s.lua",
                    r#"
                    MySQL.query.await([[CREATE TABLE IF NOT EXISTS `users` (
                        `id` int(11) NOT NULL AUTO_INCREMENT,
                        `identifier` varchar(60) NOT NULL,
                        `money` int(11) DEFAULT 0,
                        `is_dead` tinyint(1) DEFAULT 0,
                        PRIMARY KEY (`id`),
                        KEY `identifier` (`identifier`)
                    ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4]])
                    local id = MySQL.insert.await('INSERT INTO users (identifier, money) VALUES (?, ?)', { 'license:a', 100 })
                    local n = MySQL.update.await('UPDATE users SET money = money + @add WHERE identifier = @id', { ['@add'] = 50, id = 'license:a' })
                    local money = MySQL.scalar.await('SELECT money FROM users WHERE id = ?', { id })
                    local row = MySQL.single.await('SELECT * FROM users WHERE identifier = ?', { 'license:a' })
                    print(('id %d, changed %d, money %d, dead %s, row %s'):format(id, n, money, tostring(row.is_dead), row.identifier))
                    MySQL.query('SELECT COUNT(*) AS n FROM users', {}, function(r) print('later', r[1].n) end)
                    print('now')
                    exports.oxmysql:insert('INSERT INTO users (identifier) VALUES (?)', { 'license:b' }, function(newId) print('export id', newId) end)
                    print('tx', MySQL.transaction.await({ { query = 'UPDATE users SET money = 0' }, { query = 'INSERT INTO nope VALUES (1)' } }))
                    print('after tx', MySQL.scalar.await('SELECT money FROM users WHERE id = 1'))
                    SetResourceKvpInt('jackpot', 777)
                    SetResourceKvp('owner:1', 'Ana')
                    SetResourceKvp('owner:2', 'Beto')
                    local h, keys = StartFindKvp('owner:'), {}
                    while true do local k = FindKvp(h) if not k then break end keys[#keys + 1] = k end
                    EndFindKvp(h)
                    print('kvp', GetResourceKvpInt('jackpot'), table.concat(keys, ','))
                    print('save', SaveResourceFile('bank', 'data/last.json', '{"ok":true}xxx', 11), SaveResourceFile('bank', '../escape.txt', 'no'))
                    "#,
                ),
            ],
        );
        let mut rt = Runtime::new(HashMap::new());
        let file = root.join("vimp.db");
        rt.set_db(Db::open(Some(&file)).unwrap());
        rt.start(&ox).unwrap();
        rt.start(&bank).unwrap();
        for _ in 0..3 {
            rt.tick();
        }
        let p = prints(&mut rt).join("\n");
        assert!(p.contains("id 1, changed 1, money 150, dead false, row license:a"), "{p}");
        assert!(p.find("[bank] now").unwrap() < p.find("[bank] later 1").expect(&p), "{p}");
        assert!(p.contains("export id 2"), "{p}");
        assert!(p.contains("tx false"), "{p}");
        assert!(p.contains("after tx 150"), "{p}");
        assert!(p.contains("kvp 777 owner:1,owner:2"), "{p}");
        assert!(p.contains("save true false"), "{p}");
        assert_eq!(std::fs::read_to_string(root.join("bank/data/last.json")).unwrap(), r#"{"ok":true}"#);
        assert!(!root.join("escape.txt").exists());
        // Another run of the server finds it all.
        drop(rt);
        let db = Db::open(Some(&file)).unwrap();
        assert_eq!(db.kvp_get("bank", "jackpot").as_deref(), Some("777"));
        assert!(matches!(db.query("SELECT money FROM users WHERE id = 1", &Default::default()).unwrap(),
            db::Outcome::Rows(r) if r[0][0].1 == db::Cell::Int(150)));
    }

    #[test]
    fn chat_add_message_from_a_script_reaches_the_chat() {
        let root = tmp("chat");
        let r = res(
            &root,
            "talk",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 'server.lua'\n"),
                (
                    "server.lua",
                    r#"
                    TriggerClientEvent('chat:addMessage', -1, { color = { 1, 2, 3 }, args = { 'server', 'hi', 5 } })
                    TriggerClientEvent('chat:addMessage', 7, 'just text')
                    TriggerClientEvent('chat:addMessage', 7, { args = { "one\ntwo" } })
                    TriggerClientEvent('chat:addMessage', 7, { color = { 1, 2, 3 } })
                    "#,
                ),
            ],
        );
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&r).unwrap();
        rt.tick();
        let said: Vec<(i32, String)> = rt
            .take_out()
            .into_iter()
            .filter_map(|o| if let Out::Chat { target, line } = o { Some((target, line)) } else { None })
            .collect();
        let want = [(-1, "server: hi 5"), (7, "just text"), (7, "one"), (7, "two")];
        assert_eq!(said, want.map(|(t, l)| (t, l.to_string())));
    }

    #[test]
    fn a_resource_runs_a_command_as_a_player() {
        let root = tmp("execas");
        let a = res(
            &root,
            "cars",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
                ("s.lua", "RegisterCommand('car', function(src, args, raw) print(('car for %s: %s (%s)'):format(src, args[1], raw)) end, false)\n"),
            ],
        );
        let b = res(
            &root,
            "mychat",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
                (
                    "s.lua",
                    "RegisterCommand('go', function() print('ran', ExecutePlayerCommand(7, '/car sedan'), ExecutePlayerCommand(9, 'car x'), ExecutePlayerCommand(7, 'nothing')) end, false)\n",
                ),
            ],
        );
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&a).unwrap();
        rt.start(&b).unwrap();
        rt.player_joined(7, "Lucía", "127.0.0.1:1", None);
        prints(&mut rt);
        rt.command("go", 0);
        let p = prints(&mut rt);
        // As player 7; player 9 is not in the game; a command nobody registered.
        assert!(p.iter().any(|l| l.contains("car for 7: sedan")), "{p:#?}");
        assert!(p.iter().any(|l| l.contains("ran true false false")), "{p:#?}");
    }

    #[test]
    fn get_player_ping_reports_the_synced_round_trip_time() {
        let root = tmp("ping");
        let r = res(
            &root,
            "pingres",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
                ("s.lua", "RegisterCommand('ping', function() print('ping', GetPlayerPing(7), GetPlayerPing(9)) end, false)\n"),
            ],
        );
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&r).unwrap();
        rt.player_joined(7, "Ana", "127.0.0.1:1", None);
        // Unmeasured yet, and player 9 is not connected: both read 0.
        rt.command("ping", 0);
        assert!(prints(&mut rt).iter().any(|l| l.contains("ping 0 0")));
        rt.set_player_ping(7, 42);
        rt.command("ping", 0);
        assert!(prints(&mut rt).iter().any(|l| l.contains("ping 42 0")));
    }

    #[test]
    fn resmon_counts_each_resource_and_only_admins_may_see_it() {
        let root = tmp("resmon");
        let busy = res(
            &root,
            "busy",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
                // About 2 ms of work on every tick, and a table that holds memory.
                ("s.lua", "keep = {} for i = 1, 20000 do keep[i] = tostring(i) end\nCreateThread(function() while true do local t = os.clock() while os.clock() - t < 0.002 do end Wait(0) end end)\n"),
            ],
        );
        let idle = res(&root, "idle", &[("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"), ("s.lua", "x = 1\n")]);
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&busy).unwrap();
        rt.start(&idle).unwrap();
        let t0 = Instant::now();
        rt.roll_usage(t0);
        for _ in 0..5 {
            rt.tick();
        }
        rt.roll_usage(t0 + Duration::from_secs(1));
        let rows = rt.resmon();
        assert_eq!(rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["busy", "idle"]);
        assert!(rows[0].ms_per_s >= 8.0, "{:?}", rows[0]);
        assert!(rows[0].peak_ms >= 1.5, "{:?}", rows[0]);
        assert!(rows[1].ms_per_s < rows[0].ms_per_s / 4.0, "{:?}", rows[1]);
        assert!(rows[0].mem_kb > rows[1].mem_kb + 200, "{rows:?}");
        // Access: only who has command.resmon (group.admin with `command` covers it).
        rt.player_joined(7, "Lucía", "127.0.0.1:1", None);
        rt.player_joined(8, "Ana", "127.0.0.1:2", None);
        rt.command("add_ace group.admin command allow", 0);
        rt.command("add_principal player.7 group.admin", 0);
        assert!(rt.player_may(7, "command.resmon"));
        assert!(!rt.player_may(8, "command.resmon"));
        // A stopped resource leaves the list.
        rt.stop("idle");
        assert_eq!(rt.resmon().len(), 1);
    }

    #[test]
    fn chat_message_sees_the_line_and_can_cancel_it() {
        let root = tmp("chatmsg");
        let r = res(
            &root,
            "rpchat",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
                (
                    "s.lua",
                    r#"
                    AddEventHandler('chatMessage', function(id, name, line)
                        print(('chat from %s (source %s) %s: %s'):format(id, source, name, line))
                        if line:sub(1, 1) == '!' then CancelEvent() end
                    end)
                    "#,
                ),
            ],
        );
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&r).unwrap();
        prints(&mut rt);
        assert!(!rt.chat_message_event(4, "Lucía", "hola a todos"), "a handler that does not cancel");
        let p = prints(&mut rt);
        assert!(p.iter().any(|l| l.contains("chat from 4 (source 4) Lucía: hola a todos")), "{p:#?}");
        assert!(rt.chat_message_event(4, "Lucía", "!secret"), "cancelled by the handler");
        let long = "x".repeat(300);
        assert!(!rt.chat_message_event(4, "Lucía", &long), "the next one is not, and a long line arrives whole");
        let p = prints(&mut rt);
        assert!(p.iter().any(|l| l.ends_with(&long)), "{p:#?}");
    }

    #[test]
    fn weapon_damage_event_sees_the_hit_and_can_cancel_it() {
        let root = tmp("wd");
        let r = res(
            &root,
            "guard",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
                (
                    "s.lua",
                    r#"
                    AddEventHandler('weaponDamageEvent', function(sender, data)
                        print(('hit by %s (source %s) on %s for %s with %s, kill %s, ids %s'):format(sender, source, data.hitGlobalId,
                            data.weaponDamage, data.weaponType, tostring(data.willKill), #data.hitGlobalIds))
                        if data.weaponDamage > 100 then CancelEvent() end
                    end)
                    "#,
                ),
            ],
        );
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&r).unwrap();
        prints(&mut rt);
        assert!(!rt.weapon_damage_event(3, 5, 40, 0x1B06_D571), "a handler that does not cancel");
        let p = prints(&mut rt);
        assert!(p.iter().any(|l| l.contains("hit by 3 (source 3) on 5 for 40 with 453432689, kill false, ids 1")), "{p:#?}");
        assert!(rt.weapon_damage_event(3, 5, 120, 0), "cancelled by the handler");
        assert!(!rt.weapon_damage_event(3, 5, 10, 0xFFFF_FFFF_0000_0001), "the next one is not");
        let p = prints(&mut rt);
        assert!(p.iter().any(|l| l.contains("for 10 with")), "{p:#?}");
    }

    #[test]
    fn events_threads_exports_state_and_commands() {
        let root = tmp("a");
        let a = res(
            &root,
            "a",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 'server.lua'\n"),
                (
                    "server.lua",
                    r#"
                    exports('sum', function(x, y) return x + y, GetInvokingResource() end)
                    exports('call', function(cb) return cb(20) end)
                    RegisterNetEvent('a:hi', function(v, t)
                        print(('net from %s: %s %s %s'):format(source, tostring(v), t.k, #(v - vector3(0, 0, 0)) ))
                        TriggerClientEvent('a:back', source, 'ok', { 1, 2, 3 })
                        TriggerLatentClientEvent('a:slow', source, 5000, 'ok')
                    end)
                    AddEventHandler('local:only', function() print('local ran, source ' .. tostring(source)) end)
                    AddEventHandler('playerJoining', function() print('joining ' .. source .. ' ' .. GetPlayerName(source)) end)
                    CreateThread(function()
                        Wait(100)
                        print('after wait, convar ' .. GetConvar('x', 'none') .. ' ' .. GetConvarInt('n', 0))
                    end)
                    RegisterCommand('hello', function(src, args, raw) print('cmd ' .. src .. ' ' .. args[1] .. ' ' .. raw) end, false)
                    AddStateBagChangeHandler('radio', nil, function(bag, key, value) print('state ' .. bag .. ' ' .. key .. ' ' .. tostring(value)) end)
                    "#,
                ),
            ],
        );
        let b = res(
            &root,
            "b",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_scripts { 'b.lua', 'mute.js' }\n"),
                ("mute.js", "RegisterCommand('x', () => {})"),
                (
                    "b.lua",
                    r#"
                    local s, inv = exports.a:sum(2, 3)
                    print('sum ' .. s .. ' from ' .. tostring(inv))
                    print('callback ' .. exports['a']:call(function(x) return x * 2 end))
                    TriggerEvent('local:only')
                    local p = Player(7).state
                    p:set('radio', 30, true)
                    p.proximity = { index = 2, distance = 7.0 }
                    print('read back ' .. p.radio .. ' ' .. p.proximity.distance .. ' ' .. tostring(p.nothing))
                    print(json.encode({ a = 1, b = { 1, 2 } }), json.decode('{"x":[1,2,{"y":true}]}').x[3].y)
                    print(GetHashKey('adder'), `adder`, '`not`')
                    "#,
                ),
            ],
        );
        let mut conv = HashMap::new();
        conv.insert("x".to_string(), ("yes".to_string(), true));
        conv.insert("n".to_string(), ("42".to_string(), false));
        let mut rt = Runtime::new(conv);
        rt.start(&a).unwrap();
        rt.start(&b).unwrap();
        rt.player_joined(7, "Ana", "127.0.0.1:1", Some("00ff00ff00ff00ff00ff00ff00ff00ff00ff00ff"));
        let ev = {
            let lua = Lua::new();
            luaval::install(&lua).unwrap();
            lua.load(PRELUDE_TEST_VEC).exec().unwrap();
            let v: mlua::LuaString = lua.load("return msgpack.pack_args(vector3(3, 4, 0), { k = 'v' })").eval().unwrap();
            v.as_bytes().to_vec()
        };
        rt.net_event(7, "a:hi", &ev);
        rt.net_event(7, "local:only", &luaval_args("x")); // not a net event: ignored
        assert!(rt.command("hello world", 0));
        assert!(!rt.command("nobody", 0));
        let out = rt.take_out();
        let p: Vec<String> = out.iter().filter_map(|o| if let Out::Print(s) = o { Some(s.clone()) } else { None }).collect();
        let has = |s: &str| p.iter().any(|x| x.contains(s));
        assert!(has("[b] sum 5 from b"), "{p:#?}");
        assert!(has("[b] callback 40"), "{p:#?}");
        assert!(has("[a] local ran, source nil"), "{p:#?}");
        assert!(has("[a] state player:7 radio 30"), "{p:#?}");
        assert!(has("[b] read back 30 7.0 nil"), "{p:#?}");
        assert!(has(r#"{"x":[1,2,{"y":true}]}"#) == false);
        assert!(has("true"), "{p:#?}");
        assert!(has("[b] JS scripts skipped: they run with `set vimp_js 1`"), "{p:#?}");
        assert!(has("[a] joining 7 Ana"), "{p:#?}");
        assert!(has("[a] net from 7: vec3(3.000000, 4.000000, 0.000000) v 5.0"), "{p:#?}");
        assert!(has("[a] cmd 0 world hello world"), "{p:#?}");
        assert!(!p.iter().any(|x| x.contains("local ran") && x.contains("source 7")), "{p:#?}");
        assert!(out.iter().any(|o| matches!(o, Out::ClientEvent { target: 7, name, .. } if name == "a:back")));
        assert!(out.iter().any(|o| matches!(o, Out::LatentClientEvent { target: 7, name, rate: 5000, .. } if name == "a:slow")));
        assert!(out.iter().any(|o| matches!(o, Out::State { bag, key, .. } if bag == "player:7" && key == "radio")));
        // The thread waits 100 ms.
        rt.tick();
        assert!(!prints(&mut rt).iter().any(|s| s.contains("after wait")));
        std::thread::sleep(std::time::Duration::from_millis(120));
        rt.tick();
        assert!(prints(&mut rt).iter().any(|s| s.contains("[a] after wait, convar yes 42")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compat_layer_ace_exports_as_events_metadata_and_state() {
        let root = tmp("compat");
        let a = res(
            &root,
            "bridge",
            &[
                (
                    "fxmanifest.lua",
                    "fx_version 'cerulean'\ngame 'altvi'\nauthor 'me'\nserver_scripts { 'server.lua' }\nserver_export 'Greet'\n",
                ),
                (
                    "server.lua",
                    r#"
                    -- A bridge: answers another resource's export through FiveM's export event.
                    AddEventHandler('__cfx_export_es_extended_getSharedObject', function(setCB)
                        setCB(function(x) return 'ESX', x end)
                    end)
                    function Greet(n) return 'hello ' .. n end
                    exports('double', function(x) return x * 2 end)
                    RegisterCommand('kick', function(src, args) print('kick by ' .. src .. ' of ' .. tostring(args[1])) end, true)
                    RegisterCommand('hello', function(src) print('hello from ' .. src) end, false)
                    AddEventHandler('compra', function() CancelEvent() end)
                    AddConvarChangeListener('voice_*', function(name) print('convar changed ' .. name .. ' = ' .. GetConvar(name, '')) end)
                    "#,
                ),
            ],
        );
        let b = res(
            &root,
            "consumer",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 'b.lua'\n"),
                (
                    "b.lua",
                    r#"
                    print('bridge', exports.es_extended:getSharedObject(5))
                    print('manifest export', exports.bridge:Greet('ana'), exports['bridge']:double(4))
                    local got
                    TriggerEvent('__cfx_export_bridge_double', function(f) got = f end)
                    print('by event', got(21))
                    print('missing', pcall(function() return exports.bridge:nothing() end))
                    print('meta', GetNumResourceMetadata('bridge', 'server_script'), GetResourceMetadata('bridge', 'server_script', 0),
                        GetResourceMetadata('bridge', 'author', 0), GetResourceMetadata('bridge', 'game', 0), GetResourceMetadata('bridge', 'nothing', 0))
                    TriggerEvent('compra')
                    print('canceled', WasEventCanceled())
                    TriggerEvent('otra')
                    print('canceled after', WasEventCanceled())
                    local t = SetTimeout(10, function() print('timer must not run') end)
                    ClearTimeout(t)
                    SetTimeout(10, function() print('timer ran') end)
                    local st = Player(7).state
                    st:set('local_only', 1)
                    st:set('shared', 2, true)
                    st.direct = 3
                    print('state', st.local_only, st.shared, st.direct, StateBagHasKey('player:7', 'shared'), GetStateBagValue('player:7', 'direct'),
                        table.concat(GetStateBagKeys('player:7'), ','))
                    print('same object', Player(Player(7)).state.shared)
                    -- CfxLua: FiveM's syntax, and vectors under its names.
                    local n = 1
                    n += 2 /* a C comment */
                    local cfg = { zone = { radius = 5 } }
                    local zone, none in cfg
                    local v = vec3(3.0, 4.0, 0.0)
                    print('cfxlua', n, cfg?.zone?.radius, cfg?.other?.radius, zone.radius, none, `adder` == GetHashKey('adder'), #v, v.x + v.y, type(v))
                    local back, q = table.unpack(msgpack.unpack(msgpack.pack({ v, quat(1.0, 0.0, 0.0, 0.0), vector2(1.0, 2.0) })))
                    print('vectors', type(back), back == v, back.xy == vector2(3.0, 4.0), type(q), q.w, json.encode({ p = v }), type(GetEntityCoords(7)))
                    SetConvarReplicated('voice_x', 'yes')
                    SetConvar('other_thing', '1')
                    RegisterCommand('acl', function(src)
                        print('acl', src, IsPlayerAceAllowed(src, 'command.kick'), IsPlayerAceAllowed(src, 'vip.sala'), IsAceAllowed('vip.sala'),
                            IsPrincipalAceAllowed('group.admin', 'command.kick'), GetPlayerIdentifierByType(src, 'vimp'), DoesPlayerExist(src), DoesPlayerExist(99))
                        print('ids', GetPlayerIdentifierByType(src, 'license'), GetPlayerIdentifier(src, 0), GetNumPlayerIdentifiers(src), GetGameName(), IsVimp())
                    end, false)
                    local n = 0
                    for _, c in ipairs(GetRegisteredCommands()) do if c.resource == 'bridge' then n = n + 1 end end
                    print('commands of bridge', n)
                    ExecuteCommand('kick from-resource')
                    "#,
                ),
            ],
        );
        let mut rt = Runtime::new(HashMap::new());
        // As server.cfg would: before the resources start.
        assert!(rt.command("add_ace group.admin command allow", 0));
        assert!(rt.command("add_ace group.admin vip allow", 0));
        assert!(rt.command("add_principal identifier.vimp:Ana group.admin", 0));
        rt.start(&a).unwrap();
        rt.start(&b).unwrap();
        rt.player_joined(7, "Ana", "127.0.0.1:1", Some("00ff00ff00ff00ff00ff00ff00ff00ff00ff00ff"));
        rt.player_joined(8, "Eva", "127.0.0.1:2", None);
        assert!(rt.command("kick eva", 0)); // the console may
        assert!(rt.command("kick eva", 7)); // Ana is an admin
        assert!(rt.command("kick ana", 8)); // Eva is not: known command, denied
        assert!(rt.command("hello", 8)); // not restricted
        let acl7 = rt.command("acl", 7);
        if !acl7 {
            panic!("{:#?}", rt.take_out());
        }
        assert!(rt.command("acl", 8));
        assert!(rt.command("test_ace identifier.vimp:Eva command.kick", 0));
        assert!(rt.command("add_ace x y allow", 8)); // a player without the right cannot change the lists
        assert!(rt.command("test_ace x y", 0));
        std::thread::sleep(std::time::Duration::from_millis(30));
        rt.tick();
        let out = rt.take_out();
        let p: Vec<String> = out.iter().filter_map(|o| if let Out::Print(s) = o { Some(s.clone()) } else { None }).collect();
        let has = |s: &str| p.iter().any(|x| x.contains(s));
        assert!(has("[consumer] bridge ESX 5"), "{p:#?}");
        assert!(has("[consumer] manifest export hello ana 8"), "{p:#?}");
        assert!(has("[consumer] by event 42"), "{p:#?}");
        assert!(has("[consumer] missing false") && has("No such export nothing in resource bridge"), "{p:#?}");
        assert!(has("[consumer] meta 1 server.lua me altvi nil"), "{p:#?}");
        assert!(has("[consumer] canceled true"), "{p:#?}");
        assert!(has("[consumer] canceled after false"), "{p:#?}");
        assert!(has("[consumer] timer ran") && !has("timer must not run"), "{p:#?}");
        assert!(has("[consumer] state 1 2 3 true 3 direct,local_only,shared"), "{p:#?}");
        assert!(has("[consumer] same object 2"), "{p:#?}");
        assert!(has("[consumer] cfxlua 3 5 nil 5 nil true 5.0 7.0 vector3"), "{p:#?}");
        assert!(has(r#"[consumer] vectors vector3 true true quat 1.0 {"p":{"x":3,"y":4,"z":0}} vector3"#), "{p:#?}");
        assert!(has("[consumer] ids license:00ff00ff00ff00ff00ff00ff00ff00ff00ff00ff license:00ff00ff00ff00ff00ff00ff00ff00ff00ff00ff 4 fivem true"), "{p:#?}");
        assert!(has("[consumer] ids nil vimp:Eva 2 fivem true"), "{p:#?}");
        assert!(has("[bridge] convar changed voice_x = yes") && !has("convar changed other_thing"), "{p:#?}");
        assert!(has("[consumer] commands of bridge 2"), "{p:#?}");
        // A resource's ExecuteCommand runs as the resource: it may not use another's restricted command.
        assert!(!has("kick by 0 of from-resource"), "{p:#?}");
        assert!(has("[bridge] kick by 0 of eva"), "{p:#?}");
        assert!(has("[bridge] kick by 7 of eva"), "{p:#?}");
        assert!(!has("kick by 8"), "{p:#?}");
        assert!(has("Access denied for command kick."), "{p:#?}");
        assert!(has("[bridge] hello from 8"), "{p:#?}");
        assert!(has("[consumer] acl 7 true true true true vimp:Ana true false"), "{p:#?}");
        assert!(has("[consumer] acl 8 false false false true vimp:Eva true false"), "{p:#?}");
        assert!(has("identifier.vimp:Eva -> command.kick = false"), "{p:#?}");
        assert!(has("Access denied for command add_ace.") && has("x -> y = false"), "{p:#?}");
        // Only what was set as replicated goes to the clients: `shared` and, on the server, `direct`.
        let sent: Vec<&str> = out.iter().filter_map(|o| if let Out::State { key, .. } = o { Some(key.as_str()) } else { None }).collect();
        assert_eq!(sent, vec!["shared", "direct"]);
        assert!(out.iter().any(|o| matches!(o, Out::Convar { name, .. } if name == "voice_x")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_state_bag_dies_with_its_entity_and_its_player() {
        let root = tmp("bagdeath");
        let r = res(
            &root,
            "bags",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
                (
                    "s.lua",
                    r#"
                    Entity(5).state:set('fuel', 40, true)
                    Entity(5).state:set('secret', 1, false)
                    Player(7).state:set('job', 'cop', true)
                    "#,
                ),
            ],
        );
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&r).unwrap();
        rt.player_joined(7, "Ana", "127.0.0.1:1", None);
        let _ = rt.take_out();
        assert_eq!(rt.replicated_bag("entity:5").len(), 1, "only the replicated key");
        rt.entity_removed(5);
        let out = rt.take_out();
        let nils: Vec<(&str, &str)> = out
            .iter()
            .filter_map(|o| match o {
                Out::State { bag, key, value } if value == &[0xc0] => Some((bag.as_str(), key.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(nils, vec![("entity:5", "fuel")], "{out:#?}");
        assert!(rt.replicated_bag("entity:5").is_empty());
        assert!(rt.replicated_state().iter().all(|(b, _, _)| b != "entity:5"));
        // A new entity with that id inherits nothing.
        rt.entity_removed(5);
        assert!(rt.take_out().iter().all(|o| !matches!(o, Out::State { .. })));
        // The player's bag too.
        rt.player_dropped(7, "quit");
        let out = rt.take_out();
        assert!(out.iter().any(|o| matches!(o, Out::State { bag, key, value } if bag == "player:7" && key == "job" && value == &[0xc0])), "{out:#?}");
        assert!(rt.replicated_state().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn kick_and_ban_need_their_ace_and_tempbanplayer_asks_for_a_ban() {
        let root = tmp("admin");
        let r = res(
            &root,
            "mod",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
                ("s.lua", "RegisterCommand('out', function(src) TempBanPlayer(src, 'cheating') end)"),
            ],
        );
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&r).unwrap();
        rt.player_joined(7, "Ana", "10.0.0.7:1000", None);
        rt.player_joined(8, "Eva", "10.0.0.8:1000", None);
        assert!(rt.command("add_ace identifier.ip:10.0.0.7 command.ban allow", 0));
        rt.take_out();
        let admin = |rt: &mut Runtime| {
            rt.take_out()
                .into_iter()
                .find_map(|o| if let Out::Admin { by, src, allowed, .. } = o { Some((by, src, allowed)) } else { None })
        };
        assert!(rt.command("/ban 8 5 x", 7));
        assert_eq!(admin(&mut rt), Some(("Ana".into(), 7, true)));
        assert!(rt.command("ban 7", 8));
        assert_eq!(admin(&mut rt), Some(("Eva".into(), 8, false)));
        assert!(rt.command("banlist", 0));
        assert_eq!(admin(&mut rt), Some(("console".into(), 0, true)));
        assert!(rt.command("out", 8));
        assert!(rt.take_out().contains(&Out::TempBan { id: 8, reason: "cheating".into(), by: "resource mod".into() }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stop_runs_the_stop_handlers_and_takes_handlers_commands_and_exports_away() {
        let root = tmp("stop");
        let a = res(
            &root,
            "a",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
                (
                    "s.lua",
                    r#"
                    print('a started')
                    RegisterNetEvent('a:ping', function() print('a got ping') end)
                    RegisterCommand('acmd', function() print('acmd ran') end, false)
                    exports('hi', function() return 'hi' end)
                    AddEventHandler('onResourceStop', function(r) if r == GetCurrentResourceName() then print('a stopping') end end)
                    CreateThread(function() while true do Wait(0) print('a thread') end end)
                    "#,
                ),
            ],
        );
        let b = res(
            &root,
            "b",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.lua'\n"),
                (
                    "s.lua",
                    r#"
                    AddEventHandler('onResourceStop', function(r) print('b saw ' .. r .. ' stop') end)
                    AddEventHandler('onServerResourceStop', function(r) print('b saw server ' .. r .. ' stop') end)
                    RegisterCommand('callhi', function() print('hi says', pcall(function() return exports.a:hi() end)) end, false)
                    "#,
                ),
            ],
        );
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&a).unwrap();
        rt.start(&b).unwrap();
        rt.net_event(1, "a:ping", &[0x90]);
        assert!(rt.command("acmd", 0));
        rt.tick();
        let p = prints(&mut rt);
        assert!(p.iter().any(|s| s == "[a] a started") && p.iter().any(|s| s == "[a] a got ping") && p.iter().any(|s| s == "[a] a thread"), "{p:#?}");
        assert!(rt.stop("a"));
        assert!(!rt.stop("a"));
        let p = prints(&mut rt);
        assert!(p.iter().any(|s| s == "[a] a stopping"), "{p:#?}");
        assert!(p.iter().any(|s| s == "[b] b saw a stop") && p.iter().any(|s| s == "[b] b saw server a stop"), "{p:#?}");
        // Nothing of a is left: its handler, its command, its thread, its export.
        rt.net_event(1, "a:ping", &[0x90]);
        assert!(!rt.command("acmd", 0));
        rt.tick();
        assert!(rt.command("callhi", 0));
        let p = prints(&mut rt);
        assert!(!p.iter().any(|s| s.contains("a got ping") || s.contains("acmd ran") || s.contains("a thread")), "{p:#?}");
        assert!(p.iter().any(|s| s.starts_with("[b] hi says false")), "{p:#?}");
        assert!(rt.command("test_ace builtin.everyone command.acmd", 0));
        assert!(prints(&mut rt).iter().any(|s| s == "builtin.everyone -> command.acmd = false"));
        // Started again, it runs from the top in a new state.
        rt.start(&a).unwrap();
        rt.net_event(1, "a:ping", &[0x90]);
        let p = prints(&mut rt);
        assert_eq!(p.iter().filter(|s| *s == "[a] a got ping").count(), 1, "{p:#?}");
        assert!(p.iter().any(|s| s == "[a] a started"), "{p:#?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    const PRELUDE_TEST_VEC: &str = "function vector3(x,y,z) return setmetatable({x,y,z}, {__vimp_vec=3}) end";

    #[test]
    fn client_nui_prelude_parity() {
        use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex};
        let lua = Lua::new();
        let msgs: Arc<Mutex<Vec<String>>> = Default::default();
        let replies: Arc<Mutex<Vec<(i64, String)>>> = Default::default();
        let errs: Arc<Mutex<Vec<String>>> = Default::default();
        let focused = Arc::new(AtomicBool::new(false));
        let keep = Arc::new(AtomicBool::new(false));
        let cursor_set: Arc<Mutex<Option<(f64, f64)>>> = Default::default();

        let host = lua.create_table().unwrap();
        host.set("resource_name", lua.create_function(|_, ()| Ok("hud")).unwrap()).unwrap();
        host.set("is_server", lua.create_function(|_, ()| Ok(false)).unwrap()).unwrap();
        host.set("now", lua.create_function(|_, ()| Ok(0i64)).unwrap()).unwrap();
        host.set("my_server_id", lua.create_function(|_, ()| Ok(1i64)).unwrap()).unwrap();
        host.set("print", lua.create_function(|_, _: mlua::MultiValue| Ok(())).unwrap()).unwrap();
        {
            let errs = errs.clone();
            host.set("error", lua.create_function(move |_, s: String| { errs.lock().unwrap().push(s); Ok(()) }).unwrap()).unwrap();
        }
        host.set("nui_has_page", lua.create_function(|_, ()| Ok(true)).unwrap()).unwrap();
        {
            let msgs = msgs.clone();
            host.set("nui_message", lua.create_function(move |_, s: String| { msgs.lock().unwrap().push(s); Ok(()) }).unwrap()).unwrap();
        }
        {
            let replies = replies.clone();
            host.set("nui_reply", lua.create_function(move |_, (id, s): (i64, String)| { replies.lock().unwrap().push((id, s)); Ok(()) }).unwrap()).unwrap();
        }
        {
            let f1 = focused.clone();
            let f2 = focused.clone();
            host.set("nui_focus", lua.create_function(move |_, (kb, cu): (bool, bool)| { f1.store(kb || cu, Ordering::SeqCst); Ok(()) }).unwrap()).unwrap();
            host.set("nui_is_focused", lua.create_function(move |_, ()| Ok(f2.load(Ordering::SeqCst))).unwrap()).unwrap();
        }
        {
            let k1 = keep.clone();
            let k2 = keep.clone();
            host.set("nui_keep_input", lua.create_function(move |_, k: bool| { k1.store(k, Ordering::SeqCst); Ok(()) }).unwrap()).unwrap();
            host.set("nui_is_keeping_input", lua.create_function(move |_, ()| Ok(k2.load(Ordering::SeqCst))).unwrap()).unwrap();
        }
        host.set("nui_cursor_pos", lua.create_function(|_, ()| Ok((320i64, 180i64))).unwrap()).unwrap();
        {
            let cursor_set = cursor_set.clone();
            host.set("nui_set_cursor", lua.create_function(move |_, (x, y): (f64, f64)| { *cursor_set.lock().unwrap() = Some((x, y)); Ok(true) }).unwrap()).unwrap();
        }
        let mp = lua.create_table().unwrap();
        mp.set("pack_args", lua.create_function(|_, _: mlua::MultiValue| Ok(String::new())).unwrap()).unwrap();
        mp.set("unpack_args", lua.create_function(|_, _: String| Ok(mlua::MultiValue::new())).unwrap()).unwrap();
        let js = lua.create_table().unwrap();
        js.set("encode", lua.create_function(|_, v: Value| {
            match v {
                Value::String(s) => Ok(format!("\"{}\"", s.to_str()?)),
                Value::Table(t) => {
                    if let Some(ok) = t.get::<Option<bool>>("ok")? {
                        Ok(format!("{{\"ok\":{ok}}}"))
                    } else if let Some(v) = t.get::<Option<String>>("echo")? {
                        Ok(format!("{{\"echo\":\"{v}\"}}"))
                    } else {
                        Ok("{}".to_string())
                    }
                }
                _ => Ok("{}".to_string()),
            }
        }).unwrap()).unwrap();
        js.set("decode", lua.create_function(|l, s: String| {
            let t = l.create_table()?;
            if s.contains("hi") {
                t.set("msg", "hi")?;
            }
            Ok(Value::Table(t))
        }).unwrap()).unwrap();
        lua.globals().set("__host", host).unwrap();
        lua.globals().set("msgpack", mp).unwrap();
        lua.globals().set("json", js).unwrap();
        lua.load(PRELUDE).exec().unwrap();

        lua.load(r#"
            SendNUIMessage({ ok = true })
            SendNuiMessage('{"raw":1}')
            assert(RegisterNuiCallback == RegisterNUICallback)
            RegisterNuiCallback('ping', function(data, cb) cb({ echo = data.msg }) end)
            RegisterNuiCallbackType('typed')
            AddEventHandler('__cfx_nui:typed', function(data, cb) cb({ ok = true }) end)
            RegisterNUICallback('boom', function() error('kaboom') end)
            SetNuiFocusKeepInput(true)
            SetNuiFocus(false, true)
            assert(IsNuiFocused() == true)
            assert(IsNuiFocusKeepingInput() == true)
            local cx, cy = GetNuiCursorPosition()
            assert(cx == 320 and cy == 180)
            assert(SetCursorLocation(0.5, 0.25) == true)
            __vimp_nui_call('ping', '{"msg":"hi"}', 1)
            __vimp_nui_call('typed', '{}', 2)
            __vimp_nui_call('boom', '{}', 3)
        "#).exec().unwrap();

        assert_eq!(*msgs.lock().unwrap(), vec!["{\"ok\":true}", "{\"raw\":1}"]);
        assert_eq!(*cursor_set.lock().unwrap(), Some((0.5, 0.25)));
        assert_eq!(*replies.lock().unwrap(), vec![(1, "{\"echo\":\"hi\"}".to_string()), (2, "{\"ok\":true}".to_string()), (3, "{}".to_string())]);
        assert_eq!(errs.lock().unwrap().len(), 1);
        assert!(errs.lock().unwrap()[0].contains("kaboom"), "{:?}", errs.lock().unwrap());
    }

    #[test]
    fn joaat_matches_the_game() {
        assert_eq!(joaat("adder"), 0xB779A091);
        assert_eq!(joaat("ADDER"), 0xB779A091);
    }

    #[test]
    fn shipped_programs_come_first() {
        let dir = std::env::temp_dir().join(format!("vimp-bundled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(bundled(&dir, &["node", "node.exe"]), None);
        std::fs::create_dir_all(dir.join("node")).unwrap();
        std::fs::write(dir.join("node").join("node.exe"), b"").unwrap();
        assert_eq!(bundled(&dir, &["node", "node.exe"]), Some(dir.join("node").join("node.exe")));
        assert_eq!(bundled(&dir, &["node"]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn node_here() -> bool {
        let ok = std::process::Command::new("node").arg("--version").output().is_ok_and(|o| o.status.success());
        if !ok {
            eprintln!("Node.js not found: the JavaScript tests are skipped");
        }
        ok
    }

    fn run_until(rt: &mut Runtime, seen: &mut Vec<String>, out: &mut Vec<Out>, done: impl Fn(&[String], &[Out]) -> bool) {
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end && !done(seen, out) {
            rt.tick();
            rt.pump();
            for o in rt.take_out() {
                if let Out::Print(s) = &o {
                    seen.push(s.clone());
                }
                out.push(o);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn fire(rt: &Runtime, name: &str) {
        Runtime::dispatch(&rt.host, &rt.vms, name, &[0x90], None, false, None);
    }

    fn packed(lua_src: &str) -> Vec<u8> {
        let lua = Lua::new();
        luaval::install(&lua).unwrap();
        let v: mlua::LuaString = lua.load(lua_src).eval().unwrap();
        v.as_bytes().to_vec()
    }

    #[test]
    fn javascript_resources_share_events_exports_and_commands_with_lua() {
        if !node_here() {
            return;
        }
        let root = tmp("js");
        let a = res(
            &root,
            "a",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 'a.lua'\n"),
                (
                    "a.lua",
                    r#"
                    exports('sum', function(x, y) return x + y end)
                    AddEventHandler('back:lua', function(v) print('lua got ' .. tostring(v)) end)
                    "#,
                ),
            ],
        );
        let j = res(
            &root,
            "j",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_scripts { 'mixed.lua', 'server.js' }\n"),
                ("mixed.lua", "exports('fromLua', function() return 'lua side of j' end)\n"),
                ("lib/helper.js", "module.exports = { hello: () => 'hi' };\n"),
                ("node_modules/tiny/package.json", r#"{ "name": "tiny", "main": "index.js" }"#),
                ("node_modules/tiny/index.js", "module.exports = { x: 42 };\n"),
                (
                    "server.js",
                    r#"
                    console.log(`start ${GetCurrentResourceName()} sum ${exports.a.sum(2, 3)} ${exports.j.fromLua()}`);
                    console.log(`lib ${require('./lib/helper').hello()} tiny ${require('tiny').x} path ${typeof require('path').join}`);
                    on('local:ping', (x) => {
                        console.log(`ping ${x} from ${GetInvokingResource()}`);
                        emit('back:lua', x + 1);
                    });
                    onNet('j:net', (v, t) => {
                        console.log(`net from ${source}: ${v} ${t.k} ${GetPlayerName(source)}`);
                        emitNet('j:reply', source, 'hi', [1, 2]);
                    });
                    on('j:local', () => console.log(`local source ${source}`));
                    exports('double', (n) => n * 2);
                    exports('later', async (n) => {
                        await new Promise((r) => setTimeout(r, 30));
                        return n + 1;
                    });
                    RegisterCommand('jscmd', (src, args, raw) => console.log(`cmd ${src} ${args.join(',')} ${raw}`), false);
                    let ticks = 0;
                    setTick(() => { ticks++; });
                    setTimeout(() => {
                        console.log(`timer ticks ${ticks > 0} players ${JSON.stringify(getPlayers())}`);
                        GlobalState.fromjs = { n: 7 };
                        Player(7).state.set('job', 'police', true);
                        console.log(`state ${GlobalState.fromjs.n} ${Player(7).state.job}`);
                    }, 50);
                    on('playerConnecting', (name, setKickReason, deferrals) => {
                        deferrals.defer();
                        deferrals.update(`checking ${name}`);
                        setTimeout(() => (name === 'Bad' ? deferrals.done('no entry') : deferrals.done()), 20);
                    });
                    "#,
                ),
            ],
        );
        let b = res(
            &root,
            "b",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 'b.lua'\n"),
                (
                    "b.lua",
                    r#"
                    print('js double ' .. exports.j:double(21))
                    CreateThread(function()
                        local v = exports.j:later(1)
                        print('js later ' .. tostring(v))
                    end)
                    TriggerEvent('local:ping', 5)
                    "#,
                ),
            ],
        );
        let mut conv = HashMap::new();
        conv.insert("vimp_js".to_string(), ("1".to_string(), false));
        let mut rt = Runtime::new(conv);
        rt.start(&a).unwrap();
        rt.start(&j).unwrap();
        rt.start(&b).unwrap();
        rt.player_joined(7, "Ana", "127.0.0.1:1", None);
        rt.net_event(7, "j:net", &packed("return msgpack.pack_args('v', { k = 'w' })"));
        rt.net_event(7, "j:local", &packed("return msgpack.pack_args()"));
        fire(&rt, "j:local");
        assert!(rt.command("jscmd one two", 0));
        rt.player_connecting(9, "Bo", "127.0.0.1:2", None);
        rt.player_connecting(10, "Bad", "127.0.0.1:3", None);
        let (mut seen, mut out) = (Vec::new(), Vec::new());
        run_until(&mut rt, &mut seen, &mut out, |p, o| {
            p.iter().any(|s| s.contains("js later"))
                && p.iter().any(|s| s.contains("[j] state"))
                && o.iter().filter(|x| matches!(x, Out::Connect { verdict: Connect::Allow | Connect::Deny(_), .. })).count() == 2
        });
        let has = |s: &str| seen.iter().any(|x| x.contains(s));
        assert!(has("[js] Node.js v"), "{seen:#?}");
        assert!(has("[j] start j sum 5 lua side of j"), "{seen:#?}");
        assert!(has("[j] lib hi tiny 42 path function"), "{seen:#?}");
        assert!(has("[b] js double 42"), "{seen:#?}");
        assert!(has("[j] ping 5 from b"), "{seen:#?}");
        assert!(has("[a] lua got 6"), "{seen:#?}");
        assert!(has("[j] net from 7: v w Ana"), "{seen:#?}");
        assert!(has("[j] local source undefined"), "{seen:#?}");
        assert!(!seen.iter().any(|x| x.contains("local source 7")), "{seen:#?}");
        assert!(has("[j] cmd 0 one,two jscmd one two"), "{seen:#?}");
        assert!(has("[b] js later 2"), "{seen:#?}");
        assert!(has(r#"[j] timer ticks true players ["7"]"#), "{seen:#?}");
        assert!(has("[j] state 7 police"), "{seen:#?}");
        assert!(out.iter().any(|o| matches!(o, Out::ClientEvent { target: 7, name, .. } if name == "j:reply")), "{out:#?}");
        assert!(out.iter().any(|o| matches!(o, Out::State { bag, key, .. } if bag == "global" && key == "fromjs")), "{out:#?}");
        assert!(out.iter().any(|o| matches!(o, Out::Connect { id: 9, verdict: Connect::Wait(m) } if m.contains("checking Bo"))), "{out:#?}");
        assert!(out.iter().any(|o| matches!(o, Out::Connect { id: 9, verdict: Connect::Allow })), "{out:#?}");
        assert!(out.iter().any(|o| matches!(o, Out::Connect { id: 10, verdict: Connect::Deny(r) } if r == "no entry")), "{out:#?}");

        assert!(rt.stop("j"));
        let _ = rt.take_out();
        fire(&rt, "local:ping");
        assert!(!rt.command("jscmd x", 0));
        assert!(!prints(&mut rt).iter().any(|s| s.contains("ping")));
        rt.start(&j).unwrap();
        let p = prints(&mut rt);
        assert!(p.iter().any(|s| s.contains("[j] start j sum 5")), "{p:#?}");
        assert!(!p.iter().any(|s| s.contains("error")), "{p:#?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn javascript_errors_name_their_file_and_do_not_stop_the_others() {
        if !node_here() {
            return;
        }
        let root = tmp("jserr");
        let bad = res(
            &root,
            "bad",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_scripts { 'broken.js', 'thrower.js', 'fine.js' }\n"),
                ("broken.js", "this is not javascript (\n"),
                ("thrower.js", "on('boom', () => { throw new Error('kaboom'); });\nNoSuchNative();\n"),
                ("fine.js", "console.log('fine ran');\n"),
            ],
        );
        let mut conv = HashMap::new();
        conv.insert("vimp_js".to_string(), ("on".to_string(), false));
        let mut rt = Runtime::new(conv);
        rt.start(&bad).unwrap();
        fire(&rt, "boom");
        let p = prints(&mut rt);
        let has = |s: &str| p.iter().any(|x| x.contains(s));
        assert!(has("[bad] broken.js: ") && has("SyntaxError"), "{p:#?}");
        assert!(has("[bad] thrower.js: ") && has("NoSuchNative is not defined"), "{p:#?}");
        assert!(has("[bad] fine ran"), "{p:#?}");
        assert!(has("kaboom"), "{p:#?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn javascript_says_why_it_does_not_run_without_node() {
        let root = tmp("jsnonode");
        let r = res(&root, "r", &[("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 's.js'\n"), ("s.js", "console.log('no');\n")]);
        let mut conv = HashMap::new();
        conv.insert("vimp_js".to_string(), ("1".to_string(), false));
        conv.insert("vimp_js_node".to_string(), ("vimp-no-such-node-here".to_string(), false));
        let mut rt = Runtime::new(conv);
        rt.start(&r).unwrap();
        let p = prints(&mut rt);
        assert!(p.iter().any(|s| s.contains("[r] its JavaScript does not run: Node.js not found (vimp-no-such-node-here)")), "{p:#?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn csharp_built() -> Option<PathBuf> {
        static BUILT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
        BUILT
            .get_or_init(|| {
                let sdks = std::process::Command::new("dotnet").arg("--list-sdks").output().ok();
                let ok = sdks.is_some_and(|o| {
                    String::from_utf8_lossy(&o.stdout).lines().any(|l| l.split('.').next().and_then(|m| m.trim().parse::<u32>().ok()).is_some_and(|m| m >= crate::bridge::MIN_DOTNET))
                });
                if !ok {
                    eprintln!(".NET {} SDK not found: the C# tests are skipped", crate::bridge::MIN_DOTNET);
                    return None;
                }
                let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
                let out = repo.join("target").join("dotnet").join("test");
                let built = std::process::Command::new("dotnet")
                    .args(["build", "-c", "Release", "-nologo", "-v", "q", "-o"])
                    .arg(&out)
                    .arg(repo.join("dotnet").join("tests").join("Demo"))
                    .output()
                    .expect("dotnet build");
                assert!(built.status.success(), "dotnet build of the C# test resource failed:\n{}", String::from_utf8_lossy(&built.stdout));
                Some(out)
            })
            .clone()
    }

    fn csdemo(root: &std::path::Path, built: &std::path::Path) -> Resource {
        let r = res(
            root,
            "csdemo",
            &[
                ("fxmanifest.lua", "fx_version 'cerulean'\nserver_scripts { 'server.lua', 'csdemo.net.dll' }\n"),
                (
                    "server.lua",
                    r#"
                    exports('luaDouble', function(x) return x * 2 end)
                    exports('luaVec', function() return vector3(1.5, 2, 3) end)
                    AddEventHandler('csdemo:pong', function(s, n) print('lua got pong', s, n) end)
                    AddEventHandler('csdemo:go', function()
                        TriggerEvent('csdemo:ping', 'hi', 21)
                        TriggerEvent('csdemo:fromLua', { name = 'ana', list = { 1, 2, 3 } }, function(x) print('lua got', x) end)
                        print('lua calls cs export', exports.csdemo:csTriple(5))
                        TriggerEvent('csdemo:callLua')
                        TriggerEvent('csdemo:boom')
                        print('after boom still fine')
                        CreateThread(function() print('lua waits for cs async export', exports.csdemo:csLater(5)) end)
                    end)
                "#,
                ),
            ],
        );
        for f in ["csdemo.net.dll", "csdemo.net.pdb"] {
            std::fs::copy(built.join(f), r.dir.join(f)).unwrap();
        }
        r
    }

    fn csharp_on(built: &std::path::Path) -> HashMap<String, (String, bool)> {
        let mut conv = HashMap::new();
        conv.insert("vimp_csharp".to_string(), ("1".to_string(), false));
        let host = built.join("CitizenFX.Core.Server.dll").to_string_lossy().to_string();
        conv.insert("vimp_csharp_host".to_string(), (host, false));
        conv
    }

    #[test]
    fn csharp_resources_share_events_exports_and_commands_with_lua() {
        let Some(built) = csharp_built() else { return };
        let root = tmp("cs");
        let r = csdemo(&root, &built);
        let mut rt = Runtime::new(csharp_on(&built));
        rt.start(&r).unwrap();
        rt.player_joined(7, "Ana", "127.0.0.1:1", None);
        fire(&rt, "csdemo:go");
        rt.net_event(7, "csdemo:net", &packed("return msgpack.pack_args('hello')"));
        assert!(rt.command("cscmd a b", 0));
        assert!(rt.command("cscmd2 c d", 0));
        let (mut seen, mut out) = (Vec::new(), Vec::new());
        run_until(&mut rt, &mut seen, &mut out, |p, _| {
            ["ticked True after a delay", "own async export 2", "lua waits for cs async export"].iter().all(|w| p.iter().any(|s| s.contains(w)))
        });
        let has = |s: &str| seen.iter().any(|x| x.contains(s));
        assert!(has("[cs] .NET 1"), "{seen:#?}");
        assert!(has("[csdemo] cs started in csdemo"), "{seen:#?}");
        assert!(has("[csdemo] kvp csv"), "{seen:#?}");
        assert!(has("[csdemo] state hello"), "{seen:#?}");
        assert!(has("[csdemo] in parts"), "{seen:#?}");
        assert!(has("[csdemo] cs got ping hi 21"), "{seen:#?}");
        assert!(has("[csdemo] lua got pong hi 42"), "{seen:#?}");
        assert!(has("[csdemo] cs got map ana 3 2"), "{seen:#?}");
        assert!(has("[csdemo] lua got answer from cs"), "{seen:#?}");
        assert!(has("[csdemo] lua calls cs export 15"), "{seen:#?}");
        assert!(has("[csdemo] lua waits for cs async export 6"), "{seen:#?}");
        assert!(has("[csdemo] lua export 42 vec 1.5 2 3"), "{seen:#?}");
        assert!(has("[csdemo] error: event csdemo:boom: System.InvalidOperationException: kaboom from cs"), "{seen:#?}");
        assert!(has("[csdemo] after boom still fine"), "{seen:#?}");
        assert!(has("[csdemo] net from 7 Ana: hello"), "{seen:#?}");
        assert!(has("[csdemo] cscmd 0 2 cscmd a b"), "{seen:#?}");
        assert!(has("[csdemo] cscmd2 0 c,d cscmd2 c d"), "{seen:#?}");
        assert!(out.iter().any(|o| matches!(o, Out::ClientEvent { target: 7, name, .. } if name == "csdemo:reply")), "{out:#?}");
        assert!(out.iter().any(|o| matches!(o, Out::State { bag, key, .. } if bag == "global" && key == "fromcs")), "{out:#?}");

        assert!(rt.stop("csdemo"));
        let _ = rt.take_out();
        assert!(!rt.command("cscmd x", 0));
        rt.start(&r).unwrap();
        let p = prints(&mut rt);
        assert!(p.iter().any(|s| s.contains("[csdemo] cs started in csdemo")), "{p:#?}");
        assert!(!p.iter().any(|s| s.contains("error")), "{p:#?}");
        assert!(rt.command("cscmd again", 0));
        assert!(prints(&mut rt).iter().any(|s| s.contains("cscmd 0 1 cscmd again")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn csharp_says_why_it_does_not_run() {
        let root = tmp("csno");
        let r = res(&root, "r", &[("fxmanifest.lua", "fx_version 'cerulean'\nserver_script 'r.net.dll'\n"), ("r.net.dll", "not an assembly")]);
        let mut rt = Runtime::new(HashMap::new());
        rt.start(&r).unwrap();
        let p = prints(&mut rt);
        assert!(p.iter().any(|s| s.contains("[r] C# assemblies skipped: they run with `set vimp_csharp 1`")), "{p:#?}");
        rt.stop("r");
        let mut conv = HashMap::new();
        conv.insert("vimp_csharp".to_string(), ("1".to_string(), false));
        conv.insert("vimp_csharp_host".to_string(), (root.join("nothing.dll").to_string_lossy().to_string(), false));
        let mut rt = Runtime::new(conv);
        rt.start(&r).unwrap();
        let p = prints(&mut rt);
        assert!(p.iter().any(|s| s.contains("[r] its C# does not run: the C# host is not there")), "{p:#?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
