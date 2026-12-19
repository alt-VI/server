//! Resources, as FiveM lays them out: a folder with an `fxmanifest.lua` (or the older
//! `__resource.lua`) that lists its client, server and shared scripts and its files, started from
//! `server.cfg` with `ensure`/`start`, with convars set there by `set`/`setr`/`sets`.
//!
//! This reads the manifest without running Lua: it understands the forms manifests use
//! (`key 'value'`, `key "value"`, `key { 'a', 'b' }`, nested tables, comments, globs). The Lua
//! runtime runs the scripts; it does not need to run the manifest.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// One value of a manifest directive.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Str(String),
    List(Vec<Val>),
}

impl Val {
    /// Every string inside, in order (a table's strings, flattened).
    pub fn strings(&self) -> Vec<String> {
        match self {
            Val::Str(s) => vec![s.clone()],
            Val::List(v) => v.iter().flat_map(|x| x.strings()).collect(),
        }
    }
}

/// The directives of a manifest, in order. A directive may repeat (`client_script` twice).
#[derive(Debug, Default, Clone)]
pub struct Manifest {
    pub directives: Vec<(String, Val)>,
}

impl Manifest {
    /// Every string of every directive named one of `keys`, in order.
    pub fn all(&self, keys: &[&str]) -> Vec<String> {
        self.directives.iter().filter(|(k, _)| keys.contains(&k.as_str())).flat_map(|(_, v)| v.strings()).collect()
    }

    pub fn first(&self, key: &str) -> Option<String> {
        self.all(&[key]).into_iter().next()
    }

    pub fn client_scripts(&self) -> Vec<String> {
        self.all(&["client_script", "client_scripts"])
    }
    pub fn server_scripts(&self) -> Vec<String> {
        self.all(&["server_script", "server_scripts"])
    }
    pub fn shared_scripts(&self) -> Vec<String> {
        self.all(&["shared_script", "shared_scripts"])
    }
    pub fn files(&self) -> Vec<String> {
        self.all(&["file", "files"])
    }
    pub fn dependencies(&self) -> Vec<String> {
        self.all(&["dependency", "dependencies"])
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Open,
    Close,
    Comma,
    /// Anything else (parentheses, `=`, numbers): kept so a directive does not swallow it.
    Other(char),
}

fn long_bracket(b: &[char], i: usize) -> Option<(usize, usize)> {
    // `[[`, `[=[`, ...: returns (level, index after the opening bracket).
    if b.get(i) != Some(&'[') {
        return None;
    }
    let mut j = i + 1;
    while b.get(j) == Some(&'=') {
        j += 1;
    }
    (b.get(j) == Some(&'[')).then_some((j - i - 1, j + 1))
}

fn close_long(b: &[char], from: usize, level: usize) -> (String, usize) {
    let mut i = from;
    while i < b.len() {
        if b[i] == ']' {
            let mut j = i + 1;
            let mut l = 0;
            while b.get(j) == Some(&'=') {
                j += 1;
                l += 1;
            }
            if l == level && b.get(j) == Some(&']') {
                return (b[from..i].iter().collect(), j + 1);
            }
        }
        i += 1;
    }
    (b[from..].iter().collect(), b.len())
}

fn lex(src: &str) -> Vec<Tok> {
    let b: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_whitespace() || c == ';' {
            i += 1;
        } else if c == '-' && b.get(i + 1) == Some(&'-') {
            i += 2;
            if let Some((level, after)) = long_bracket(&b, i) {
                i = close_long(&b, after, level).1;
            } else {
                while i < b.len() && b[i] != '\n' {
                    i += 1;
                }
            }
        } else if c == '\'' || c == '"' {
            let mut s = String::new();
            i += 1;
            while i < b.len() && b[i] != c {
                if b[i] == '\\' && i + 1 < b.len() {
                    i += 1;
                    s.push(match b[i] {
                        'n' => '\n',
                        't' => '\t',
                        o => o,
                    });
                } else {
                    s.push(b[i]);
                }
                i += 1;
            }
            i += 1;
            out.push(Tok::Str(s));
        } else if let Some((level, after)) = long_bracket(&b, i) {
            let (s, next) = close_long(&b, after, level);
            out.push(Tok::Str(s));
            i = next;
        } else if c.is_alphabetic() || c == '_' {
            let st = i;
            while i < b.len() && (b[i].is_alphanumeric() || b[i] == '_') {
                i += 1;
            }
            out.push(Tok::Ident(b[st..i].iter().collect()));
        } else {
            out.push(match c {
                '{' => Tok::Open,
                '}' => Tok::Close,
                ',' => Tok::Comma,
                o => Tok::Other(o),
            });
            i += 1;
        }
    }
    out
}

/// A table: strings, nested tables; `key = value` entries keep their value (the key is dropped,
/// as for `convar_category`'s rows).
fn table(t: &[Tok], mut i: usize) -> (Val, usize) {
    let mut v = Vec::new();
    let mut depth_skip = 0;
    while i < t.len() {
        match &t[i] {
            Tok::Close if depth_skip == 0 => return (Val::List(v), i + 1),
            Tok::Open => {
                let (inner, next) = table(t, i + 1);
                v.push(inner);
                i = next;
                continue;
            }
            Tok::Str(s) => v.push(Val::Str(s.clone())),
            Tok::Other('(') => depth_skip += 1,
            Tok::Other(')') => depth_skip = (depth_skip as i32 - 1).max(0) as usize,
            _ => {}
        }
        i += 1;
    }
    (Val::List(v), i)
}

pub fn parse_manifest(src: &str) -> Manifest {
    let t = lex(src);
    let mut m = Manifest::default();
    let mut i = 0;
    while i < t.len() {
        if let Tok::Ident(k) = &t[i] {
            // `key 'v'`, `key { ... }`, also `key('v')` / `key({ ... })`.
            let mut j = i + 1;
            let paren = t.get(j) == Some(&Tok::Other('('));
            if paren {
                j += 1;
            }
            match t.get(j) {
                Some(Tok::Str(s)) => {
                    // `convar_category 'Name' { ... }`: a name, then a table (a curried call).
                    if t.get(j + 1) == Some(&Tok::Open) {
                        let (v, next) = table(&t, j + 2);
                        m.directives.push((k.clone(), Val::List(vec![Val::Str(s.clone()), v])));
                        i = next;
                    } else {
                        m.directives.push((k.clone(), Val::Str(s.clone())));
                        i = j + 1;
                    }
                    continue;
                }
                Some(Tok::Open) => {
                    let (v, next) = table(&t, j + 1);
                    m.directives.push((k.clone(), v));
                    i = next;
                    continue;
                }
                _ => {}
            }
        }
        i += 1;
    }
    m
}

/// Does `path` (with `/`) match `pat`? `*` is any run within one folder, `?` one character,
/// `**` any number of folders.
pub fn glob_match(pat: &str, path: &str) -> bool {
    fn seg(p: &[char], s: &[char]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some('*') => (0..=s.len()).any(|k| seg(&p[1..], &s[k..])),
            Some('?') => !s.is_empty() && seg(&p[1..], &s[1..]),
            Some(c) => s.first() == Some(c) && seg(&p[1..], &s[1..]),
        }
    }
    fn parts(p: &[&str], s: &[&str]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(&"**") => (0..=s.len()).any(|k| parts(&p[1..], &s[k..])),
            Some(x) => {
                !s.is_empty() && seg(&x.chars().collect::<Vec<_>>(), &s[0].chars().collect::<Vec<_>>()) && parts(&p[1..], &s[1..])
            }
        }
    }
    let p: Vec<&str> = pat.split('/').filter(|x| !x.is_empty() && *x != ".").collect();
    let s: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
    parts(&p, &s)
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        if p.is_dir() {
            walk(root, &p, out);
        } else if let Ok(rel) = p.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// The files of `dir` the patterns name, in the patterns' order, each once.
/// A pattern starting with `@` points into another resource; it is returned as is.
pub fn expand(dir: &Path, pats: &[String]) -> Vec<String> {
    let mut all = Vec::new();
    walk(dir, dir, &mut all);
    let mut out: Vec<String> = Vec::new();
    for pat in pats {
        let pat = pat.replace('\\', "/");
        if pat.starts_with('@') {
            out.push(pat);
            continue;
        }
        if !pat.contains(['*', '?']) {
            let clean = pat.trim_start_matches("./").to_string();
            if !out.contains(&clean) {
                out.push(clean);
            }
            continue;
        }
        for f in &all {
            if glob_match(&pat, f) && !out.contains(f) {
                out.push(f.clone());
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct Resource {
    pub name: String,
    pub dir: PathBuf,
    pub manifest: Manifest,
}

impl Resource {
    pub fn load(name: &str, dir: &Path) -> Result<Resource, String> {
        let mf = ["fxmanifest.lua", "__resource.lua"].iter().map(|f| dir.join(f)).find(|p| p.is_file());
        let Some(mf) = mf else { return Err(format!("{name}: no fxmanifest.lua in {}", dir.display())) };
        let src = std::fs::read_to_string(&mf).map_err(|e| format!("{name}: {e}"))?;
        Ok(Resource { name: name.to_string(), dir: dir.to_path_buf(), manifest: parse_manifest(&src) })
    }

    /// The scripts the server runs: shared first, then server (FiveM's order).
    pub fn server_files(&self) -> Vec<String> {
        let mut p = self.manifest.shared_scripts();
        p.extend(self.manifest.server_scripts());
        expand(&self.dir, &p)
    }

    /// The scripts each client runs: shared first, then client.
    pub fn client_scripts(&self) -> Vec<String> {
        let mut p = self.manifest.shared_scripts();
        p.extend(self.manifest.client_scripts());
        expand(&self.dir, &p)
    }

    /// What goes to each client: its scripts, then `files` (and the `ui_page`), each once.
    pub fn client_files(&self) -> Vec<String> {
        let mut v = self.client_scripts();
        let mut extra = self.manifest.files();
        extra.extend(self.manifest.first("ui_page"));
        for f in expand(&self.dir, &extra) {
            if !v.contains(&f) {
                v.push(f);
            }
        }
        v.retain(|f| !f.starts_with('@'));
        v
    }

    /// The convars this manifest declares with defaults (`convar_category`), as (name, default).
    pub fn declared_convars(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (k, v) in &self.manifest.directives {
            if k != "convar_category" {
                continue;
            }
            // convar_category 'Name' { "desc", { { "label", "$name", "CV_TYPE", "default" }, ... } }
            fn rows(v: &Val, out: &mut Vec<(String, String)>) {
                if let Val::List(items) = v {
                    let strs: Vec<&str> = items.iter().filter_map(|x| if let Val::Str(s) = x { Some(s.as_str()) } else { None }).collect();
                    if let Some(i) = strs.iter().position(|s| s.starts_with('$')) {
                        if let Some(def) = strs.get(i + 2) {
                            out.push((strs[i][1..].to_string(), def.to_string()));
                        }
                    }
                    for x in items {
                        rows(x, out);
                    }
                }
            }
            rows(v, &mut out);
        }
        out
    }
}

/// What `server.cfg` says: which resources to start, in order, and the convars.
#[derive(Debug, Default, Clone)]
pub struct ServerCfg {
    pub start: Vec<String>,
    /// name -> (value, replicated to clients)
    pub convars: BTreeMap<String, (String, bool)>,
    /// Lines it did not understand, for the console.
    pub ignored: Vec<String>,
    /// The names set with `sets`: public server information (info.json), in order.
    pub info: Vec<String>,
    /// `endpoint_add_udp` / `endpoint_add_tcp` addresses, in order (FXServer listens on each; we
    /// take the first UDP one, and TCP is always the same port).
    pub endpoints: Vec<String>,
    /// `load_server_icon <file>`: the PNG the server lists show beside the name, relative to the cfg that names it.
    pub icon: Option<PathBuf>,
    /// `load_server_banner <file>`: the wide PNG the server lists show over its details, relative to the cfg.
    pub banner: Option<PathBuf>,
}

impl ServerCfg {
    /// A convar's value, if the cfg set it.
    pub fn var(&self, name: &str) -> Option<&str> {
        self.convars.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.0.as_str())
    }
}

/// Splits a cfg line into words; quotes group words.
pub fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut had = false;
    for c in line.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                had = true;
            }
            None if c.is_whitespace() => {
                if had || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    had = false;
                }
            }
            None => cur.push(c),
        }
    }
    if had || !cur.is_empty() {
        out.push(cur);
    }
    out
}

impl ServerCfg {
    pub fn load(path: &Path) -> Result<ServerCfg, String> {
        let mut c = ServerCfg::default();
        c.exec(path, 0)?;
        Ok(c)
    }

    fn exec(&mut self, path: &Path, depth: u32) -> Result<(), String> {
        let src = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new("."));
        for raw in src.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
                continue;
            }
            let w = words(line);
            match (w[0].to_ascii_lowercase().as_str(), w.len()) {
                ("ensure" | "start" | "restart", n) if n >= 2 => {
                    if !self.start.contains(&w[1]) {
                        self.start.push(w[1].clone());
                    }
                }
                ("stop", n) if n >= 2 => self.start.retain(|r| r != &w[1]),
                (k @ ("set" | "sets"), n) if n >= 3 => {
                    self.convars.insert(w[1].clone(), (w[2..].join(" "), false));
                    self.info.retain(|x| x != &w[1]);
                    if k == "sets" {
                        self.info.push(w[1].clone());
                    }
                }
                ("setr", n) if n >= 3 => {
                    self.convars.insert(w[1].clone(), (w[2..].join(" "), true));
                }
                ("exec", n) if n >= 2 && depth < 8 => self.exec(&base.join(&w[1]), depth + 1)?,
                ("load_server_icon", n) if n >= 2 => self.icon = Some(base.join(&w[1])),
                ("load_server_banner", n) if n >= 2 => self.banner = Some(base.join(&w[1])),
                ("endpoint_add_udp" | "endpoint_add_tcp", n) if n >= 2 => {
                    if !self.endpoints.contains(&w[1]) {
                        self.endpoints.push(w[1].clone());
                    }
                }
                // `sv_hostname "Name"`, `sv_maxclients 32`: FXServer's own convars, set without `set`.
                (k, n) if n >= 2 && k.starts_with("sv_") => {
                    self.convars.insert(w[0].clone(), (w[1..].join(" "), false));
                }
                _ => self.ignored.push(line.to_string()),
            }
        }
        Ok(())
    }
}

/// Finds a resource folder by name under `root`: FiveM allows `[category]` folders to group them.
pub fn find_resource(root: &Path, name: &str) -> Option<PathBuf> {
    let direct = root.join(name);
    if direct.join("fxmanifest.lua").is_file() || direct.join("__resource.lua").is_file() {
        return Some(direct);
    }
    let rd = std::fs::read_dir(root).ok()?;
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.starts_with('[') && n.ends_with(']') && e.path().is_dir() {
            if let Some(p) = find_resource(&e.path(), name) {
                return Some(p);
            }
        }
    }
    None
}

/// The started resources, in start order (dependencies first), and the convars.
#[derive(Debug, Default)]
pub struct Loaded {
    pub resources: Vec<Resource>,
    pub convars: HashMap<String, (String, bool)>,
    pub log: Vec<String>,
}

/// Convars in `server.cfg` that configure client-side sync and transport behavior.
/// Replicated automatically to every connecting client even when written with `set` instead of `setr`,
/// so server owners only need to edit `server.cfg` (no per-player `vimp.ini` edits required).
pub const CLIENT_SYNC_CONVARS: &[&str] = &[
    // Existing client sync tuning
    "vimp_pose_hz",
    // A late pose's step eased out over this, and how long a person is carried past its newest pose (client/blend.h)
    "vimp_error_blend_ms",
    "vimp_ped_run_on_ms",
    // How many times a second each kind of sync data goes (client/syncrates.h)
    "vimp_sync_hz",
    "vimp_npc_rate",
    "vimp_traffic_hz",
    "vimp_aim_hz",
    "vimp_controls_hz",
    "vimp_motion_hz",
    "vimp_delay_ms",
    "vimp_delay_max_ms",
    "vimp_catchup_rate",
    "vimp_trim_max_m",
    "vimp_blend_as",
    "vimp_catchup_mode",
    "vimp_walk_order",
    "vimp_ahead_cap",
    // How a remote player's jump is played (0-24, jump_mode's ways): the jumptest resource's A/B
    "vimp_jump_style",
    "players_only",
    "empty_world",
    "vimp_world_sweep_new",
    // Phase 0 (client-side transport tuning)
    "vimp_max_dgram_bytes",
    // Phase 1 (cheap & visible)
    "vimp_npc_outfit_ref",
    "vimp_player_outfit_ref",
    "vimp_ped_activity_sync",
    "vimp_veh_horn",
    "vimp_veh_indicators",
    "vimp_veh_engine",
    "vimp_veh_siren",
    "vimp_veh_radio",
    "vimp_veh_locks",
    // Phase 2 (NPC behavior)
    "vimp_npc_reactions",
    "vimp_npc_dedup",
    // Phase 3 (traffic)
    "vimp_traffic_radius",
    // Phase 4 (police & crime)
    "vimp_wanted_sync",
    "vimp_npc_combat_sync",
    "vimp_robbery_sync",
    "vimp_alarm_sync",
    // Phase 5 (player & vehicle polish)
    "vimp_reload_sync",
    "vimp_melee_guarded",
    "vimp_loadout_sync",
    "vimp_gadget_sync",
    "vimp_point_sync",
    "vimp_look_sync",
    "vimp_teleport_mark",
    "vimp_down_sync",
    "vimp_block_slowmo",
    "vimp_ladder_sync",
    "vimp_driveby_sync",
    "vimp_veh_bikes",
    "vimp_veh_boats",
    "vimp_veh_aircraft",
    "vimp_veh_damage_sync",
    "vimp_ped_props_sync",
    "vimp_injured_walk_sync",
    "vimp_projectile_sync",
    "vimp_parachute_sync",
    // Phase 6 (diagnostics)
    "vimp_sync_scoreboard",
];

/// Whether `name` is a server-driven client sync convar that should always replicate to clients.
pub fn is_client_sync_convar(name: &str) -> bool {
    CLIENT_SYNC_CONVARS.iter().any(|c| c.eq_ignore_ascii_case(name))
}

/// Reads `server.cfg` and every resource it starts from `root`. Problems go to `log`;
/// a resource that cannot be read is left out, not the whole server.
pub fn load(cfg: &ServerCfg, root: &Path) -> Loaded {
    let mut l = Loaded::default();
    for (k, v) in &cfg.convars {
        if is_client_sync_convar(k) {
            l.convars.insert(k.to_ascii_lowercase(), (v.0.clone(), true));
        } else {
            l.convars.insert(k.clone(), v.clone());
        }
    }
    let mut stack: Vec<String> = Vec::new();
    fn add(name: &str, root: &Path, l: &mut Loaded, stack: &mut Vec<String>) {
        if l.resources.iter().any(|r| r.name == name) || stack.iter().any(|s| s == name) {
            return;
        }
        let Some(dir) = find_resource(root, name) else {
            l.log.push(format!("resource {name}: not found in {}", root.display()));
            return;
        };
        match Resource::load(name, &dir) {
            Ok(r) => {
                stack.push(name.to_string());
                for d in r.manifest.dependencies() {
                    // `/onesync`, `/server:1234`: server features, not resources.
                    if d.starts_with('/') {
                        continue;
                    }
                    add(&d, root, l, stack);
                }
                stack.pop();
                for (k, def) in r.declared_convars() {
                    l.convars.entry(k).or_insert((def, false));
                }
                for f in r.server_files().iter().chain(r.client_files().iter()) {
                    if !f.starts_with('@') && !r.dir.join(f).is_file() {
                        l.log.push(format!("resource {name}: missing file {f}"));
                    }
                }
                l.log.push(format!(
                    "resource {name}: {} server script(s), {} client file(s)",
                    r.server_files().len(),
                    r.client_files().len()
                ));
                l.resources.push(r);
            }
            Err(e) => l.log.push(format!("resource {e}")),
        }
    }
    for name in &cfg.start {
        add(name, root, &mut l, &mut stack);
    }
    l
}

#[cfg(test)]
mod tests {
    use super::*;

    const PMA_LIKE: &str = r#"
game 'common'
fx_version 'cerulean'
author 'someone'
description 'VOIP built using FiveM\'s built in mumble.'
dependencies {
    '/onesync',
}
lua54 'yes'
shared_script 'shared.lua'
client_scripts {
    'client/utils/*',
    'client/init/proximity.lua',
    'client/init/init.lua',
    'client/module/*.lua',
    'client/*.lua',
}
server_scripts {
    'server/**/*.lua',
    'server/**/*.js'
}
--[[ a long
comment ]]
files {
    'ui/*.ogg',
    'ui/index.html',
}
ui_page 'ui/index.html'
provides { 'mumble-voip', 'tokovoip' }
convar_category 'PMA-Voice' {
    "PMA-Voice Configuration Options",
    {
        { "Use native audio", "$voice_useNativeAudio", "CV_BOOL", "false" },
        { "Radio key", "$voice_defaultRadio", "CV_STRING", "LMENU" },
    }
}
"#;

    #[test]
    fn reads_a_pma_voice_style_manifest() {
        let m = parse_manifest(PMA_LIKE);
        assert_eq!(m.first("fx_version").as_deref(), Some("cerulean"));
        assert_eq!(m.first("description").as_deref(), Some("VOIP built using FiveM's built in mumble."));
        assert_eq!(m.shared_scripts(), vec!["shared.lua"]);
        assert_eq!(m.client_scripts().len(), 5);
        assert_eq!(m.server_scripts(), vec!["server/**/*.lua", "server/**/*.js"]);
        assert_eq!(m.dependencies(), vec!["/onesync"]);
        assert_eq!(m.first("ui_page").as_deref(), Some("ui/index.html"));
        assert_eq!(m.all(&["provides"]), vec!["mumble-voip", "tokovoip"]);
        let r = Resource { name: "x".into(), dir: PathBuf::new(), manifest: m };
        assert_eq!(
            r.declared_convars(),
            vec![("voice_useNativeAudio".into(), "false".into()), ("voice_defaultRadio".into(), "LMENU".into())]
        );
    }

    #[test]
    fn globs() {
        assert!(glob_match("client/*.lua", "client/main.lua"));
        assert!(!glob_match("client/*.lua", "client/init/main.lua"));
        assert!(glob_match("client/utils/*", "client/utils/a.lua"));
        assert!(glob_match("server/**/*.lua", "server/main.lua"));
        assert!(glob_match("server/**/*.lua", "server/module/a/b.lua"));
        assert!(!glob_match("server/**/*.lua", "server/mute.js"));
        assert!(glob_match("ui/*.ogg", "ui/on.ogg"));
    }

    #[test]
    fn cfg_words_and_commands() {
        assert_eq!(words(r#"set sv_hostname "My VIMP server""#), vec!["set", "sv_hostname", "My VIMP server"]);
        assert_eq!(words("setr voice_useNativeAudio false"), vec!["setr", "voice_useNativeAudio", "false"]);
    }

    #[test]
    fn loads_resources_from_a_folder() {
        let root = std::env::temp_dir().join(format!("vimp-res-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let w = |p: &str, s: &str| {
            let f = root.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, s).unwrap();
        };
        w("resources/[voice]/voice/fxmanifest.lua", "fx_version 'cerulean'\ndependency 'base'\nshared_script 'shared.lua'\nclient_scripts { 'client/*.lua' }\nserver_script 'server/main.lua'\n");
        w("resources/[voice]/voice/shared.lua", "Cfg = {}");
        w("resources/[voice]/voice/client/a.lua", "");
        w("resources/[voice]/voice/client/b.lua", "");
        w("resources/[voice]/voice/server/main.lua", "");
        w("resources/base/fxmanifest.lua", "fx_version 'cerulean'\nserver_script 'missing.lua'\n");
        w("server.cfg", "# comment\nsetr voice_enableUi 0\nset sv_hostname \"VI:MP test\"\nsv_maxclients 12\nendpoint_add_tcp \"0.0.0.0:7790\"\nendpoint_add_udp \"0.0.0.0:7790\"\nensure voice\nexec extra.cfg\nfoo bar\n");
        w("extra.cfg", "ensure nope\n");
        let cfg = ServerCfg::load(&root.join("server.cfg")).unwrap();
        assert_eq!(cfg.start, vec!["voice", "nope"]);
        assert_eq!(cfg.convars["voice_enableUi"], ("0".into(), true));
        assert_eq!(cfg.ignored, vec!["foo bar"]);
        assert_eq!(cfg.var("sv_hostname"), Some("VI:MP test"));
        assert_eq!(cfg.var("SV_MAXCLIENTS"), Some("12"));
        assert_eq!(cfg.endpoints, vec!["0.0.0.0:7790"]);
        let l = load(&cfg, &root.join("resources"));
        let names: Vec<&str> = l.resources.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["base", "voice"]);
        let voice = &l.resources[1];
        assert_eq!(voice.client_files(), vec!["shared.lua", "client/a.lua", "client/b.lua"]);
        assert_eq!(voice.server_files(), vec!["shared.lua", "server/main.lua"]);
        assert!(l.log.iter().any(|s| s.contains("base: missing file missing.lua")));
        assert!(l.log.iter().any(|s| s.contains("nope: not found")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn client_sync_convars_auto_replicate_from_set() {
        let root = std::env::temp_dir().join(format!("vimp-sync-cfg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("server.cfg"),
            "set vimp_veh_horn on\nset VIMP_SYNC_SCOREBOARD 1\nset vimp_delay_max_ms 700\nset sv_hostname \"Private\"\n",
        )
        .unwrap();
        let cfg = ServerCfg::load(&root.join("server.cfg")).unwrap();
        let l = load(&cfg, &root.join("resources"));
        assert_eq!(l.convars.get("vimp_veh_horn"), Some(&("on".to_string(), true)));
        assert_eq!(l.convars.get("vimp_sync_scoreboard"), Some(&("1".to_string(), true)));
        assert_eq!(l.convars.get("vimp_delay_max_ms"), Some(&("700".to_string(), true)));
        assert_eq!(l.convars.get("sv_hostname"), Some(&("Private".to_string(), false)));
        let _ = std::fs::remove_dir_all(&root);
    }
}
