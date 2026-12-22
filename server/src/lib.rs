//! The VI:MP server's logic, with no socket: datagrams in, datagrams out. main.rs puts it on a
//! UDP socket; the tests put it on a simulated network.
//!
//! It knows the entities (players and what they claim), keeps the latest pose and the latest
//! version of every node of each, and gives each player what is in range: SNAPSHOTs of poses
//! tick_hz times a second (20 by default), and, reliably, the entities coming into range with all their nodes, the
//! nodes that change and the events that happen. It simulates nothing.

pub mod ace;
pub mod admin;
pub mod bans;
pub mod bridge;
pub mod combat;
pub mod crime;
pub mod db;
pub mod deferral;
pub mod entities;
pub mod features;
pub mod drops;
pub mod http;
pub mod ident;
pub mod integrity;
pub mod keys;
pub mod luaval;
pub mod manager;
pub mod master;
pub mod outfits;
pub mod pvp;
pub mod ratelimit;
pub mod spatial;
pub mod resources;
pub mod script;
pub mod sync;
pub mod traffic;
pub mod world;
pub mod world_objects;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;

use vimp_proto::{blob, latent, seal, sha256};
use vimp_proto::{
    newer16, read_info_request, read_shot, read_vehicle, Item, Moved, Msg, Pose, RelRecv, RelSend, ServerInfo, DEFAULT_RANGE,
    DEFAULT_TICK_HZ, ENTITY_PED, ENTITY_PLAYER, ENTITY_VEHICLE, EVENT_SHOOT, MAX_RANGE, MAX_TICK_HZ, MIN_RANGE, MIN_TICK_HZ, NODE_IDENTITY,
    NODE_HEALTH, NODE_VEHICLE, NODE_WEAPON, RANGE_HYSTERESIS, VA_MUTED, VERSION, VF_PROXIMITY,
};

pub const TICK_HZ: u16 = DEFAULT_TICK_HZ;
/// Long enough for a game that stalls while it loads or makes a ped (the client pings from its own thread).
pub const TIMEOUT_MS: u64 = 20_000;
/// The drop reason of a session replaced by the same player joining again (FiveM: "Reconnecting").
pub const RECONNECTED: &str = "reconnecting";
/// Session numbers of earlier starts remembered per address (a HELLO with one of them is ignored).
pub const REPLACED_KEPT: usize = 4;
/// How long a kicked player's PINGs are answered with REFUSE again, in case the first was lost.
pub const KICKED_MEMORY_MS: u64 = 30_000;

/// A player just put out: its REFUSE, and the session it was for.
struct Kicked {
    session: Option<u64>,
    refuse: Vec<u8>,
    until: u64,
}

/// What the ban list may know a client by, as GetPlayerIdentifiers gives them: `license:` of its
/// install key, `vimp:<name>` and `ip:`.
fn identifiers_of(from: SocketAddr, name: &str, license: Option<&str>) -> Vec<String> {
    let mut v: Vec<String> = license.iter().map(|l| format!("license:{l}")).collect();
    v.push(format!("vimp:{name}"));
    v.push(format!("ip:{}", from.ip()));
    v
}
/// Entries per snapshot datagram at most (43 bytes each: under 1200 bytes; fewer when vehicles' spins ride along,
/// vimp_proto::snapshot_chunks).
pub const PER_PACKET: usize = 27;
/// Entities a player may claim besides its own.
pub const MAX_CLAIMS: usize = 16;
/// People (ENTITY_PED) one player may share at once: vimp_npc_max, default and ceiling.
pub const DEFAULT_NPC_CLAIMS: usize = 24;
pub const MAX_NPC_CLAIMS: usize = 64;
/// The most poses of one entity a snapshot carries besides its newest (those that came since the last tick).
pub const FRESH_KEPT: usize = 3;
/// Chat: at most this many lines from one player in `CHAT_WINDOW_MS`.
pub const CHAT_BURST: usize = 5;
pub const CHAT_WINDOW_MS: u64 = 5_000;
/// Voice: the farthest a VF_PROXIMITY frame reaches, whatever the speaker asks (metres).
pub const MAX_VOICE_RANGE: f32 = 100.0;
/// Voice: frames a player may send in one second (50 is 20 ms frames; the rest is slack).
pub const MAX_VOICE_PER_S: u32 = 75;
/// Voice: how often a speaker is told what became of its frames (VOICE_ACK), in milliseconds.
pub const VOICE_ACK_MS: u64 = 250;
/// Vehicles (blob::KIND_OWNER): a player handed a vehicle that sends no pose of it within this long loses it to
/// the next nearest player who can take it, or to the server (which keeps it still).
pub const HANDOVER_MS: u64 = 2_000;
/// The farthest (metres) a vehicle is handed to a player when its driver gets out or its owner leaves.
pub const OWNER_REACH: f32 = 150.0;
/// The farthest (metres) a player may be from a vehicle to be given one of its seats.
pub const SEAT_REACH: f32 = 12.0;
/// A seat given on request is held this long for the player's VEHICLE node to say they sit there.
pub const SEAT_HOLD_MS: u64 = 10_000;
/// After a jack, how long the player pulled out may still name that seat in its VEHICLE node (its game takes a
/// moment to get its ped out) without taking it back.
pub const JACK_HOLD_MS: u64 = 6_000;
/// A vehicle the server keeps (its owner left, no one near could take it) goes after this long, unless
/// vimp_vehicle_keep says otherwise (`Config::vehicle_keep_ms`).
pub const KEPT_MS: u64 = 300_000;
/// vimp_vehicle_keep's default: vehicles left parked stay in everyone's game this long (30 minutes).
pub const DEFAULT_VEHICLE_KEEP_MS: u64 = 30 * 60_000;
/// The most vehicles the server keeps at once: past it the one kept longest goes.
pub const MAX_KEPT: usize = 256;
/// A driverless vehicle (or shared person) whose owner is farther than AREA_LEAVE goes to a
/// capable player who has stayed within AREA_JOIN of it for AREA_DWELL_MS (the hysteresis keeps it from changing
/// hands at the edge); a vehicle the server holds (owner 0) goes to the first capable player within AREA_JOIN.
/// Checked every AREA_EVERY_MS.
pub const AREA_JOIN: f32 = 60.0;
pub const AREA_LEAVE: f32 = 100.0;
pub const AREA_DWELL_MS: u64 = 5_000;
pub const AREA_EVERY_MS: u64 = 1_000;
/// What a client may write to its own state bag (KIND_STATE): the key, the packed value, and how often (a token
/// bucket: STATE_RATE a second, STATE_BURST at once). Each write is rebroadcast to every client.
pub const STATE_MAX_KEY: usize = 128;
pub const STATE_MAX_VALUE: usize = 4096;
pub const STATE_RATE: f64 = 10.0;
pub const STATE_BURST: f64 = 20.0;

#[derive(Debug, Clone)]
pub struct Config {
    pub max: usize,
    /// Ticks (snapshots) per second, MIN_TICK_HZ to MAX_TICK_HZ (`Config::set_tick_hz`).
    pub tick_hz: u16,
    /// Seen within range_in metres, until beyond range_out (`Config::set_range`).
    pub range_in: f32,
    pub range_out: f32,
    /// The name the server list shows.
    pub name: String,
    /// Where freeroam players start (x, y, z, heading); None: where their game puts them.
    pub spawn: Option<[f32; 4]>,
    /// sv_password: players must send it in their HELLO to join. None or empty: anyone joins.
    pub password: Option<String>,
    /// vimp_pvp: who may hurt whom (`pvp`).
    pub pvp: pvp::Rule,
    /// vimp_jacking: a player may take a seat from another player (blob::SEAT_REQUEST_JACK). Off: such a request
    /// is refused as taken, as before.
    pub jacking: bool,
    /// vimp_weapon_drops (on by default): weapons players drop lie on the ground for everyone and can be picked up
    /// (`drops`). Off: the server answers no HELLO_DROPS, so clients drop nothing.
    pub weapon_drops: bool,
    /// vimp_client_logs (off by default): players' games that offer their log (HELLO_LOGS) are asked for it and send
    /// it as KIND_LOG; it goes to `client_logs_dir`/<date>/<time>-<name>-id<id>.log (UTC), one file per visit, for the
    /// server's owner to read when something went wrong. Each player is told so in the chat.
    pub client_logs: bool,
    /// vimp_client_logs_dir: where those files go (default client-logs, beside the server).
    pub client_logs_dir: String,
    /// vimp_client_log_max_mb: one file stops growing at this size (default 50).
    pub client_log_max_mb: u64,
    /// vimp_client_logs_total_mb: no more is written once the folder holds this much (default 2000).
    pub client_logs_total_mb: u64,
    /// vimp_server_log (off by default): the console is also written to `server_log_dir`/<UTC date>_<UTC time>.log,
    /// one file per start, so it outlives a restart (an auto-update recreates the container and its console with it).
    pub server_log: bool,
    /// vimp_server_log_dir: where those files go (default server-logs, beside the server).
    pub server_log_dir: String,
    /// vimp_server_log_total_mb: no more is written once the folder holds this much (default 500).
    pub server_log_total_mb: u64,
    /// vimp_relay instant (default): a pose goes on to the players who see its entity as it comes, and a reliable item
    /// (an event, a node) as soon as it is queued, not at the next tick (up to 50 ms later at 20 Hz). tick: as before.
    pub relay_instant: bool,
    /// vimp_relay_batch_ms: with relay_instant, a player is sent poses at most once in this many ms: a pose goes at
    /// once if the last went that long ago, else with the others at the end of the wait, one datagram (up to
    /// PER_PACKET poses), not one per pose. With 32 players a client got ~640 datagrams a second, the server ~20 000;
    /// 10 ms: at most ~100 a second per client, and no wait at all with a few players. 0: each at once.
    pub relay_batch_ms: u64,
    /// Players whose game says HELLO_NPCS share the game's own people near them (ENTITY_PED claims) and see the
    /// others'. Off, and no server.cfg setting turns it on for now: two games on the same save each showed their own
    /// people and the other's copies. Off: no answer to HELLO_NPCS, so no one shares any.
    pub npc_sync: bool,
    /// vimp_npc_max: the most people one player shares at once (1..=MAX_NPC_CLAIMS, default 24); apart from the
    /// MAX_CLAIMS vehicles.
    pub npc_max: usize,
    /// vimp_npc_damage (on by default): a player's hits on the copy of someone's shared person go to its owner,
    /// whose game hurts the person (and its health and death come back to everyone). Off: copies stay invincible.
    pub npc_damage: bool,
    /// vimp_vehicle_keep (minutes): how long a vehicle no one drives stays in everyone's game, kept by the server
    /// (left parked with KIND_PARK, or its owner left). 0: until the server stops (MAX_KEPT at most).
    pub vehicle_keep_ms: u64,
    /// vimp_world (on by default): the server's clock and weather go to every game that takes them
    /// (KIND_HELLO_WORLD), so all show the same time and sky. Off: each game keeps its own, as before.
    pub world: bool,
    /// vimp_global_blips (off by default): send fresh positions of up to 255 players to clients that negotiated
    /// global map blips while the playerblips resource is running.
    pub global_blips: bool,
    /// server.cfg's world convars (`world::CONVARS`: vimp_time, vimp_weather, ...), in order, applied at the start.
    pub world_settings: Vec<(String, String)>,
    /// vimp_recv_batch: datagrams read in one pass of the server's loop, those already waiting after the first
    /// (default 64). The loop read one a pass, and did its other work (scripts, the info page, the master list,
    /// client logs to disk) between each: with 7 players it got 1000-1500 a second (12-13 test), each waiting for
    /// the ones before. Also waits for the next datagram no longer than until the next tick (a tick could be 5 ms
    /// late). 1: one a pass and a 5 ms wait, as before.
    pub recv_batch: usize,
    /// vimp_hello_port: the UDP port the launcher's Hello handshake reaches the server on (a port different from
    /// the game port). Default: 15911. Must be open in the firewall for the launcher's join to proceed.
    pub hello_port: u16,
    /// vimp_min_client_version: the least client version let in. A client that says none in its HELLO (before
    /// 0.2.9-beta.2) is older. The 12-13 test of 0.2.9-beta.1 had a player on 0.2.8 among betas, without their fixes.
    /// vimp-server sets it to its own version unless server.cfg says otherwise ("off": anyone); None here: anyone.
    pub min_client: Option<String>,
    /// vimp_allowed_files / vimp_blocked_files: the game files this server takes besides VI:MP's own, and the ones it
    /// never takes (integrity.rs). Both empty by default: only VI:MP's files in mods, nothing unsigned from elsewhere.
    pub integrity: integrity::Lists,
    /// vimp_server_keys (on by default): a HELLO that ends with a per-server key is known by it, and a license
    /// linked to one comes in only with it (keys.rs, docs/SERVER-KEYS.md). Off: the key at the end is not read.
    pub server_keys: bool,
    /// Anti-flood: MOVE and NODE token buckets and the budget for replies to addresses outside a session
    /// (`vimp_flood_move`, `vimp_flood_move_entity`, `vimp_flood_node`, `vimp_flood_node_key`,
    /// `vimp_unauth_reply_bps`, `vimp_unauth_reply_total_bps`; 0 = no limit).
    pub flood: ratelimit::FloodConfig,
    /// vimp_bulk_kbps (default 8192 = 1 MB/s, 0 = no pacing): the pace of big blobs (a resource's files, a long script
    /// event) to each player, so they do not hold back entities, nodes and events queued after them.
    pub bulk_kbps: u32,
    /// vimp_bulk_window (default 256 pieces, about 50 kB): how many pieces of big blobs may be on the wire unacked.
    pub bulk_window: usize,
    // Always on, each negotiated with the client in `HELLO_NET` (a client that never says it is served as before):
    // N1 multi-item REL_BATCH datagrams and piggybacked ACKs (`NET_BATCH`), N2 Jacobson/Karels SRTT + 4*RTTVAR
    // retransmission timeout and immediate resend when an ACK mask reports a hole, N3 quantized poses (~18 bytes,
    // `NET_QUANT`), N5 the distance/speed/kind priority accumulator for entity pose updates, N12 a per-datagram 32-bit
    // session token against IP spoofing (`NET_TOKEN`).
    /// N11 (vimp_max_dgram_bytes, default 1200): largest snapshot / batch datagram the server emits.
    pub max_dgram_bytes: usize,
    /// N5 (vimp_net_budget_kbps, 512 by default, 0 = unlimited): per-client snapshot byte budget in kbit/s.
    pub net_budget_kbps: u32,
    /// S4 (vimp_object_sync, off by default): sync broken and looted world objects and keep them for late joiners.
    pub object_sync: bool,
    /// S10 (off; no server.cfg setting for now, see `npc_sync`): hand over shared NPCs to the nearest capable player when their
    /// owner disconnects or releases them instead of deleting them.
    pub npc_handover: bool,
    /// S13–S16: shared traffic and parked cars. Off; no server.cfg setting for now (see `npc_sync`).
    pub traffic_sync: bool,
    pub parked_sync: bool,
    pub traffic_handover: bool,
    pub traffic_max: usize,
    pub parked_max: usize,
    /// S17–S21 (vimp_crime_sync, off by default): wanted/robbery/register/safe/alarm sync.
    pub crime_sync: bool,
}

/// A death is put down to the last player who hurt the victim this long before it, at most.
pub const KILL_CREDIT_MS: u64 = 10_000;

impl Default for Config {
    fn default() -> Self {
        Config {
            max: 32,
            tick_hz: DEFAULT_TICK_HZ,
            range_in: DEFAULT_RANGE,
            range_out: DEFAULT_RANGE + RANGE_HYSTERESIS,
            name: "VI:MP".into(),
            spawn: None,
            password: None,
            pvp: pvp::Rule::default(),
            jacking: true,
            weapon_drops: true,
            client_logs: false,
            integrity: integrity::Lists::default(),
            client_logs_dir: "client-logs".into(),
            client_log_max_mb: 50,
            client_logs_total_mb: 2000,
            server_log: false,
            server_log_dir: "server-logs".into(),
            server_log_total_mb: 500,
            relay_instant: true,
            relay_batch_ms: 10,
            recv_batch: 64,
            hello_port: 15911,
            min_client: None,
            server_keys: true,
            npc_sync: false,
            npc_max: DEFAULT_NPC_CLAIMS,
            npc_damage: true,
            vehicle_keep_ms: DEFAULT_VEHICLE_KEEP_MS,
            world: true,
            global_blips: false,
            world_settings: Vec::new(),
            flood: ratelimit::FloodConfig::default(),
            bulk_kbps: 8192,
            bulk_window: 256,
            max_dgram_bytes: vimp_proto::SNAPSHOT_MAX_BYTES,
            net_budget_kbps: 512,
            object_sync: false,
            npc_handover: false,
            traffic_sync: false,
            parked_sync: false,
            traffic_handover: false,
            traffic_max: traffic::DEFAULT_TRAFFIC_MAX,
            parked_max: traffic::DEFAULT_PARKED_MAX,
            crime_sync: false,
        }
    }
}

impl Config {
    /// Sets the tick rate within MIN_TICK_HZ..=MAX_TICK_HZ; returns what it set.
    pub fn set_tick_hz(&mut self, hz: u16) -> u16 {
        self.tick_hz = hz.clamp(MIN_TICK_HZ, MAX_TICK_HZ);
        self.tick_hz
    }

    /// Sets the range within MIN_RANGE..=MAX_RANGE (and the leaving range above it); returns what it set.
    pub fn set_range(&mut self, metres: f32) -> f32 {
        let r = if metres.is_finite() { metres.clamp(MIN_RANGE, MAX_RANGE) } else { DEFAULT_RANGE };
        self.range_in = r;
        self.range_out = r + RANGE_HYSTERESIS;
        r
    }

    fn locked(&self) -> bool {
        self.password.as_deref().is_some_and(|p| !p.is_empty())
    }
}

/// What `step` fills for one player at a time, kept between ticks so each tick starts with room.
#[derive(Default)]
struct TickScratch {
    ids: Vec<u16>,
    cand: Vec<u16>,
    moved: Vec<Moved>,
    scope_in: Vec<u16>,
    scope_out: Vec<u16>,
    prio_cands: Vec<(u16, u8, f32, f32, bool)>,
    /// The poses of the priority candidates, end to end; `prio_range`: where each entity's are.
    prio_flat: Vec<Moved>,
    prio_range: HashMap<u16, (usize, usize)>,
}

struct Player {
    addr: SocketAddr,
    /// The version its HELLO said ("0.3.3-beta.2"); None: a client from before it said one.
    client_version: Option<String>,
    /// When it joined: a client of this server's version or newer owes a file report `integrity::REPORT_MS` later.
    joined_at: u64,
    /// It said HELLO_INTEGRITY.
    integrity_hello: bool,
    /// Its report tells the layer's own folders from elsewhere (`blob::INTEGRITY_LAYER`); a 0.3.3 client's does not.
    integrity_layer: bool,
    /// Its last file report (KIND_INTEGRITY), and whether it is judged yet (not while its release is looked up).
    integrity_report: Option<Vec<blob::IntegrityFile>>,
    integrity_judged: bool,
    /// The log said once that this player is not put out for its files (it plays on the server's own machine).
    integrity_spared: bool,
    /// What the log last said this player would be refused for.
    integrity_said: Vec<String>,
    name: String,
    /// The name a script gave it to be shown by (SetPlayerDisplayName); None: `name`, what HELLO said.
    shown: Option<String>,
    last_seen: u64,
    tx: RelSend,
    rx: RelRecv,
    /// The entities this player has been told about and still sees.
    sees: HashSet<u16>,
    /// The set the next tick builds into (swapped with `sees`, so the tick allocates none).
    sees_spare: HashSet<u16>,
    /// Pieces of the blob this player is sending.
    asm: blob::Asm,
    /// It said it puts latent events back together (HELLO_LATENT): it is sent them in pieces.
    latent: bool,
    latent_out: latent::Outbox,
    latent_in: latent::Inbox,
    /// It said it runs scripts (HELLO_SCRIPTS): it may be sent blobs.
    scripts: bool,
    /// It said it keeps resource files on disk (HELLO_CACHE): it is sent KIND_FILE_REF, and the files it asks for.
    cache: bool,
    js: bool,
    cs: bool,
    /// It was sent the key the cached files are sealed with (KIND_FILE_KEY).
    key_sent: bool,
    /// The hashes it was offered (KIND_FILE_REF) and has not asked for yet: it is sent only those, each once.
    offered: HashSet<[u8; 32]>,
    /// It said it shows chat (HELLO_CHAT): it is sent chat lines.
    chat: bool,
    /// It said it lists every player (HELLO_PLAYERS): it is sent KIND_PLAYERS then and at every join and leave.
    roster: bool,
    /// It supports global map blips (HELLO_GLOBAL_BLIPS): it is sent periodic GLOBAL_BLIPS snapshots when enabled.
    global_blips: bool,
    /// When its last chat lines arrived (for the rate limit).
    said: VecDeque<u64>,
    /// Voice: the channel this player is in (0: none), the ones they listen to, and the rate limit
    /// (the second it counts, frames in it).
    voice_channel: i32,
    voice_listens: HashSet<i32>,
    voice_window: (u64, u32),
    /// Muted by a server script (MumbleSetPlayerMuted): their voice goes to no one.
    voice_muted: bool,
    /// Blocks ordinary chat for this connection.
    chat_muted: bool,
    /// When this player was last told what became of its voice (VOICE_ACK).
    voice_ack_at: u64,
    /// What goes after `license:` in its identifiers, if its HELLO had an install's key.
    license: Option<String>,
    /// It said it takes vehicles handed over and asks for seats (HELLO_VEHICLES): it is sent KIND_OWNER and
    /// KIND_SEAT, and vehicles may be handed to it. An older client keeps its vehicles and is handed none.
    vehicles: bool,
    /// The session number its HELLO carried (a random number per start of the client): a HELLO from the same
    /// address with another one is a client that started over. None: an older client.
    session: Option<u64>,
    /// The session numbers this address had before (replaced by a newer start), the newest last: a HELLO with
    /// one of them is a late copy from an earlier start and is ignored.
    replaced: Vec<u64>,
    /// It said it reports hits and takes hurts (HELLO_COMBAT): its hits are taken and it is sent KIND_HURT.
    combat: bool,
    /// Its SHOOT events and HITs, rate limited (`combat`).
    shots: combat::Bucket,
    hits: combat::Bucket,
    /// It said it drops and picks up weapons (HELLO_DROPS): it is sent KIND_DROPPED and KIND_PICKED.
    drops: bool,
    /// It said it takes the server's clock and weather (HELLO_WORLD): it is sent KIND_WORLD.
    world: bool,
    /// Its EXPLOSION events, rate limited (`world`).
    explosions: combat::Bucket,
    /// Its KIND_STATE writes, rate limited (STATE_RATE).
    state_writes: combat::Bucket,
    /// It said it shares the game's own people (HELLO_NPCS) and was answered: it may claim ENTITY_PED entities.
    npcs: bool,
    /// Routing bucket (FiveM: SetPlayerRoutingBucket); only entities in the same bucket are visible.
    bucket: i32,
    /// Dead, as its HEALTH node last said.
    dead: bool,
    /// vimp_client_logs: the file its log goes to (relative to client_logs_dir), once it offered it and was asked.
    log_file: Option<String>,
    /// Its log, rate limited: the second it counts and the bytes in it; bytes dropped for the rate since the last note.
    log_window: (u64, usize),
    log_dropped: usize,
    /// The last player whose hit reached it: who, when, with what (0: their car).
    last_hurt: Option<(u16, u64, u64)>,
    /// Negotiated `KIND_HELLO_NET` capability bits (`blob::NET_*`) and per-session token (N12).
    net_caps: u8,
    session_token: u32,
    token_active: bool,
    /// Sequence number of the last quantized snapshot sent.
    quant_seq: u32,
    /// N5: per-client priority accumulator scheduler.
    prio: entities::PriorityScheduler,
    /// S4: announced `KIND_HELLO_OBJECTS`.
    objects: bool,
    /// S13-S16: announced `KIND_HELLO_TRAFFIC`.
    traffic: bool,
    /// S17-S21: announced `KIND_HELLO_CRIME`.
    crime: bool,
}

/// What happened, for the script runtime to take (`Core::take_script_in`).
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptIn {
    /// A weapon lies on the ground (drops.rs), for the scripts' weaponDropped.
    WeaponDropped { drop: u32, by: u16, weapon: u64, ammo: u16, pos: [f32; 3] },
    /// A weapon is off the ground, for the scripts' weaponPickedUp (`by`: who got it) and weaponDropGone
    /// (`by` 0: it lay too long, or made room for a newer one).
    WeaponDropGone { drop: u32, by: u16 },
    /// A player said HELLO and waits to be let in (FiveM: playerConnecting). `id` is temporary.
    Connecting { id: u16, name: String, endpoint: String, license: Option<String> },
    /// A connecting player will not join: it was refused, left or took too long.
    ConnectingGone { id: u16 },
    /// A player joined (FiveM: playerJoining). `old`: the id it was connecting with.
    Joined { id: u16, name: String, old: Option<u16> },
    /// A player left (FiveM: playerDropped).
    Dropped { id: u16, reason: String },
    /// A player's vimp.asi runs scripts: send it the replicated convars and state, then
    /// `Core::send_resources`.
    ScriptsReady { id: u16 },
    /// TriggerServerEvent from a player's scripts: name and msgpack arguments.
    Event { from: u16, name: String, args: Vec<u8> },
    /// A player set a state bag key (LocalPlayer.state:set(k, v, true)).
    State { from: u16, bag: String, key: String, value: Vec<u8> },
    /// A chat line that is one of the server's own commands (`admin::COMMANDS`): "/ban 3 10 rude".
    Command { from: u16, line: String },
    /// A player's F8 console asked what the resources use (KIND_RESMON_ASK): answered with KIND_RESMON.
    Resmon { from: u16 },
    /// A hit that passed the caps and the PvP rule, for the scripts' weaponDamageEvent (FiveM: cancelable).
    /// Delivered with `Core::deliver_hurt` unless a handler cancelled it.
    WeaponDamage { from: u16, target: u16, damage: u16, weapon: u64 },
    /// A chat line that is not a command, for the scripts' chatMessage (FiveM: cancelable). Sent to the players
    /// with `Core::deliver_chat` unless a handler cancelled it.
    Chat { from: u16, name: String, line: String },
    /// Another player entered or left `for_player`'s interest range (FiveM: playerEnteredScope / playerLeftScope).
    PlayerScope { for_player: u16, other: u16, entered: bool },
    /// The weapon in a player's hand changed (0: nothing), for the scripts' playerWeaponChanged.
    PlayerWeapon { id: u16, weapon: u64 },
    /// An entity's model was said or changed (APPEARANCE), for playerModelChanged (a player's own body) and
    /// entityModelChanged (a vehicle, a shared person). `was`: the model before, 0 the first time.
    Model { net: u16, owner: u16, kind: u8, model: u64, was: u64 },
    /// A player claimed an entity (a vehicle, a shared person), for the scripts' entityCreated.
    EntityCreated { net: u16, owner: u16, kind: u8 },
    /// A player's HEALTH node said they died (`killer`: who the kill is credited to, if anyone) or that they
    /// are alive again, for the scripts' playerDied and playerRevived.
    Life { id: u16, dead: bool, killer: Option<u16>, weapon: u64 },
    /// An entity was removed: its state bag goes (its network id will be reused).
    EntityRemoved { net: u16 },
    /// `for_player` came to see entity `net`: it is sent the entity's replicated state.
    EntitySeen { for_player: u16, net: u16 },
}

/// One file each client gets: (resource, path, bytes). The bytes are shared with the HTTP file index (`FileIndex`).
pub type ClientFile = (String, String, Arc<Vec<u8>>);

/// The client side of a started resource: its files, and which of them are scripts, in order.
#[derive(Debug, Clone, Default)]
pub struct ClientResource {
    pub name: String,
    pub files: Vec<ClientFile>,
    pub scripts: Vec<String>,
    /// What each file is in the cache, in the order of `files`: the SHA-256 the clients get (KIND_FILE_REF) and the
    /// bytes HTTP gives for it, sealed under the server's key (`seal`) when it has one. Left empty, the Core works
    /// them out when it takes the resource (`prepare`).
    pub cached: Vec<([u8; 32], Arc<Vec<u8>>)>,
}

impl ClientResource {
    /// Works out `cached` if it is not there for every file.
    fn prepare(&mut self, key: Option<&[u8; 32]>) {
        if self.cached.len() != self.files.len() {
            self.cached = self
                .files
                .iter()
                .map(|f| {
                    let b = match key {
                        Some(k) => Arc::new(seal::seal(k, &f.2)),
                        None => f.2.clone(),
                    };
                    (sha256::sha256(&b), b)
                })
                .collect();
        }
    }
}

/// Every client file of the started resources by its SHA-256, for the launcher to fetch over HTTP before the game
/// starts (`http`: `/vimp/files.json` and `/vimp/file/<sha256>`). Rebuilt whenever a resource starts or stops.
#[derive(Debug, Default)]
pub struct FileIndex {
    /// `/vimp/files.json`: {"files":[{"resource","path","sha256","size"}]}, in start order.
    pub list: String,
    pub by_hash: HashMap<[u8; 32], Arc<Vec<u8>>>,
}

impl FileIndex {
    pub(crate) fn of(res: &[ClientResource]) -> FileIndex {
        let mut by_hash = HashMap::new();
        let mut items = Vec::new();
        for cr in res {
            for ((r, path, _), (sha, bytes)) in cr.files.iter().zip(&cr.cached) {
                by_hash.entry(*sha).or_insert_with(|| bytes.clone());
                items.push(format!(
                    "{{\"resource\":{},\"path\":{},\"sha256\":\"{}\",\"size\":{}}}",
                    http::esc(r),
                    http::esc(path),
                    sha256::hex(sha),
                    bytes.len()
                ));
            }
        }
        FileIndex { list: format!("{{\"files\":[{}]}}", items.join(",")), by_hash }
    }
}

/// Bodies at least this long go as bulk (see `Config::bulk_kbps`).
const BULK_MIN_BYTES: usize = 2048;

/// Queues a blob on a player's reliable lane: a big one at the bulk pace, a small one as it is.
fn push_blob(tx: &mut RelSend, kind: u8, body: &[u8]) {
    let items = blob::split(kind, body);
    if body.len() >= BULK_MIN_BYTES {
        tx.push_bulk(items);
    } else {
        for it in items {
            tx.push(it);
        }
    }
}

/// A resource's client files, then its START, onto a player's reliable lane. A player that keeps files on disk
/// (HELLO_CACHE) gets the key they are sealed with (once), then each file's hash, and asks for the ones it does not
/// have (KIND_FILE_WANT).
fn push_resource(p: &mut Player, cr: &ClientResource, key: Option<&[u8; 32]>) {
    if p.cache && !p.key_sent {
        if let Some(k) = key {
            for it in blob::split(blob::KIND_FILE_KEY, k) {
                p.tx.push(it);
            }
        }
        p.key_sent = true;
    }
    for (i, (r, path, bytes)) in cr.files.iter().enumerate() {
        let body = match cr.cached.get(i) {
            Some((sha, sealed)) if p.cache => {
                p.offered.insert(*sha);
                blob::split(blob::KIND_FILE_REF, &blob::file_ref(r, path, sha, sealed.len() as u32))
            }
            _ => {
                push_blob(&mut p.tx, blob::KIND_FILE, &blob::file(r, path, bytes));
                continue;
            }
        };
        for it in body {
            p.tx.push(it);
        }
    }
    let scripts: Vec<String> = cr
        .scripts
        .iter()
        .filter(|s| (p.js || !s.ends_with(".js")) && (p.cs || !manager::is_net_dll(s)))
        .cloned()
        .collect();
    // (A blob queued behind one that waits for its pace goes after it: the START stays after the files.)
    for it in blob::split(blob::KIND_START, &blob::start(&cr.name, &scripts)) {
        p.tx.push(it);
    }
}

struct Entity {
    /// The player whose game drives it; 0: the server keeps it (a vehicle no one could take), still.
    owner: u16,
    kind: u8,
    pose: Option<(u32, Pose)>,
    /// When the latest pose arrived, for bounded freshness checks independent of range replication.
    last_pose_at: Option<u64>,
    /// The poses that came since the last tick, older than `pose` (at most FRESH_KEPT): a game sends when its frames
    /// come, not in step with the tick, so two MOVEs often land between two ticks. Each snapshot carries them before
    /// `pose`, so no pose the owner sent is lost on the way (they were: one in five on a perfect network).
    fresh: Vec<(u32, Pose)>,
    /// `pose` came after the last tick (it has not been in a snapshot yet).
    fresh_since_tick: bool,
    /// relay_instant: `pose` already went on to the players who saw the entity when it came (the tick skips it for them).
    relayed: bool,
    seq: u32,
    /// A MOVE from the owner came since it got the entity: `seq` is its own count.
    seq_known: bool,
    nodes: BTreeMap<u8, (u16, Vec<u8>)>,
    /// Vehicles: one more at every hand-over. A MOVE that carries another epoch is from an earlier owner.
    epoch: u16,
    /// Handed over then, and no pose yet from the new owner (HANDOVER_MS).
    handed_at: Option<u64>,
    /// Players it was handed to who sent no pose of it: passed over until someone reports it.
    skipped: Vec<u16>,
    /// Who sits where: seat (-1 the driver) -> (player, since when, said by its VEHICLE node rather than only
    /// asked for).
    seats: BTreeMap<i8, (u16, u64, bool)>,
    /// Seats taken by a jack: seat -> (the player pulled out, until when its VEHICLE node naming that seat is not
    /// taken as sitting there again; JACK_HOLD_MS).
    jacked: BTreeMap<i8, (u16, u64)>,
    /// The server keeps it since then (owner 0).
    kept_since: Option<u64>,
    /// Routing bucket; player entities use the same number as their [`Player::bucket`].
    bucket: i32,
}

impl Entity {
    fn new(owner: u16, kind: u8, nodes: BTreeMap<u8, (u16, Vec<u8>)>) -> Entity {
        Entity {
            owner,
            kind,
            pose: None,
            last_pose_at: None,
            fresh: Vec::new(),
            fresh_since_tick: false,
            relayed: false,
            seq: 0,
            seq_known: false,
            nodes,
            epoch: 0,
            handed_at: None,
            skipped: Vec::new(),
            seats: BTreeMap::new(),
            jacked: BTreeMap::new(),
            kept_since: None,
            bucket: entities::DEFAULT_BUCKET,
        }
    }
}

fn owner_reason(r: u8) -> &'static str {
    match r {
        blob::OWNER_DRIVER => "its new driver",
        blob::OWNER_NEAREST => "its driver got out: the nearest",
        blob::OWNER_LEFT => "its owner left",
        blob::OWNER_SILENT => "the last one sent no pose of it",
        blob::OWNER_PARKED => "its owner left it parked",
        blob::OWNER_AREA => "another player is near it and its owner is far",
        _ => "as it is",
    }
}

pub struct Core {
    pub cfg: Config,
    players: BTreeMap<u16, Player>,
    by_addr: HashMap<SocketAddr, u16>,
    entities: BTreeMap<u16, Entity>,
    next_id: u16,
    tick: u32,
    global_blips_seq: u32,
    global_blips_sent_at: Option<u64>,
    out: Vec<(SocketAddr, Vec<u8>)>,
    /// relay_instant: poses waiting for their batch, by the player they go to, with when it goes; when each player
    /// was last sent a batch; and the soonest batch.
    relay_out: HashMap<u16, (Vec<Moved>, u64)>,
    relay_last: HashMap<u16, u64>,
    /// Distance rates: (player, entity) -> when the next pose of that entity is due to that player (shared clock).
    rate_next: HashMap<(u16, u16), u32>,
    /// Poses relayed and held back by distance rates, for the minute's `rates:` line.
    rate_sent: u64,
    rate_held: u64,
    rate_log_at: u64,
    relay_due: Option<u64>,
    /// Lines for the console, for the caller to take.
    pub log: Vec<String>,
    /// The client side of the started resources, in start order: their files, then they start.
    client_resources: Vec<ClientResource>,
    files: Arc<FileIndex>,
    /// The key the client files are sealed with for the cache and HTTP (`set_file_key`); None: they go plain.
    file_key: Option<[u8; 32]>,
    script_in: Vec<ScriptIn>,
    /// The time of the datagram or tick being handled.
    now: u64,
    /// The unix time (seconds) when the server's clock was 0: bans end at a date.
    unix_at_zero: u64,
    bans: bans::Bans,
    /// Per-server keys and the licenses they are linked to (keys.rs).
    links: keys::Links,
    /// What HELLO_KEYS will tell a game that is joining, by its address (sent after WELCOME).
    key_states: HashMap<SocketAddr, u8>,
    /// The client version of a HELLO, until its player is in (`enter`).
    client_versions: HashMap<SocketAddr, String>,
    /// What is known of the releases clients say they are, and since when (integrity.rs).
    official: HashMap<String, (integrity::Official, u64)>,
    /// Releases to look up, for the caller (`take_integrity_wants`), and the ones asked and not answered yet.
    integrity_wants: Vec<String>,
    integrity_asked: HashSet<String>,
    /// How many events each client may send.
    pub limits: ratelimit::EventLimits,
    /// MOVE / NODE / unauthenticated-reply limits (see `Config::flood`).
    pub flood: ratelimit::Flood,
    /// Buffers the tick reuses.
    scratch: TickScratch,
    /// Entities by place (rebuilt each tick that has enough of them); `grid_min`: how many entities make it worth it.
    grid: spatial::Grid,
    pub grid_min: usize,
    /// Inverse of `Player::sees`: the players that see each entity, as of the last tick (a player that stopped seeing
    /// one since may still be listed: check `sees`). Ascending.
    seers: HashMap<u16, Vec<u16>>,
    kicked: HashMap<SocketAddr, Kicked>,
    /// New players are asked about before they join (see `deferral`).
    ask: bool,
    pending: BTreeMap<u16, deferral::Pending>,
    next_temp: u16,
    /// How long the scripts have to decide about a connecting player.
    pub deferral_timeout_ms: u64,
    /// Who may hurt whom, and each player's passive mode.
    pub pvp: pvp::Pvp,
    /// What became of shots and hits.
    pub combat: combat::CombatStats,
    /// Scripts run: a hit goes to them first (ScriptIn::WeaponDamage) and is delivered by the caller.
    pub script_damage: bool,
    /// Scripts run: a chat line goes to them first (ScriptIn::Chat) and is sent to the players by the caller.
    pub script_chat: bool,
    /// The optional parts on (features.rs): all of them until main.rs says what the resources give.
    features: features::Features,
    /// The commands the server scripts registered (lower case): a chat line "/name ..." of one of
    /// these is run, not shown.
    script_commands: HashSet<String>,
    /// The combat counters last logged.
    combat_logged: (combat::CombatStats, pvp::PvpStats),
    combat_log_at: u64,
    /// What was relayed against what each client says it drew (`sync`).
    pub sync: sync::Audit,
    /// Weapons on the ground (`drops`).
    pub drops: drops::Drops,
    drops_logged: drops::DropStats,
    drops_log_at: u64,
    /// vimp_client_logs: text for the players' log files (path under client_logs_dir, bytes), for the caller to append.
    client_log_out: Vec<(String, Vec<u8>)>,
    /// vimp_world: the clock and weather every game is told, and when they were last told.
    pub clock: world::Clock,
    world_told_at: u64,
    /// The explosions players' games reported (`world`), and the counts last logged.
    pub explosions: world::Explosions,
    explosions_logged: (u64, u64, u64),
    explosions_log_at: u64,
    /// N12: datagrams dropped because their session token was missing or wrong.
    pub spoof_dropped: u64,
    token_rng: u64,
    /// S4: broken / looted world objects persisted for late joiners.
    pub world_objects: world_objects::WorldObjects,
    objects_logged: (u64, u64, u64),
    objects_log_at: u64,
    /// S13-S16: shared traffic & parked vehicles state.
    pub traffic: traffic::TrafficState,
    /// S17-S21: robberies, registers, safes and alarms state.
    pub crime: crime::CrimeState,
    /// Outfits persisted per player (license/name -> outfit nodes 9..=11), so a
    /// character's clothes survive rejoining and are sent to every player.
    outfits: BTreeMap<String, BTreeMap<u8, Vec<u8>>>,
    outfits_dirty: bool,
    /// The last owner-proximity check, and per entity who has been near it since when.
    area_at: u64,
    area_wait: HashMap<u16, (u16, u64)>,
}

/// vimp_client_logs: the most of a player's log taken in one second (its game sends ~4 KB a second at most).
pub const CLIENT_LOG_RATE: usize = 32 * 1024;

/// A unix time as (year, month, day, hour, minute, second), UTC.
pub fn utc(t: u64) -> (u64, u64, u64, u64, u64, u64) {
    let (days, s) = (t / 86_400, t % 86_400);
    // Howard Hinnant's days-to-civil.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y as u64, m as u64, d as u64, s / 3600, (s / 60) % 60, s % 60)
}

/// A player's name as a piece of a file name: letters, digits, - and _ (others become _), 32 at most.
pub fn file_safe(name: &str) -> String {
    let s: String =
        name.chars().take(32).map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    if s.is_empty() { "player".into() } else { s }
}

impl Core {
    pub fn new(cfg: Config) -> Core {
        let cfg_pvp = cfg.pvp;
        let cfg_flood = cfg.flood;
        Core {
            cfg,
            players: BTreeMap::new(),
            by_addr: HashMap::new(),
            entities: BTreeMap::new(),
            next_id: 0,
            tick: 0,
            global_blips_seq: 0,
            global_blips_sent_at: None,
            out: Vec::new(),
            relay_out: HashMap::new(),
            relay_last: HashMap::new(),
            rate_next: HashMap::new(),
            rate_sent: 0,
            rate_held: 0,
            rate_log_at: 0,
            relay_due: None,
            log: Vec::new(),
            client_resources: Vec::new(),
            files: Arc::new(FileIndex::default()),
            file_key: None,
            script_in: Vec::new(),
            now: 0,
            unix_at_zero: 0,
            bans: bans::Bans::default(),
            links: keys::Links::default(),
            key_states: HashMap::new(),
            client_versions: HashMap::new(),
            official: HashMap::new(),
            integrity_wants: Vec::new(),
            integrity_asked: HashSet::new(),
            limits: ratelimit::EventLimits::default(),
            flood: ratelimit::Flood::new(cfg_flood),
            scratch: TickScratch::default(),
            grid: spatial::Grid::default(),
            grid_min: spatial::GRID_MIN_ENTITIES,
            seers: HashMap::new(),
            kicked: HashMap::new(),
            ask: false,
            pending: BTreeMap::new(),
            next_temp: deferral::TEMP_IDS,
            deferral_timeout_ms: deferral::DEFERRAL_TIMEOUT_MS,
            pvp: pvp::Pvp::new(cfg_pvp),
            combat: combat::CombatStats::default(),
            script_damage: false,
            script_chat: false,
            features: features::Features::ALL,
            script_commands: HashSet::new(),
            combat_logged: Default::default(),
            combat_log_at: 0,
            sync: sync::Audit::default(),
            drops: drops::Drops::new(),
            drops_logged: Default::default(),
            drops_log_at: 0,
            client_log_out: Vec::new(),
            clock: world::Clock::default(),
            world_told_at: 0,
            explosions: world::Explosions::default(),
            explosions_logged: (0, 0, 0),
            explosions_log_at: 0,
            spoof_dropped: 0,
            token_rng: 0xA076_1D64_78BD_642F,
            world_objects: world_objects::WorldObjects::default(),
            objects_logged: (0, 0, 0),
            objects_log_at: 0,
            traffic: traffic::TrafficState::default(),
            area_at: 0,
            area_wait: HashMap::new(),
            crime: crime::CrimeState::default(),
            outfits: BTreeMap::new(),
            outfits_dirty: false,
        }
        .with_world()
    }

    /// The clock and weather of `cfg` (its world convars).
    fn with_world(mut self) -> Core {
        for (name, value) in self.cfg.world_settings.clone() {
            if let Err(e) = self.clock.convar(0, &name, &value) {
                self.log.push(format!("server.cfg: {e}: keeping what it was"));
            }
        }
        if self.cfg.world {
            let time = match self.clock.time(0) {
                None => "no clock".to_string(),
                Some(_) if self.clock.mode == world::TimeMode::Real => "the real time".to_string(),
                Some((h, m, _)) => format!("{h:02}:{m:02}"),
            };
            self.log.push(format!("world: on: {time}, {}", self.clock.describe()));
        }
        self
    }

    /// A world convar (`world::CONVARS`) changed while the server runs (SetConvar): applied and told to the games.
    /// False: not a world convar.
    pub fn world_convar(&mut self, name: &str, value: &str) -> bool {
        if !world::CONVARS.contains(&name) {
            return false;
        }
        let now = self.now;
        match self.clock.convar(now, name, value) {
            Ok(said) => self.log.push(format!("world: {name} {value}: {said}")),
            Err(e) => self.log.push(format!("world: {e}: keeping what it was")),
        }
        self.tell_world();
        true
    }

    /// The time of the datagram or tick being handled (the server's clock, ms).
    pub fn now(&self) -> u64 {
        self.now
    }

    /// Sets the time of day now (console `worldtime`) and tells every game that takes it.
    pub fn set_world_time(&mut self, hour: u8, minute: u8) {
        self.clock.set_time(self.now, hour, minute);
        self.log.push(format!("world: the time is {hour:02}:{minute:02}"));
        self.tell_world();
    }

    /// Picks the weather now (console `worldweather`: an id, none, or auto for the list's cycle) and tells every game.
    pub fn set_world_weather(&mut self, name: &str) -> Result<(), String> {
        let now = self.now;
        self.clock.pick_weather(now, name)?;
        self.log.push(format!("world: {}", self.clock.describe()));
        self.tell_world();
        Ok(())
    }

    /// Sets how many real ms a game minute lasts (0: the clock stands still) and tells every game.
    pub fn set_world_scale(&mut self, ms_per_minute: u16) {
        self.clock.set_scale(self.now, ms_per_minute);
        let message = self.clock.describe_scale(ms_per_minute);
        self.log.push(format!("world: {message}"));
        self.tell_world();
    }

    fn tell_world(&mut self) {
        if !self.cfg.world {
            return;
        }
        self.world_told_at = self.now;
        let body = blob::world(&self.clock.message(self.now));
        let to: Vec<u16> = self.players.iter().filter(|(_, p)| p.world).map(|(&i, _)| i).collect();
        for i in to {
            self.blob_to(i, blob::KIND_WORLD, &body);
        }
    }

    /// Tells the date: the unix time, in seconds, at which the clock passed to on_datagram and step was 0.
    pub fn set_unix_time(&mut self, at_zero: u64) {
        self.unix_at_zero = at_zero;
        self.clock.set_unix(at_zero.saturating_mul(1000));
    }

    pub fn unix_time(&self) -> u64 {
        self.unix_at_zero + self.now / 1000
    }

    pub fn set_bans(&mut self, bans: bans::Bans) {
        self.bans = bans;
    }

    pub fn bans(&self) -> &bans::Bans {
        &self.bans
    }

    /// Key an outfit is persisted under: the player's license when known, else its name.
    fn outfit_key(license: Option<&str>, name: &str) -> String {
        match license {
            Some(lic) if !lic.is_empty() => format!("license:{lic}"),
            _ => format!("name:{}", name.to_lowercase()),
        }
    }

    /// Persisted outfits (client license/name -> outfit nodes).
    pub fn outfits(&self) -> &BTreeMap<String, BTreeMap<u8, Vec<u8>>> {
        &self.outfits
    }

    /// Replace the persisted outfit table (loaded from disk at startup).
    pub fn set_outfits(&mut self, outfits: BTreeMap<String, BTreeMap<u8, Vec<u8>>>) {
        self.outfits = outfits;
        self.outfits_dirty = false;
    }

    /// True when an outfit changed since the last save.
    pub fn outfits_dirty(&self) -> bool {
        self.outfits_dirty
    }

    /// Mark the outfit table as written to disk.
    pub fn clear_outfits_dirty(&mut self) {
        self.outfits_dirty = false;
    }

    /// server-keys.txt beside server.cfg (keys.rs).
    pub fn set_links(&mut self, links: keys::Links) {
        self.links = links;
    }

    pub fn links(&self) -> &keys::Links {
        &self.links
    }

    pub fn links_mut(&mut self) -> &mut keys::Links {
        &mut self.links
    }

    /// Puts a player out with `reason` (it is shown on its screen). False: no such player.
    pub fn kick(&mut self, id: u16, reason: &str) -> bool {
        let reason = reason.trim();
        let (short, full) = match reason {
            "" => ("kicked from the server", "Kicked by the server.".to_string()),
            r => ("kicked from the server", format!("Kicked: {r}")),
        };
        self.put_out(id, short, &full, &full)
    }

    /// Game files (integrity.rs): the releases to look up, for the caller to answer with `set_official`.
    pub fn take_integrity_wants(&mut self) -> Vec<String> {
        std::mem::take(&mut self.integrity_wants)
    }

    /// What is known of release `version`: the reports that waited for it are judged.
    pub fn set_official(&mut self, version: &str, official: integrity::Official) {
        self.integrity_asked.remove(version);
        if self.official.len() >= integrity::MAX_VERSIONS && !self.official.contains_key(version) {
            let now = self.now;
            self.official.retain(|_, (o, at)| now.saturating_sub(*at) < Self::official_ms(o));
            if self.official.len() >= integrity::MAX_VERSIONS {
                self.official.clear();
            }
        }
        if let integrity::Official::Unknown(why) = &official {
            self.log.push(format!("integrity: the files of VI:MP {version} could not be looked up: {why}"));
        }
        self.official.insert(version.to_string(), (official, self.now));
        let waiting: Vec<u16> = self
            .players
            .iter()
            .filter(|(_, p)| !p.integrity_judged && p.integrity_report.is_some() && p.client_version.as_deref() == Some(version))
            .map(|(&id, _)| id)
            .collect();
        for id in waiting {
            self.integrity_judge(id);
        }
    }

    fn official_ms(o: &integrity::Official) -> u64 {
        match o {
            integrity::Official::Known(_) => integrity::KNOWN_MS,
            integrity::Official::NotARelease => integrity::NOT_A_RELEASE_MS,
            integrity::Official::Unknown(_) => integrity::UNKNOWN_MS,
        }
    }

    /// Judges a player's file report, or asks for its release first.
    fn integrity_judge(&mut self, id: u16) {
        let Some(p) = self.players.get(&id) else { return };
        let Some(files) = p.integrity_report.as_ref() else { return };
        let name = p.name.clone();
        let layer = p.integrity_layer;
        let version = p.client_version.clone().filter(|v| integrity::valid_version(v));
        let official = match &version {
            None => integrity::Official::NotARelease,
            Some(v) => match self.official.get(v) {
                Some((o, at)) if self.now.saturating_sub(*at) < Self::official_ms(o) => o.clone(),
                _ => {
                    // Asked once; a client cannot make the server ask for more releases than it remembers.
                    if self.integrity_asked.len() >= integrity::MAX_VERSIONS {
                        integrity::Official::Unknown("too many releases asked at once".into())
                    } else {
                        if self.integrity_asked.insert(v.clone()) {
                            self.integrity_wants.push(v.clone());
                        }
                        return;
                    }
                }
            },
        };
        let shown = version.as_deref().unwrap_or("of no version");
        let verdict = integrity::judge(files, shown, &official, &self.cfg.integrity, layer);
        if let Some(p) = self.players.get_mut(&id) {
            p.integrity_judged = true;
        }
        if verdict.ok() {
            self.log.push(format!("integrity: {name} (id {id}) ok: {}", verdict.notes.join("; ")));
        } else {
            self.integrity_refuse(id, &name, &verdict.problems);
        }
    }

    /// Puts a player out for its game files, unless it plays on the server's own machine (its owner, testing).
    fn integrity_refuse(&mut self, id: u16, name: &str, problems: &[String]) {
        let Some(p) = self.players.get_mut(&id) else { return };
        // Nobody is put out for now (`integrity::PUTS_OUT`): 0.3.3 and 0.3.4-beta.1 put out players whose game
        // was clean. The log says what would be refused, once for each different list.
        if !integrity::PUTS_OUT || p.addr.ip().is_loopback() {
            p.integrity_spared = true;
            if p.integrity_said != problems {
                p.integrity_said = problems.to_vec();
                let why = if integrity::PUTS_OUT { "a player on the server's own machine is not put out" } else { "nobody is put out for their game files for now" };
                self.log.push(format!("integrity: {name} (id {id}) would be refused: {} ({why})", problems.join("; ")));
            }
            return;
        }
        self.log.push(format!("integrity: {name} (id {id}) refused: {}", problems.join("; ")));
        let full = integrity::refusal(problems);
        self.put_out(id, "Game files not allowed", &full, "game files not allowed");
    }

    /// A client of this server's version or newer that sent no file report in time is put out. An older one (let in
    /// only when vimp_min_client_version was lowered) cannot send one.
    fn integrity_step(&mut self, now: u64) {
        let late: Vec<(u16, String)> = self
            .players
            .iter()
            .filter(|(_, p)| p.integrity_report.is_none() && !p.integrity_spared && now.saturating_sub(p.joined_at) > integrity::REPORT_MS)
            .filter(|(_, p)| {
                p.client_version
                    .as_deref()
                    .and_then(|v| vimp_proto::version_cmp(v, env!("CARGO_PKG_VERSION")))
                    .is_some_and(|o| o != std::cmp::Ordering::Less)
            })
            .map(|(&id, p)| (id, p.name.clone()))
            .collect();
        for (id, name) in late {
            self.integrity_refuse(id, &name, &["the game sent no report of its files".to_string()]);
        }
    }

    /// REFUSE to a player and drop it; `why` is for the log and playerDropped.
    pub fn put_out(&mut self, id: u16, short: &str, full: &str, why: &str) -> bool {
        if id >= deferral::TEMP_IDS {
            return self.refuse_connecting(id, full);
        }
        let Some(p) = self.players.get(&id) else { return false };
        let (to, session) = (p.addr, p.session);
        let refuse = Msg::refuse_with_text(short, full);
        self.out.push((to, refuse.clone()));
        self.kicked.insert(to, Kicked { session, refuse, until: self.now + KICKED_MEMORY_MS });
        self.drop_player(id, why);
        true
    }

    fn banned_refusal(ban: &bans::Ban) -> (String, String) {
        let short = match ban.expires {
            // "banned until 12-11 15:00 UTC": what fits the 32 bytes an older client reads.
            Some(e) => format!("banned until {}", &bans::utc(e)[5..]),
            None => "banned from this server".to_string(),
        };
        (short, format!("Banned ({}): {}", ban.until(), ban.reason))
    }

    /// The name, license and address of a player, joined or still connecting.
    fn known(&self, id: u16) -> Option<(&str, Option<&str>, SocketAddr)> {
        match self.players.get(&id) {
            Some(p) => Some((&p.name, p.license.as_deref(), p.addr)),
            None => self.pending.get(&id).map(|p| (p.name.as_str(), p.license.as_deref(), p.addr)),
        }
    }

    /// The name of a player, joined or still connecting (what `kick` and `ban` take an id of).
    pub fn known_name(&self, id: u16) -> Option<&str> {
        self.known(id).map(|k| k.0)
    }

    /// Everyone in whom a ban just made, put out.
    fn put_out_banned(&mut self, ban: &bans::Ban) {
        let now = self.unix_time();
        let hit: Vec<u16> = self
            .players
            .keys()
            .chain(self.pending.keys())
            .copied()
            .filter(|&id| {
                self.known(id).is_some_and(|(name, license, addr)| {
                    let ids = identifiers_of(addr, name, license);
                    ban.active(now) && ids.iter().filter_map(|i| bans::clean_identifier(i)).any(|i| ban.identifiers.contains(&i))
                })
            })
            .collect();
        let (short, full) = Self::banned_refusal(ban);
        for id in hit {
            self.put_out(id, &short, &full, &full);
        }
    }

    /// Bans player `id` for `minutes` (None or 0: permanently) by its license and address, and puts
    /// it out. None: no such player. The Result says whether the list could be saved.
    pub fn ban_player(&mut self, id: u16, minutes: Option<u64>, reason: &str, by: &str) -> Option<(bans::Ban, Result<(), String>)> {
        let (name, license, addr) = self.known(id)?;
        let name = name.to_string();
        let mut ids: Vec<String> = license.iter().map(|l| format!("license:{l}")).collect();
        // Not this computer's own address: that would lock the host out of their own server.
        if !addr.ip().is_loopback() {
            ids.push(format!("ip:{}", addr.ip()));
        }
        if ids.is_empty() {
            ids.push(format!("vimp:{name}"));
        }
        let now = self.unix_time();
        let (ban, saved) = self.bans.add(&ids, &name, reason, by, minutes, now);
        self.log.push(format!("ban #{}: {name} (id {id}) {} by {by}: {}", ban.id, ban.until(), ban.reason));
        // The player named, even when another ban rule would not match it, and whoever else it does.
        let (short, full) = Self::banned_refusal(&ban);
        self.put_out(id, &short, &full, &full);
        self.put_out_banned(&ban);
        Some((ban, saved))
    }

    /// Bans an identifier (`license:..`, `ip:..`, `vimp:..`), and puts out whoever has it.
    pub fn ban_identifier(&mut self, identifier: &str, minutes: Option<u64>, reason: &str, by: &str) -> Option<(bans::Ban, Result<(), String>)> {
        let id = bans::clean_identifier(identifier)?;
        let now = self.unix_time();
        let (ban, saved) = self.bans.add(&[id], "", reason, by, minutes, now);
        self.log.push(format!("ban #{}: {identifier} {} by {by}: {}", ban.id, ban.until(), ban.reason));
        self.put_out_banned(&ban);
        Some((ban, saved))
    }

    /// Lifts ban `#n`, or every ban of an identifier; how many.
    pub fn unban(&mut self, what: &str) -> Result<usize, String> {
        let now = self.unix_time();
        self.bans.remove(what, now)
    }

    /// A line from the server to one player's chat.
    pub fn tell(&mut self, id: u16, line: &str) {
        if let Some(line) = blob::clean_chat(line.as_bytes()) {
            self.chat_to(id, 0, "", &line);
        }
    }

    fn send(&mut self, to: SocketAddr, m: &Msg) {
        self.out.push((to, m.encode()));
    }

    fn send_player_raw(&mut self, addr: SocketAddr, token: u32, dgram: Vec<u8>) {
        if token != 0 {
            self.out.push((addr, Msg::wrap_token(token, &dgram)));
        } else {
            self.out.push((addr, dgram));
        }
    }

    fn next_session_token(&mut self) -> u32 {
        self.token_rng ^= self.token_rng << 13;
        self.token_rng ^= self.token_rng >> 7;
        self.token_rng ^= self.token_rng << 17;
        (self.token_rng as u32).max(1)
    }

    fn server_net_caps(&self) -> u8 {
        blob::NET_BATCH | blob::NET_QUANT | blob::NET_TOKEN
    }

    /// The datagrams to send, for the caller to take.
    pub fn take_out(&mut self) -> Vec<(SocketAddr, Vec<u8>)> {
        std::mem::take(&mut self.out)
    }

    /// vimp_client_logs: what came of the players' logs since the last call, (file under client_logs_dir, text to
    /// append), in order.
    pub fn take_client_logs(&mut self) -> Vec<(String, Vec<u8>)> {
        std::mem::take(&mut self.client_log_out)
    }

    pub fn player_names(&self) -> Vec<String> {
        self.players.iter().map(|(id, p)| format!("{}#{id}", p.name)).collect()
    }

    /// The client side of every started resource: (resource, its files). Players that run scripts
    /// get them when they say so, and those already in get them now.
    pub fn set_client_resources(&mut self, mut res: Vec<ClientResource>) {
        res.iter_mut().for_each(|c| c.prepare(self.file_key.as_ref()));
        self.client_resources = res;
        self.files = Arc::new(FileIndex::of(&self.client_resources));
        let ids: Vec<u16> = self.players.iter().filter(|(_, p)| p.scripts).map(|(&id, _)| id).collect();
        for id in ids {
            self.send_resources(id);
        }
    }

    /// Every client file of the started resources, each resource followed by its START.
    pub fn send_resources(&mut self, id: u16) {
        let Some(p) = self.players.get_mut(&id) else { return };
        for cr in &self.client_resources {
            push_resource(p, cr, self.file_key.as_ref());
        }
    }

    /// A resource started (or started again) while the server runs: it takes the place of the
    /// one of the same name, or goes last, and every player that runs scripts gets its files and
    /// START now. Players who join later get this version.
    pub fn start_client_resource(&mut self, mut cr: ClientResource) {
        cr.prepare(self.file_key.as_ref());
        for p in self.players.values_mut().filter(|p| p.scripts) {
            push_resource(p, &cr, self.file_key.as_ref());
        }
        match self.client_resources.iter_mut().find(|c| c.name == cr.name) {
            Some(c) => *c = cr,
            None => self.client_resources.push(cr),
        }
        self.files = Arc::new(FileIndex::of(&self.client_resources));
    }

    /// A resource stopped: players that run scripts get its STOP, and players who join later do
    /// not get it. False if it was not there.
    pub fn stop_client_resource(&mut self, name: &str) -> bool {
        let Some(i) = self.client_resources.iter().position(|c| c.name == name) else { return false };
        self.client_resources.remove(i);
        self.files = Arc::new(FileIndex::of(&self.client_resources));
        self.send_blob(-1, blob::KIND_STOP, &blob::stop(name));
        true
    }

    /// The key the client files are sealed with for the players' cache and HTTP (seal): set before the resources.
    /// Kept across restarts (main.rs: resources.key), so the players' caches stay good.
    pub fn set_file_key(&mut self, key: [u8; 32]) {
        self.file_key = Some(key);
        for c in &mut self.client_resources {
            c.cached.clear();
            c.prepare(Some(&key));
        }
        self.files = Arc::new(FileIndex::of(&self.client_resources));
    }

    /// sv_password, for HTTP (`http::Info::password`): the client files need it too.
    pub fn password(&self) -> Option<String> {
        self.cfg.password.clone().filter(|p| !p.is_empty())
    }

    /// The client files by their hash, for HTTP (`http::Info::files`).
    pub fn file_index(&self) -> Arc<FileIndex> {
        self.files.clone()
    }

    /// The names of the resources clients get, in start order.
    pub fn client_resource_names(&self) -> Vec<String> {
        self.client_resources.iter().map(|c| c.name.clone()).collect()
    }

    /// TriggerClientEvent: to player `target`, or to every player that runs scripts with -1.
    pub fn trigger_client(&mut self, target: i32, name: &str, args: &[u8]) {
        self.send_blob(target, blob::KIND_EVENT, &blob::event(name, args));
    }

    /// TriggerLatentClientEvent: as `trigger_client`, in pieces at `rate` bytes a second (0 or less:
    /// the default). A client that does not put pieces together gets it at once.
    pub fn trigger_client_latent(&mut self, target: i32, name: &str, args: &[u8], rate: i64) {
        let body = Arc::new(blob::event(name, args));
        if body.len() > blob::MAX_BLOB {
            self.say(&format!("latent event {name} not sent: {} bytes, the most is {}", body.len(), blob::MAX_BLOB));
            return;
        }
        let mut full = Vec::new();
        for (&id, p) in self.players.iter_mut() {
            if !p.scripts || (target >= 0 && target != id as i32) {
                continue;
            }
            if !p.latent {
                push_blob(&mut p.tx, blob::KIND_EVENT, &body);
            } else if !p.latent_out.push(body.clone(), rate) {
                full.push(id);
            }
        }
        for id in full {
            self.say(&format!("latent event {name} not sent to player {id}: too much is waiting to go to them"));
        }
    }

    /// A blob to player `target` (-1: every player that runs scripts), if it runs scripts.
    pub fn send_blob(&mut self, target: i32, kind: u8, body: &[u8]) {
        for (&id, p) in self.players.iter_mut() {
            if p.scripts && (target < 0 || target == id as i32) {
                push_blob(&mut p.tx, kind, body);
            }
        }
    }

    /// A replicated state bag key to the clients. An `entity:N` bag goes only to the entity's owner and the players who
    /// see it (and to a player when the entity comes into its range); a deletion (nil), and every other bag, to everyone.
    pub fn send_state(&mut self, bag: &str, key: &str, value: &[u8]) {
        let body = blob::state(bag, key, value);
        let net = bag.strip_prefix("entity:").and_then(|n| n.parse::<u16>().ok());
        let (Some(net), true) = (net, value != [0xc0]) else {
            return self.send_blob(-1, blob::KIND_STATE, &body);
        };
        let owner = self.entities.get(&net).map(|e| e.owner);
        let tell: Vec<u16> = self.players.iter().filter(|(&i, p)| p.scripts && (p.sees.contains(&net) || Some(i) == owner)).map(|(&i, _)| i).collect();
        for i in tell {
            self.send_blob(i as i32, blob::KIND_STATE, &body);
        }
    }

    pub fn player_addr(&self, id: u16) -> Option<SocketAddr> {
        self.players.get(&id).map(|p| p.addr)
    }

    /// What players did that scripts listen to, for the caller to take.
    pub fn take_script_in(&mut self) -> Vec<ScriptIn> {
        std::mem::take(&mut self.script_in)
    }

    pub fn player_name(&self, id: u16) -> Option<&str> {
        self.players.get(&id).map(|p| p.name.as_str())
    }

    /// The name a player is shown by: the one a script gave it (SetPlayerDisplayName), else its own.
    pub fn player_shown_name(&self, id: u16) -> Option<&str> {
        self.players.get(&id).map(|p| p.shown.as_deref().unwrap_or(p.name.as_str()))
    }

    /// SetPlayerDisplayName: the name the others see on that player (its name tag, the player list, players.json),
    /// e.g. a roleplay character's. Control characters go, it is cut to the protocol's `MAX_NAME`; an empty one
    /// gives the player's own name back. Its own name (what HELLO said) stays what `player_name`, the log, the
    /// identifiers and bans go by. False: no such player. Told at once to whoever sees the player, and to
    /// whoever sees it later with the rest of its nodes.
    pub fn set_shown_name(&mut self, id: u16, name: &str) -> bool {
        let clean: String = name.chars().filter(|c| !c.is_control()).collect();
        let clean = vimp_proto::clip(clean.trim()).trim_end().to_string();
        let Some(p) = self.players.get_mut(&id) else { return false };
        let shown = if clean.is_empty() || clean == p.name { None } else { Some(clean) };
        if p.shown == shown {
            return true;
        }
        p.shown = shown;
        let text = p.shown.clone().unwrap_or_else(|| p.name.clone());
        self.log.push(format!("name: {} (id {id}) is shown as {text}", p.name));
        // The in-game player list has everyone, far or near: the whole list again, as on a join.
        self.roster_news();
        let Some(e) = self.entities.get_mut(&id) else { return true };
        let version = e.nodes.get(&NODE_IDENTITY).map_or(1, |(v, _)| v.wrapping_add(1));
        let data = text.into_bytes();
        e.nodes.insert(NODE_IDENTITY, (version, data.clone()));
        self.to_seers(id, Item::Node { net: id, node: NODE_IDENTITY, version, data });
        true
    }

    /// What goes after `license:` in a player's identifiers (None: its client sent no key).
    pub fn player_license(&self, id: u16) -> Option<&str> {
        self.players.get(&id).and_then(|p| p.license.as_deref())
    }

    pub fn player_ids(&self) -> Vec<u16> {
        self.players.keys().copied().collect()
    }

    /// A player's last known position (GetEntityCoords(GetPlayerPed(id)) on the server).
    pub fn player_pos(&self, id: u16) -> Option<[f32; 3]> {
        self.entities.get(&id).and_then(|e| e.pose).map(|(_, p)| p.pos)
    }

    /// A player's measured round-trip time in whole milliseconds (GetPlayerPing on the server):
    /// the smoothed RTT the reliability layer already keeps. 0 while nothing has been measured
    /// yet, and for a player who is not connected.
    pub fn player_ping(&self, id: u16) -> i64 {
        self.players.get(&id).and_then(|p| p.tx.srtt).map_or(0, |r| r.round() as i64)
    }

    pub fn entity_count(&self) -> usize {
        self.entities.len()
    }

    pub fn player_bucket(&self, id: u16) -> Option<i32> {
        self.players.get(&id).map(|p| p.bucket)
    }

    pub fn entity_bucket(&self, net: u16) -> Option<i32> {
        self.entities.get(&net).map(|e| e.bucket)
    }

    pub fn set_player_routing_bucket(&mut self, id: u16, bucket: i32) -> bool {
        let Some(p) = self.players.get_mut(&id) else { return false };
        p.bucket = bucket;
        if let Some(e) = self.entities.get_mut(&id) {
            e.bucket = bucket;
        }
        true
    }

    pub fn set_entity_routing_bucket(&mut self, net: u16, bucket: i32) -> bool {
        let Some(e) = self.entities.get_mut(&net) else { return false };
        e.bucket = bucket;
        if e.kind == ENTITY_PLAYER {
            if let Some(p) = self.players.get_mut(&net) {
                p.bucket = bucket;
            }
        }
        true
    }

    pub fn entity_view(&self, net: u16) -> Option<entities::EntityView> {
        let e = self.entities.get(&net)?;
        Some(entities::EntityView {
            net,
            kind: e.kind,
            owner: e.owner,
            bucket: e.bucket,
            pos: e.pose.map(|(_, p)| p.pos),
        })
    }

    pub fn entity_views(&self) -> Vec<entities::EntityView> {
        self.entities
            .iter()
            .map(|(&net, e)| entities::EntityView {
                net,
                kind: e.kind,
                owner: e.owner,
                bucket: e.bucket,
                pos: e.pose.map(|(_, p)| p.pos),
            })
            .collect()
    }

    /// Network ids are shared by players and entities: a player's entity has its id.
    fn free_id(&mut self) -> u16 {
        loop {
            self.next_id = if self.next_id >= deferral::TEMP_IDS - 1 { 1 } else { self.next_id + 1 };
            if !self.entities.contains_key(&self.next_id) && !self.players.contains_key(&self.next_id) {
                return self.next_id;
            }
        }
    }

    /// `now`: the server's clock, in milliseconds (the shared clock).
    pub fn on_datagram(&mut self, from: SocketAddr, b: &[u8], now: u64) {
        self.now = now;
        self.poll(now);
        self.flood.set(self.cfg.flood);
        // The server list and freeroam ask what we are, outside any session.
        if let Some(t) = read_info_request(b) {
            let info = ServerInfo {
                t,
                version: VERSION,
                name: self.cfg.name.clone(),
                players: self.players.len().min(255) as u8,
                max: self.cfg.max.min(255) as u8,
                spawn: self.cfg.spawn,
                locked: self.cfg.locked(),
            };
            let reply = info.encode();
            // A source address can be forged: a reply bigger than the request, to one that is no player, is paid for.
            if self.by_addr.contains_key(&from) || self.flood.unauth(from.ip(), b.len(), reply.len(), now) {
                self.out.push((from, reply));
            }
            return;
        }
        let unwrapped;
        let (b, pkt_token) = if let Some((tok, inner)) = Msg::unwrap_token(b) {
            unwrapped = inner;
            (&unwrapped[..], Some(tok))
        } else {
            (b, None)
        };
        if let Some(v) = Msg::hello_version(b) {
            if v != VERSION && !self.by_addr.contains_key(&from) {
                let reason = format!("protocol {v}, server speaks {VERSION}: update vimp.asi");
                self.send(from, &Msg::Refuse { reason });
                return;
            }
        }
        let Some(m) = Msg::decode(b) else { return };
        let key = Msg::hello_key(b);
        let id = self.by_addr.get(&from).copied();
        if let Some(p) = id.and_then(|id| self.players.get_mut(&id)) {
            if p.session_token != 0 && !matches!(m, Msg::Hello { .. }) {
                if pkt_token == Some(p.session_token) {
                    p.token_active = true;
                } else if p.token_active || pkt_token.is_some() {
                    self.spoof_dropped += 1;
                    return;
                }
            }
            p.last_seen = now;
        }
        // A player put out a moment ago: say it again, in case the first REFUSE was lost.
        if id.is_none() {
            if let Some(k) = self.kicked.get(&from) {
                let again = match &m {
                    Msg::Ping { .. } => true,
                    Msg::Hello { .. } => Msg::hello_session(b) == k.session,
                    _ => false,
                };
                if again {
                    if !self.flood.unauth(from.ip(), b.len(), k.refuse.len(), now) {
                        return;
                    }
                    self.out.push((from, k.refuse.clone()));
                    if matches!(m, Msg::Hello { .. }) {
                        return;
                    }
                } else if matches!(m, Msg::Hello { .. }) {
                    self.kicked.remove(&from);
                }
            }
        }
        // Another HELLO of one still connecting, or its goodbye.
        let mut replaced = Vec::new();
        if let (None, Some(waiting)) = (id, self.pending_at(from)) {
            match m {
                Msg::Hello { .. } if self.hello_while_connecting(waiting, Msg::hello_session(b), &mut replaced, now) => return,
                Msg::Bye => return self.cancel_connecting(waiting, "left"),
                _ => {}
            }
        }
        match (m, id) {
            // A password preflight: never creates a player or reserves a slot.
            (Msg::AuthCheck { hash }, _) => {
                if self.cfg.locked() {
                    let expected = crate::ident::sha256(self.cfg.password.as_deref().unwrap().as_bytes());
                    let expected = expected.iter().map(|b| format!("{b:02x}")).collect::<String>();
                    let ok = !hash.is_empty()
                        && hash.len() == expected.len()
                        && hash.iter().all(|c| c.is_ascii_hexdigit())
                        && String::from_utf8_lossy(&hash).eq_ignore_ascii_case(&expected);
                    let reason = if ok { "Password Good" } else if hash.is_empty() { "this server needs a password" } else { "wrong password" };
                    self.send(from, &Msg::AuthReply { ok, reason: reason.into() });
                } else {
                    self.send(from, &Msg::AuthReply { ok: true, reason: "No password required".into() });
                }
            }
            (Msg::Hello { name, .. }, None) => {
                // An empty one is none: a client that sends its session number sends a password field always.
                let pw = Msg::hello_password(b).filter(|p| !p.is_empty());
                if self.cfg.locked() {
                    // Compare SHA-256 hashes: the client sends hex(sha256(password)), we hash sv_password the same way.
                    let hash = crate::ident::sha256(self.cfg.password.as_deref().unwrap().as_bytes());
                    let expected = hash.iter().map(|b| format!("{b:02x}")).collect::<String>();
                    if pw.as_deref() != Some(expected.as_str()) {
                        let why = if pw.is_some() { "wrong password" } else { "this server needs a password" };
                        self.log.push(format!("refused {from} ({name}): {why}"));
                        self.send(from, &Msg::Refuse { reason: why.into() });
                        return;
                    }
                    // Positive, server-authoritative confirmation that the password matched.
                    self.send(from, &Msg::AuthReply { ok: true, reason: "Password Good".into() });
                }
                if self.client_versions.len() > 4096 {
                    self.client_versions.clear();
                }
                match Msg::hello_client_version(b) {
                    Some(v) => self.client_versions.insert(from, v),
                    None => self.client_versions.remove(&from),
                };
                if let Some(need) = self.cfg.min_client.clone() {
                    let have = Msg::hello_client_version(b);
                    let older = match &have {
                        None => true,
                        Some(h) => vimp_proto::version_cmp(h, &need).is_none_or(|o| o == std::cmp::Ordering::Less),
                    };
                    if older {
                        let had = have.as_deref().unwrap_or("older than 0.2.9-beta.2");
                        // The short reason is cut at 32 bytes (what an older client shows); the text says the rest.
                        let short = format!("Update VI:MP to {need}+");
                        let full = format!(
                            "This server runs VI:MP {need} and lets in that version or newer; your game has {had}. Update with the launcher{}.",
                            if need.contains('-') { " (the Beta channel: this is a beta)" } else { "" }
                        );
                        self.log.push(format!("refused {from} ({name}): client {had}, the server wants {need} or newer"));
                        self.out.push((from, Msg::refuse_with_text(&short, &full)));
                        return;
                    }
                }
                self.join(from, name, key, Msg::hello_server_key(b), Msg::hello_session(b), replaced, now)
            }
            // A late HELLO of an earlier start (one this session replaced): not ours to answer.
            (Msg::Hello { .. }, Some(id))
                if Msg::hello_session(b).is_some_and(|n| self.players[&id].replaced.contains(&n)) =>
            {
                self.log.push(format!("{from}: a late HELLO of an earlier start, ignored"));
            }
            // Another start of the client from the same address (its reliable lanes begin again at 1): what this
            // session sent and was told means nothing to it. A new session, as from a new address.
            (Msg::Hello { name, .. }, Some(id))
                if Msg::hello_session(b).is_some_and(|n| self.players[&id].session != Some(n)) =>
            {
                let mut replaced = std::mem::take(&mut self.players.get_mut(&id).unwrap().replaced);
                replaced.extend(self.players[&id].session);
                if replaced.len() > REPLACED_KEPT {
                    replaced.drain(..replaced.len() - REPLACED_KEPT);
                }
                self.drop_player(id, RECONNECTED);
                self.join(from, name, key, Msg::hello_server_key(b), Msg::hello_session(b), replaced, now);
            }
            // Our WELCOME was lost, or a repeated HELLO of this start came late: say it again.
            (Msg::Hello { .. }, Some(id)) => self.welcome(from, id, now),
            (Msg::Ping { t }, _) => {
                let pong = Msg::Pong { t, server_ms: now }.encode();
                if id.is_some() || self.flood.unauth(from.ip(), b.len(), pong.len(), now) {
                    self.out.push((from, pong));
                }
            }
            (Msg::Move { net, seq, t, pose }, Some(id)) => {
                let epoch = Msg::move_epoch(b);
                let Some(e) = self.entities.get_mut(&net) else { return };
                if e.owner != id {
                    return;
                }
                // Only the owner's flood counts against the entity (not one aimed at someone else's).
                if !self.flood.mov(id, net, now) {
                    return;
                }
                // From an earlier time this player had it (an older client sends no epoch: its MOVE stands).
                if epoch.is_some_and(|ep| ep != e.epoch) {
                    return;
                }
                // Late or repeated datagrams are older than what we hold.
                if e.seq_known && seq.wrapping_sub(e.seq) as i32 <= 0 {
                    return;
                }
                let first = e.pose.is_none() && net == id;
                let reported = e.handed_at.take().is_some();
                e.seq = seq;
                e.seq_known = true;
                let instant = self.cfg.relay_instant;
                // The pose it replaces was not in a snapshot yet when it came after the last tick: kept for the next
                // (relay_instant: it already went on as it came).
                if let Some(prev) = e.pose.filter(|_| e.fresh_since_tick && !e.relayed) {
                    e.fresh.push(prev);
                    if e.fresh.len() > FRESH_KEPT {
                        e.fresh.remove(0);
                    }
                }
                e.fresh_since_tick = true;
                e.relayed = instant;
                e.pose = Some((t, pose));
                e.last_pose_at = Some(now);
                let kind = e.kind;

                if reported {
                    let what = if e.kind == ENTITY_PED { "npc" } else { "vehicle" };
                    e.skipped.clear();
                    let name = self.players[&id].name.clone();
                    self.log.push(format!("{what} {net}: {name} (id {id}) reports it"));
                }
                if first {
                    let name = self.players[&id].name.clone();
                    self.log.push(format!("{name} (id {id}) first pose {:.1} {:.1} {:.1}", pose.pos[0], pose.pos[1], pose.pos[2]));
                }
                if instant {
                    // On to everyone who sees it (a player who does not yet gets it, with the entity, at the tick):
                    // at once with relay_batch_ms 0, else with the other poses of the next few ms.
                    let mut to = self.seers_of(net);
                    to.retain(|&i| i != id);
                    let batch = self.cfg.relay_batch_ms;
                    for i in to {
                        // Distance rates: fewer of a far one's poses (a pose held back goes at no tick either: the
                        // entity counts as relayed). The receiver's playback measures each sender's interval itself.
                        if !self.rate_goes(i, net, kind, t, &pose) {
                            continue;
                        }
                        let due = self.relay_last.get(&i).map_or(now, |&l| (l + batch).max(now));
                        let q = self.relay_out.entry(i).or_insert_with(|| (Vec::new(), due));
                        // Older poses of the same entity still waiting go too, oldest first (at most FRESH_KEPT of
                        // them, as a tick sends): poses that came bunched (a sender's hitch, a burst on its link) are
                        // each a point of its path. Keeping only the newest drew a straight line across the corner
                        // the others turned.
                        let waiting = q.0.iter().filter(|m| m.net == net).count();
                        if waiting > FRESH_KEPT {
                            if let Some(i) = q.0.iter().position(|m| m.net == net) {
                                q.0.remove(i);
                            }
                        }
                        q.0.push(Moved { net, t, pose });
                        self.relay_due = Some(self.relay_due.map_or(q.1, |d| d.min(q.1)));
                    }
                    self.poll(now);
                }
            }
            (Msg::Rel { seq, item }, Some(id)) => {
                let items = self.players.get_mut(&id).unwrap().rx.on_rel(seq, item);
                for it in items {
                    self.on_item(id, it);
                }
            }
            (Msg::RelBatch { ack_upto, ack_mask, items }, Some(id)) => {
                self.players.get_mut(&id).unwrap().tx.on_ack_at(ack_upto, ack_mask, now);
                let mut ready = Vec::new();
                if let Some(p) = self.players.get_mut(&id) {
                    for (seq, item) in items {
                        ready.extend(p.rx.on_rel(seq, item));
                    }
                }
                for it in ready {
                    self.on_item(id, it);
                }
            }
            (Msg::Ack { upto, mask }, Some(id)) => {
                let p = self.players.get_mut(&id).unwrap();
                p.tx.on_ack_at(upto, mask, now);
                // An old client may append a snapshot tick (the removed delta snapshots): ignored.
            }
            (Msg::Bye, Some(id)) => self.drop_player(id, "left"),
            (Msg::VoiceState { channel, listens }, Some(id)) => {
                let p = self.players.get_mut(&id).unwrap();
                p.voice_channel = channel;
                p.voice_listens = listens.into_iter().filter(|&c| c != 0).collect();
            }
            (Msg::Voice { seq, flags, range, channels, players, data }, Some(id)) => {
                self.voice(id, now, seq, flags, range, &channels, &players, data)
            }
            _ => {}
        }
        if self.cfg.relay_instant {
            self.flush_reliable(now, id);
        }
    }

    /// relay_instant: the poses waiting for their batch go, when it is due. The server's loop calls it every pass
    /// (every datagram and at least every 5 ms); a datagram and the tick call it too.
    pub fn poll(&mut self, now: u64) {
        if self.relay_due.is_some_and(|d| now >= d) {
            self.flush_relay(now);
        }
        self.global_blips_step(now);
    }

    fn global_blips_step(&mut self, now: u64) {
        const EVERY_MS: u64 = 1000;
        const MAX_POSE_AGE_MS: u64 = 2000;

        if !self.cfg.global_blips || !self.features.playerblips {
            self.global_blips_sent_at = None;
            return;
        }
        let recipients: Vec<(u16, SocketAddr, u32)> = self
            .players
            .iter()
            .filter(|(_, p)| p.global_blips)
            .map(|(&id, p)| (id, p.addr, p.session_token))
            .collect();
        if recipients.is_empty() || self.global_blips_sent_at.is_some_and(|last| now.saturating_sub(last) < EVERY_MS) {
            return;
        }
        self.global_blips_sent_at = Some(now);
        self.global_blips_seq = self.global_blips_seq.wrapping_add(1);
        let seq = self.global_blips_seq;
        let positions: Vec<(u16, [f32; 3])> = self
            .players
            .iter()
            .filter_map(|(&id, p)| {
                if p.dead {
                    return None;
                }
                let e = self.entities.get(&id)?;
                if now.saturating_sub(e.last_pose_at?) > MAX_POSE_AGE_MS {
                    return None;
                }
                let (_, pose) = e.pose?;
                pose.pos.iter().all(|v| v.is_finite()).then_some((id, pose.pos))
            })
            .take(vimp_proto::GLOBAL_BLIPS_MAX_PLAYERS)
            .collect();
        for (recipient, addr, token) in recipients {
            let visible: Vec<_> = positions.iter().copied().filter(|(id, _)| *id != recipient).collect();
            let parts = visible.len().div_ceil(vimp_proto::GLOBAL_BLIPS_PER_PACKET).max(1) as u8;
            for (part, players) in visible.chunks(vimp_proto::GLOBAL_BLIPS_PER_PACKET).enumerate() {
                let dgram = Msg::GlobalBlips { seq, part: part as u8, parts, players: players.to_vec() }.encode();
                self.send_player_raw(addr, token, dgram);
            }
            if visible.is_empty() {
                let dgram = Msg::GlobalBlips { seq, part: 0, parts: 1, players: Vec::new() }.encode();
                self.send_player_raw(addr, token, dgram);
            }
        }
    }

    /// Distance rates, always on, players and vehicles alike: a player is sent fewer poses of what is far from it, as
    /// GTA V's update levels do: every pose within 50 m, 20 a second to 150 m, 10 to 300 m, 5 past it
    /// (`entities::rate_interval_ms`), but every one of what it aims at. Whether this pose of `net` (taken at `t`)
    /// goes on to player `to`.
    fn rate_goes(&mut self, to: u16, net: u16, _kind: u8, t: u32, pose: &Pose) -> bool {
        let Some(me) = self.entities.get(&to) else { return true };
        let Some((_, my)) = me.pose else { return true };
        let mut every = entities::rate_interval_ms(my.dist2(pose));
        // What it aims at (its WEAPON node: aiming, and the point within 12 m of this one) comes in full.
        if every > 0 && me.nodes.get(&NODE_WEAPON).and_then(|(_, d)| sync::aim_point(d)).is_some_and(|a| {
            let d = [a[0] - pose.pos[0], a[1] - pose.pos[1], a[2] - pose.pos[2]];
            d[0] * d[0] + d[1] * d[1] + d[2] * d[2] <= 12.0 * 12.0
        }) {
            every = 0;
        }
        if every == 0 {
            self.rate_next.remove(&(to, net));
            self.rate_sent += 1;
            return true;
        }
        let (go, next) = entities::rate_due(self.rate_next.get(&(to, net)).copied(), t, every);
        self.rate_next.insert((to, net), next);
        if go {
            self.rate_sent += 1;
        } else {
            self.rate_held += 1;
        }
        go
    }

    fn flush_relay(&mut self, now: u64) {
        let ready: Vec<u16> = self.relay_out.iter().filter(|(_, (_, due))| *due <= now).map(|(&i, _)| i).collect();
        self.relay_last.retain(|i, _| self.players.contains_key(i));
        let max_dgram = self.cfg.max_dgram_bytes.clamp(512, vimp_proto::SNAPSHOT_MAX_BYTES);
        for i in ready {
            let Some((mut moved, _)) = self.relay_out.remove(&i) else { continue };
            let Some(p) = self.players.get_mut(&i) else { continue };
            self.relay_last.insert(i, now);
            // Still seen and still there (a pose after its entity's GONE would bring it back).
            moved.retain(|m| p.sees.contains(&m.net) && self.entities.contains_key(&m.net));
            let a = p.addr;
            let tok = p.session_token;
            let use_quant = (p.net_caps & blob::NET_QUANT) != 0;
            let batch_ack = (p.net_caps & blob::NET_BATCH) != 0 && p.rx.is_ack_due();
            let mut ack_opt = batch_ack.then(|| p.rx.ack_pair());
            if ack_opt.is_some() && !moved.is_empty() {
                p.rx.clear_ack_due();
            }
            if use_quant {
                p.quant_seq = p.quant_seq.wrapping_add(1).max(1);
                let qseq = p.quant_seq;
                let chunks = Msg::encode_snapshot_quant(qseq, &moved, ack_opt.take(), max_dgram);
                for dgram in chunks {
                    self.send_player_raw(a, tok, dgram);
                }
            } else {
                let cap = if ack_opt.is_some() { max_dgram.saturating_sub(9) } else { max_dgram };
                for chunk in vimp_proto::snapshot_chunks(&moved, PER_PACKET, cap) {
                    let dgram = Msg::snapshot_with_ack(self.tick, chunk, ack_opt.take());
                    self.send_player_raw(a, tok, dgram);
                }
            }
        }
        self.relay_due = self.relay_out.values().map(|(_, d)| *d).min();
    }

    /// relay_instant: the reliable items queued by this datagram (events, nodes, seats) go now, not at the next tick,
    /// and its sender gets its ack now (its resend wait follows the round trip it measures).
    fn flush_reliable(&mut self, now: u64, from: Option<u16>) {
        let max_dgram = self.cfg.max_dgram_bytes.clamp(512, vimp_proto::SNAPSHOT_MAX_BYTES);
        let mut sends: Vec<(SocketAddr, u32, Vec<u8>)> = Vec::new();
        for (&i, p) in self.players.iter_mut() {
            let tok = p.session_token;
            // Nothing queued and nothing due for this one (a comparison): skip it, but for the ack it owes the sender.
            if !p.tx.has_work(now) {
                if Some(i) == from {
                    if let Some(a) = p.rx.take_ack() {
                        sends.push((p.addr, tok, a.encode()));
                    }
                }
                continue;
            }
            if (p.net_caps & blob::NET_BATCH) != 0 {
                let (upto, mask) = p.rx.ack_pair();
                let batches = p.tx.due_batches(now, 64, max_dgram, upto, mask);
                if !batches.is_empty() {
                    p.rx.clear_ack_due();
                    for m in batches {
                        sends.push((p.addr, tok, m.encode()));
                    }
                }
            } else {
                for m in p.tx.due(now, 64) {
                    sends.push((p.addr, tok, m.encode()));
                }
            }
            if Some(i) == from {
                if let Some(a) = p.rx.take_ack() {
                    sends.push((p.addr, tok, a.encode()));
                }
            }
        }
        for (a, tok, d) in sends {
            self.send_player_raw(a, tok, d);
        }
    }

    /// A frame of `id`'s voice, to the members of `channels` and those listening to them, to
    /// `players`, and with VF_PROXIMITY to everyone within `range` metres.
    #[allow(clippy::too_many_arguments)]
    fn voice(&mut self, id: u16, now: u64, seq: u16, flags: u8, range: f32, channels: &[i32], players: &[u16], data: Vec<u8>) {
        let p = self.players.get_mut(&id).unwrap();
        let second = now / 1000;
        if p.voice_window.0 != second {
            p.voice_window = (second, 0);
        }
        p.voice_window.1 += 1;
        if p.voice_window.1 > MAX_VOICE_PER_S || data.is_empty() {
            return;
        }
        if p.voice_muted {
            self.voice_ack(id, now, seq, 0, VA_MUTED);
            return;
        }
        let range = range.clamp(0.0, MAX_VOICE_RANGE);
        let here = self.player_pos(id);
        let mut to = Vec::new();
        for (&rid, r) in &self.players {
            if rid == id {
                continue;
            }
            let by_channel = channels.iter().any(|&c| c != 0 && (r.voice_channel == c || r.voice_listens.contains(&c)));
            let near = flags & VF_PROXIMITY != 0
                && match (here, self.player_pos(rid)) {
                    (Some(a), Some(b)) => {
                        let d = [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
                        d[0] * d[0] + d[1] * d[1] + d[2] * d[2] <= range * range
                    }
                    _ => false,
                };
            if by_channel || players.contains(&rid) || near {
                to.push(r.addr);
            }
        }
        let heard_by = to.len().min(u16::MAX as usize) as u16;
        let m = Msg::VoiceFrom { from: id, seq, range, data }.encode();
        for addr in to {
            self.out.push((addr, m.clone()));
        }
        self.voice_ack(id, now, seq, heard_by, 0);
    }

    /// Tells a speaker that its voice arrives and how many players it went to, four times a second
    /// while it talks: its client shows it, so the speaker knows they are heard.
    fn voice_ack(&mut self, id: u16, now: u64, seq: u16, heard_by: u16, flags: u8) {
        let Some(p) = self.players.get_mut(&id) else { return };
        if now.saturating_sub(p.voice_ack_at) < VOICE_ACK_MS && p.voice_ack_at != 0 {
            return;
        }
        p.voice_ack_at = now;
        let addr = p.addr;
        self.out.push((addr, Msg::VoiceAck { seq, heard_by, flags }.encode()));
    }

    /// Server scripts mute a player's voice for everyone (MumbleSetPlayerMuted).
    pub fn set_voice_muted(&mut self, id: u16, muted: bool) {
        if let Some(p) = self.players.get_mut(&id) {
            p.voice_muted = muted;
        }
    }

    /// Set the chat mute for a connected player.
    pub fn set_chat_muted(&mut self, id: u16, muted: bool) -> bool {
        let Some(p) = self.players.get_mut(&id) else { return false };
        p.chat_muted = muted;
        true
    }

    /// Reject ordinary chat from a muted player, including a line queued before the mute.
    pub fn reject_muted_chat(&mut self, id: u16) -> bool {
        if self.players.get(&id).is_some_and(|p| p.chat_muted) {
            self.chat_to(id, 0, "", "Your chat is muted.");
            true
        } else {
            false
        }
    }

    /// WELCOME, repeating the session number of the player's HELLO (an older client sent none: none back).
    fn welcome(&mut self, to: SocketAddr, id: u16, now: u64) {
        let (tick_hz, session) = (self.cfg.tick_hz, self.players.get(&id).and_then(|p| p.session));
        match session {
            Some(n) => self.out.push((to, Msg::welcome_with_session(id, tick_hz, now, n))),
            None => self.send(to, &Msg::Welcome { id, tick_hz, server_ms: now }),
        }
    }

    /// True, and the client told, if a ban keeps it out.
    fn refuse_banned(&mut self, from: SocketAddr, name: &str, license: Option<&str>) -> bool {
        let Some(ban) = self.bans.find(&identifiers_of(from, name, license), self.unix_time()) else { return false };
        let (short, full) = Self::banned_refusal(ban);
        self.log.push(format!("refused {from} ({name}): banned (#{})", ban.id));
        self.out.push((from, Msg::refuse_with_text(&short, &full)));
        true
    }

    /// A new client's HELLO, past the password: refused, kept connecting, or in.
    #[allow(clippy::too_many_arguments)]
    fn join(&mut self, from: SocketAddr, name: String, key: Option<String>, server_key: Option<String>, session: Option<u64>, replaced: Vec<u64>, now: u64) {
        let name = if name.trim().is_empty() { "player".to_string() } else { name.trim().to_string() };
        let Some(license) = self.license_of(from, &name, key, server_key) else { return };
        if self.refuse_banned(from, &name, license.as_deref()) {
            return;
        }
        // Not "server full" yet: a resource may keep a queue with deferrals.
        if self.ask {
            return self.hold(from, name, license, session, replaced, now);
        }
        self.enter(from, name, license, session, replaced, None, now);
    }

    /// The license a joining game is known by (keys.rs): from its key as before, or from its per-server key when its
    /// HELLO ends with one. None: refused, and told why (its license comes in only with another server key).
    fn license_of(&mut self, from: SocketAddr, name: &str, key: Option<String>, server_key: Option<String>) -> Option<Option<String>> {
        if !self.cfg.server_keys {
            return Some(key.map(|k| ident::license(&k)));
        }
        let mut saved = None;
        let who = self.links.who(key.as_deref(), server_key.as_deref(), self.unix_time(), &mut saved);
        if let Some(e) = saved {
            self.log.push(format!("server keys: {e}"));
        }
        match who {
            keys::Who::Plain(license) => Some(license),
            keys::Who::Keyed(license, state) => {
                if state == keys::STATE_LINKED {
                    self.log.push(format!("server keys: {name} keeps license:{license}, now linked to its server key"));
                }
                if self.key_states.len() > 4096 {
                    self.key_states.clear();
                }
                self.key_states.insert(from, state);
                Some(Some(license))
            }
            keys::Who::Refused(license) => {
                let short = "Server key needed (server_keys)";
                let full = format!(
                    "This server knows license:{license} by its per-server key, and this game did not say it. \
                     Turn on server_keys=1 in vimp.ini on the PC you play from, or ask the server's owner to run \
                     license_unlink {license} if you moved to another PC."
                );
                self.log.push(format!("refused {from} ({name}): license:{license} is linked to another server key"));
                self.out.push((from, Msg::refuse_with_text(short, &full)));
                None
            }
        }
    }

    /// The player is in (WELCOME), unless the server is full.
    #[allow(clippy::too_many_arguments)]
    fn enter(&mut self, from: SocketAddr, name: String, license: Option<String>, session: Option<u64>, replaced: Vec<u64>, old: Option<u16>, now: u64) {
        // Coming back after a crash or a lost connection: the old session would linger until it times
        // out (TIMEOUT_MS), as a frozen copy that also takes a slot. FiveM drops it at once
        // ("Reconnecting"); so do we. Same install key AND same name, so two games on one PC (one
        // install, two names) do not throw each other out.
        if let Some(lic) = license.as_deref() {
            let ghosts: Vec<u16> = self
                .players
                .iter()
                .filter(|(_, p)| p.addr != from && p.license.as_deref() == Some(lic) && p.name.eq_ignore_ascii_case(&name))
                .map(|(&id, _)| id)
                .collect();
            for id in ghosts {
                self.drop_player(id, RECONNECTED);
            }
        }
        if self.players.len() >= self.cfg.max {
            self.send(from, &Msg::Refuse { reason: "server full".into() });
            return;
        }
        let id = self.free_id();
        self.log.push(format!("join: {name} (id {id}) from {from}"));
        let mut nodes = BTreeMap::new();
        // The name, as a node of the player's entity: whoever sees it gets it with the rest.
        nodes.insert(NODE_IDENTITY, (1, name.as_bytes().to_vec()));
        // Persisted outfit for this character: version 0 so the joining client's
        // own outfit (version 1+) always wins if it changed since last time.
        if let Some(saved) = self.outfits.get(&Self::outfit_key(license.as_deref(), &name)) {
            for (&node, data) in saved {
                nodes.insert(node, (0, data.clone()));
            }
        }
        self.entities.insert(id, Entity::new(id, ENTITY_PLAYER, nodes));
        let mut tx = RelSend::default();
        tx.rto_mode = true;
        tx.fast_retransmit = true;
        tx.bulk_bps = u64::from(self.cfg.bulk_kbps) * 125;
        tx.bulk_window = self.cfg.bulk_window.max(8);
        self.players.insert(
            id,
            Player {
                addr: from,
                client_version: self.client_versions.remove(&from),
                joined_at: now,
                integrity_hello: false,
                integrity_layer: false,
                integrity_report: None,
                integrity_judged: false,
                integrity_spared: false,
                integrity_said: Vec::new(),
                name: name.clone(),
                shown: None,
                last_seen: now,
                tx,
                rx: RelRecv::default(),
                sees: HashSet::new(),
                sees_spare: HashSet::new(),
                asm: blob::Asm::default(),
                latent: false,
                latent_out: latent::Outbox::default(),
                latent_in: latent::Inbox::default(),
                scripts: false,
                cache: false,
                js: false,
                cs: false,
                key_sent: false,
                offered: HashSet::new(),
                chat: false,
                roster: false,
                global_blips: false,
                said: VecDeque::new(),
                voice_channel: 0,
                voice_listens: HashSet::new(),
                voice_window: (0, 0),
                voice_muted: false,
                chat_muted: false,
                voice_ack_at: 0,
                license,
                vehicles: false,
                session,
                replaced,
                combat: false,
                shots: combat::Bucket::new(combat::SHOT_BURST),
                hits: combat::Bucket::new(combat::HIT_BURST),
                drops: false,
                world: false,
                explosions: combat::Bucket::new(world::EXPLOSION_BURST),
                state_writes: combat::Bucket::new(STATE_BURST),
                npcs: false,
                bucket: entities::DEFAULT_BUCKET,
                dead: false,
                last_hurt: None,
                log_file: None,
                log_window: (0, 0),
                log_dropped: 0,
                net_caps: 0,
                session_token: 0,
                token_active: false,
                quant_seq: 0,
                prio: entities::PriorityScheduler::default(),
                objects: false,
                traffic: false,
                crime: false,
            },
        );
        let key = self.pvp_key(id);
        self.pvp.join(&key, now);
        self.roster_news();
        self.script_in.push(ScriptIn::Joined { id, name, old });
        self.by_addr.insert(from, id);
        self.welcome(from, id, now);
        // Per-server keys: how this server knows the game (its HELLO ended with a server key).
        if let Some(state) = self.key_states.remove(&from) {
            self.blob_to(id, blob::KIND_HELLO_KEYS, &[state]);
        }
    }

    /// Something to every player who sees entity `net`, but its owner.
    fn to_seers(&mut self, net: u16, item: Item) {
        let Some(list) = self.seers.get(&net) else { return };
        for i in list {
            if let Some(p) = self.players.get_mut(i) {
                if p.sees.contains(&net) {
                    p.tx.push(item.clone());
                }
            }
        }
    }

    /// The players that see `net` now, ascending (not its owner: it never sees its own).
    fn seers_of(&self, net: u16) -> Vec<u16> {
        self.seers.get(&net).map_or_else(Vec::new, |l| l.iter().copied().filter(|i| self.players.get(i).is_some_and(|p| p.sees.contains(&net))).collect())
    }

    /// `seers` from the players' `sees`: once a tick, after they are built.
    fn rebuild_seers(&mut self) {
        for l in self.seers.values_mut() {
            l.clear();
        }
        for (&id, p) in &self.players {
            for &net in &p.sees {
                self.seers.entry(net).or_default().push(id);
            }
        }
        if self.tick % 256 == 0 {
            self.seers.retain(|_, l| !l.is_empty());
        }
    }

    fn on_item(&mut self, id: u16, it: Item) {
        // Put out by an earlier item of the same datagram.
        if !self.players.contains_key(&id) {
            return;
        }
        match it {
            Item::Node { net, node, version, data } => {
                let Some(e) = self.entities.get(&net) else { return };
                // A player's name is the server's: it is what HELLO said.
                if e.owner != id || (node == NODE_IDENTITY && e.kind == ENTITY_PLAYER) {
                    return;
                }
                if !self.flood.node(id, net, node, self.now) {
                    return;
                }
                let Some(e) = self.entities.get_mut(&net) else { return };
                if e.nodes.get(&node).is_some_and(|(v, _)| !newer16(version, *v)) {
                    return;
                }
                // A player's weapon, when it changes (not its aim flag): one console line, for the sync audit's reader.
                let weapon_change = if node == NODE_WEAPON && net == id && e.kind == ENTITY_PLAYER {
                    let was = e.nodes.get(&node).and_then(|(_, d)| sync::read_weapon_node(d)).map(|h| h.weapon);
                    sync::read_weapon_node(&data).map(|h| h.weapon).filter(|w| Some(*w) != was)
                } else {
                    None
                };
                let model_change = if node == vimp_proto::NODE_APPEARANCE {
                    let was = e.nodes.get(&node).and_then(|(_, d)| vimp_proto::read_appearance(d)).map_or(0, |a| a.0);
                    vimp_proto::read_appearance(&data).map(|a| a.0).filter(|m| *m != was).map(|m| (e.kind, m, was))
                } else {
                    None
                };
                e.nodes.insert(node, (version, data.clone()));
                // Persist a player's outfit pieces whenever they change, so the
                // look survives a reconnect and is restored to the entity on join.
                if net == id && e.kind == ENTITY_PLAYER && (vimp_proto::NODE_OUTFIT..=11).contains(&node) {
                    let mut saved = BTreeMap::new();
                    for (&n, (_, d)) in &e.nodes {
                        if (vimp_proto::NODE_OUTFIT..=11).contains(&n) {
                            saved.insert(n, d.clone());
                        }
                    }
                    let key = {
                        let ply = self.players.get(&id);
                        Self::outfit_key(
                            ply.and_then(|p| p.license.as_deref()),
                            ply.map(|p| p.name.as_str()).unwrap_or("player"),
                        )
                    };
                    self.outfits.insert(key, saved);
                    self.outfits_dirty = true;
                }
                if node == vimp_proto::NODE_TRAFFIC {
                    if let Some((tkind, _)) = vimp_proto::read_traffic_meta(&data) {
                        self.traffic.set_kind(net, tkind);
                    }
                }
                if let Some((kind, model, was)) = model_change {
                    self.script_in.push(ScriptIn::Model { net, owner: id, kind, model, was });
                }
                if let Some(w) = weapon_change {
                    self.script_in.push(ScriptIn::PlayerWeapon { id, weapon: u64::from(w) });
                    let name = self.players.get(&id).map(|p| p.name.clone()).unwrap_or_default();
                    self.log.push(if w == 0 { format!("weapon: {name} (id {id}) holds nothing") } else { format!("weapon: {name} (id {id}) holds 0x{w:08X}") });
                }
                let player_vehicle = node == NODE_VEHICLE && net == id && e.kind == ENTITY_PLAYER;
                let player_health = node == NODE_HEALTH && net == id && e.kind == ENTITY_PLAYER;
                if player_vehicle {
                    self.on_vehicle_node(id, &data);
                }
                if player_health && data.len() >= 3 {
                    self.on_health_node(id, data[2] != 0);
                }
                self.to_seers(net, Item::Node { net, node, version, data });
            }
            Item::Event { net, t, event, data } => {
                if self.entities.get(&net).is_some_and(|e| e.owner == id) {
                    if event == EVENT_SHOOT && net == id {
                        let taken = self.shot_passes(id, &data);
                        let seers: Vec<u16> =
                            if taken { self.seers_of(net) } else { Vec::new() };
                        self.sync.shot(id, taken, seers.into_iter());
                        if !taken {
                            return;
                        }
                    }
                    if event == vimp_proto::EVENT_EXPLOSION {
                        let from = self.player_pos(id);
                        let now = self.now;
                        let fair = self.players.get_mut(&id).is_some_and(|p| p.explosions.take(now, world::EXPLOSION_RATE, world::EXPLOSION_BURST));
                        let Some((at, _, _)) = vimp_proto::read_explosion(&data) else { return };
                        if net != id || !fair || !self.explosions.take(now, at, from) {
                            return;
                        }
                    }
                    if event == vimp_proto::EVENT_PROJECTILE {
                        let now = self.now;
                        let fair = self.players.get_mut(&id).is_some_and(|p| p.explosions.take(now, world::EXPLOSION_RATE, world::EXPLOSION_BURST));
                        if net != id || !fair || vimp_proto::read_projectile(&data).is_none() {
                            return;
                        }
                    }
                    self.to_seers(net, Item::Event { net, t, event, data });
                }
            }
            Item::Claim { local, kind } => {
                // People (HELLO_NPCS) count apart from vehicles; shared traffic/parked cars expand the vehicle quota.
                let npc = kind == ENTITY_PED;
                let claimed = self.entities.values().filter(|e| e.owner == id && e.kind != ENTITY_PLAYER && (e.kind == ENTITY_PED) == npc).count();
                let extra_veh = if !npc && self.players.get(&id).is_some_and(|p| p.traffic) {
                    (if self.cfg.traffic_sync { self.cfg.traffic_max.min(traffic::MAX_TRAFFIC_CLAIMS) } else { 0 })
                        + (if self.cfg.parked_sync { self.cfg.parked_max.min(traffic::MAX_TRAFFIC_CLAIMS) } else { 0 })
                } else {
                    0
                };
                let limit = if npc { self.cfg.npc_max.min(MAX_NPC_CLAIMS) } else { MAX_CLAIMS + extra_veh };
                if kind == ENTITY_PLAYER || claimed >= limit {
                    return;
                }
                if npc && !self.players.get(&id).is_some_and(|p| p.npcs) {
                    return;
                }
                let net = self.free_id();
                let bucket = self.players.get(&id).map(|p| p.bucket).unwrap_or(entities::DEFAULT_BUCKET);
                let mut ent = Entity::new(id, kind, BTreeMap::new());
                ent.bucket = bucket;
                self.entities.insert(net, ent);
                self.players.get_mut(&id).unwrap().tx.push(Item::Entity { net, owner: id, kind, local });
                self.script_in.push(ScriptIn::EntityCreated { net, owner: id, kind });
            }
            Item::Gone { net } => {
                if net != id && self.entities.get(&net).is_some_and(|e| e.owner == id) {
                    self.remove_entity(net);
                }
            }
            Item::Blob { kind, more, data } => {
                let Some(p) = self.players.get_mut(&id) else { return };
                let Some((kind, body)) = p.asm.push(kind, more, &data) else { return };
                match kind {
                    blob::KIND_HELLO_SCRIPTS if !p.scripts => {
                        p.scripts = true;
                        // The caller sends the replicated convars and state, then the resources
                        // (send_resources): scripts start with them in place.
                        self.script_in.push(ScriptIn::ScriptsReady { id });
                    }
                    blob::KIND_HELLO_CACHE if !p.scripts => p.cache = true,
                    blob::KIND_HELLO_JS if !p.scripts => p.js = true,
                    blob::KIND_HELLO_CS if !p.scripts => p.cs = true,
                    blob::KIND_FILE_WANT => {
                        // Only a file it was offered, once: a client cannot have the server send it the same
                        // files over and over.
                        let Some((r, path, sha)) = blob::read_file_want(&body) else { return };
                        if !p.offered.remove(&sha) {
                            return;
                        }
                        let found = self.client_resources.iter().filter(|c| c.name == r).find_map(|c| {
                            c.files
                                .iter()
                                .zip(&c.cached)
                                .find(|((_, fp, _), (h, _))| *fp == path && *h == sha)
                                .map(|(f, _)| f.2.clone())
                        });
                        if let Some(bytes) = found {
                            push_blob(&mut p.tx, blob::KIND_FILE, &blob::file(&r, &path, &bytes));
                        }
                    }
                    blob::KIND_EVENT => {
                        if let Some((name, args)) = blob::read_event(&body) {
                            let verdict = self.limits.event(id, &name, args.len(), self.now);
                            self.net_event(id, name, args, verdict);
                        }
                    }
                    blob::KIND_HELLO_LATENT if !p.latent => {
                        p.latent = true;
                        self.blob_to(id, blob::KIND_HELLO_LATENT, &[]);
                    }
                    blob::KIND_LATENT => {
                        if let Some((name, args)) = p.latent_in.push(&body).and_then(|b| blob::read_event(&b)) {
                            let verdict = self.limits.latent_event(id, self.now);
                            self.net_event(id, name, args, verdict);
                        }
                    }
                    blob::KIND_HELLO_CHAT if !p.chat => {
                        p.chat = true;
                        let hi = format!("Welcome to {}. Enter to chat.", self.cfg.name);
                        self.chat_to(id, 0, "", &hi);
                    }
                    blob::KIND_CHAT => self.on_chat(id, &body),
                    blob::KIND_RESMON_ASK => self.script_in.push(ScriptIn::Resmon { from: id }),
                    blob::KIND_HELLO_PLAYERS if !p.roster => {
                        p.roster = true;
                        let body = self.roster();
                        self.blob_to(id, blob::KIND_PLAYERS, &body);
                    }
                    blob::KIND_HELLO_GLOBAL_BLIPS if self.cfg.global_blips && !p.global_blips => {
                        p.global_blips = true;
                        self.blob_to(id, blob::KIND_HELLO_GLOBAL_BLIPS, &[]);
                    }
                    blob::KIND_HELLO_VEHICLES if !p.vehicles => {
                        p.vehicles = true;
                        self.blob_to(id, blob::KIND_HELLO_VEHICLES, &[blob::VEHICLES_PARK]);
                        // What it sees now, as it is (it learns of the others as they come into range).
                        let seen: Vec<u16> = self.players[&id].sees.iter().copied().collect();
                        for net in seen {
                            self.vehicle_state_to(id, net);
                        }
                    }
                    blob::KIND_PARK if p.vehicles => {
                        if let Some(net) = blob::read_park(&body) {
                            self.on_park(id, net);
                        }
                    }
                    blob::KIND_HELLO_WORLD if !p.world && self.cfg.world => {
                        p.world = true;
                        let body = blob::world(&self.clock.message(self.now));
                        self.blob_to(id, blob::KIND_WORLD, &body);
                    }
                    blob::KIND_HELLO_NET => {
                        if let Some((want, _)) = blob::read_hello_net(&body) {
                            let agreed = want & self.server_net_caps();
                            let tok = if (agreed & blob::NET_TOKEN) != 0 {
                                self.next_session_token()
                            } else {
                                0
                            };
                            if let Some(p) = self.players.get_mut(&id) {
                                p.net_caps = agreed;
                                p.session_token = tok;
                            }
                            self.blob_to(id, blob::KIND_HELLO_NET, &blob::hello_net(agreed, tok));
                        }
                    }
                    blob::KIND_HELLO_INTEGRITY if !p.integrity_hello => {
                        p.integrity_hello = true;
                        p.integrity_layer = blob::read_hello_integrity(&body) & blob::INTEGRITY_LAYER != 0;
                        self.blob_to(id, blob::KIND_HELLO_INTEGRITY, &[]);
                    }
                    blob::KIND_INTEGRITY if p.integrity_hello => match blob::read_integrity(&body) {
                        Some(files) => {
                            if p.integrity_report.as_ref() != Some(&files) {
                                p.integrity_report = Some(files);
                                p.integrity_judged = false;
                                self.integrity_judge(id);
                            }
                        }
                        None => {
                            let name = p.name.clone();
                            self.integrity_refuse(id, &name, &["its file report cannot be read".to_string()]);
                        }
                    },
                    blob::KIND_HELLO_OBJECTS if !p.objects && self.cfg.object_sync => {
                        p.objects = true;
                        self.blob_to(id, blob::KIND_HELLO_OBJECTS, &[]);
                        let all: Vec<_> = self.world_objects.all().copied().collect();
                        for rec in all {
                            self.blob_to(id, blob::KIND_OBJ_STATE, &blob::obj_state(rec.model, rec.pos, rec.state, rec.frag_idx, rec.flags));
                        }
                    }
                    blob::KIND_OBJ_STATE if p.objects && self.cfg.object_sync => {
                        if let Some((model, pos, state, frag_idx, flags)) = blob::read_obj_state(&body) {
                            let at = self.player_pos(id);
                            if let Some(rec) = self.world_objects.report(id, at, model, pos, state, frag_idx, flags, self.now) {
                                let wire = blob::obj_state(rec.model, rec.pos, rec.state, rec.frag_idx, rec.flags);
                                let to: Vec<u16> = self.players.iter().filter(|(&i, pl)| i != id && pl.objects).map(|(&i, _)| i).collect();
                                for i in to {
                                    self.blob_to(i, blob::KIND_OBJ_STATE, &wire);
                                }
                            }
                        }
                    }
                    blob::KIND_SEAT_REQUEST if p.vehicles => {
                        if let Some((net, seat, mode)) = blob::read_seat_request_mode(&body) {
                            if mode == blob::SEAT_REQUEST_JACK {
                                self.on_jack_request(id, net, seat);
                            } else {
                                self.on_seat_request(id, net, seat, mode != blob::SEAT_REQUEST_LEAVE);
                            }
                        }
                    }
                    blob::KIND_HELLO_COMBAT if !p.combat => {
                        p.combat = true;
                        let rule = self.pvp.rule.byte();
                        self.blob_to(id, blob::KIND_HELLO_COMBAT, &[rule]);
                    }
                    blob::KIND_HIT if p.combat => {
                        if let Some((target, damage, weapon)) = blob::read_hit(&body) {
                            self.on_hit(id, target, damage, weapon);
                        }
                    }
                    blob::KIND_HELLO_LOGS if p.log_file.is_none() && self.cfg.client_logs => {
                        let (y, mo, d, h, mi, s) = utc(self.unix_at_zero + self.now / 1000);
                        let file = format!("{y:04}-{mo:02}-{d:02}/{h:02}-{mi:02}-{s:02}-{}-id{id}.log", file_safe(&p.name));
                        let head = format!(
                            "# VI:MP client log of {} (id {id}{}), server \"{}\" v{}, from {y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} UTC\n",
                            p.name,
                            p.license.as_ref().map(|l| format!(", license:{l}")).unwrap_or_default(),
                            self.cfg.name,
                            env!("CARGO_PKG_VERSION"),
                        );
                        p.log_file = Some(file.clone());
                        let name = p.name.clone();
                        self.client_log_out.push((file.clone(), head.into_bytes()));
                        self.blob_to(id, blob::KIND_HELLO_LOGS, &[]);
                        self.log.push(format!("client log: {name} (id {id}) sends its log to {file}"));
                        self.chat_to(id, 0, "", "This server keeps your game's log (vimp.log) to fix problems. log_upload=0 in vimp.ini stops it.");
                    }
                    blob::KIND_HELLO_NPCS if !p.npcs && self.cfg.npc_sync => {
                        p.npcs = true;
                        let name = p.name.clone();
                        let max = self.cfg.npc_max.min(MAX_NPC_CLAIMS) as u8;
                        let mut flags = if self.cfg.npc_damage { blob::NPCS_DAMAGE } else { 0 };
                        if self.cfg.npc_handover {
                            flags |= blob::NPCS_HANDOVER;
                        }
                        self.blob_to(id, blob::KIND_HELLO_NPCS, &[max, flags]);
                        self.log.push(format!("npcs: {name} (id {id}) shares the people near it (up to {max})"));
                    }
                    blob::KIND_NPC_RELEASE if p.npcs && self.cfg.npc_handover => {
                        if let Some(net) = blob::read_npc_release(&body) {
                            self.on_npc_release(id, net);
                        }
                    }
                    blob::KIND_HELLO_TRAFFIC if !p.traffic && (self.cfg.traffic_sync || self.cfg.parked_sync) => {
                        p.traffic = true;
                        let max_t = if self.cfg.traffic_sync { self.cfg.traffic_max.min(traffic::MAX_TRAFFIC_CLAIMS) as u8 } else { 0 };
                        let max_p = if self.cfg.parked_sync { self.cfg.parked_max.min(traffic::MAX_TRAFFIC_CLAIMS) as u8 } else { 0 };
                        let mut flags = 0u8;
                        if self.cfg.traffic_handover {
                            flags |= blob::TRAFFIC_HANDOVER;
                        }
                        if self.cfg.parked_sync {
                            flags |= blob::TRAFFIC_PARKED;
                        }
                        self.blob_to(id, blob::KIND_HELLO_TRAFFIC, &blob::hello_traffic(max_t, max_p, flags));
                    }
                    blob::KIND_TRAFFIC_RELEASE if p.traffic && self.cfg.traffic_handover => {
                        if let Some(net) = blob::read_npc_release(&body) {
                            if let Some(e) = self.entities.get(&net) {
                                if e.kind == ENTITY_VEHICLE && e.owner == id {
                                    let pos = e.pose.map(|p| p.1.pos);
                                    if let Some(to) = pos.and_then(|p| self.nearest_traffic_capable(p, &[id], net)) {
                                        self.traffic.handovers += 1;
                                        self.hand_over(net, to, blob::OWNER_NEAREST);
                                    } else {
                                        self.remove_entity(net);
                                    }
                                }
                            }
                        }
                    }
                    blob::KIND_HELLO_CRIME if !p.crime && self.cfg.crime_sync => {
                        p.crime = true;
                        self.blob_to(id, blob::KIND_HELLO_CRIME, &[]);
                        let all: Vec<_> = self.crime.all().copied().collect();
                        for rec in all {
                            self.blob_to(
                                id,
                                blob::KIND_CRIME_EVENT,
                                &blob::crime_event(rec.kind, rec.loc_hash, rec.pos, rec.state, rec.actor_net),
                            );
                        }
                    }
                    blob::KIND_CRIME_EVENT if p.crime && self.cfg.crime_sync => {
                        if let Some((ckind, loc, pos, state, _)) = blob::read_crime_event(&body) {
                            if let Some(rec) = self.crime.on_event(ckind, loc, pos, state, id, self.now) {
                                let wire = blob::crime_event(rec.kind, rec.loc_hash, rec.pos, rec.state, rec.actor_net);
                                let to: Vec<u16> = self.players.iter().filter(|(&i, pl)| i != id && pl.crime).map(|(&i, _)| i).collect();
                                for i in to {
                                    self.blob_to(i, blob::KIND_CRIME_EVENT, &wire);
                                }
                            }
                        }
                    }
                    blob::KIND_NPC_HIT if p.npcs => {
                        if let Some((npc, damage, weapon)) = blob::read_hit(&body) {
                            self.on_npc_hit(id, npc, damage, weapon);
                        }
                    }
                    blob::KIND_LOG => {
                        let Some(file) = p.log_file.clone() else { return };
                        let second = self.now / 1000;
                        if p.log_window.0 != second {
                            p.log_window = (second, 0);
                        }
                        if p.log_window.1 + body.len() > CLIENT_LOG_RATE {
                            p.log_dropped += body.len();
                            return;
                        }
                        p.log_window.1 += body.len();
                        let mut text = Vec::with_capacity(body.len() + 64);
                        if p.log_dropped > 0 {
                            text.extend_from_slice(format!("# server: {} bytes of this log dropped (over {} a second)\n", p.log_dropped, CLIENT_LOG_RATE).as_bytes());
                            p.log_dropped = 0;
                        }
                        // Text only: control characters other than tab, newline and carriage return become '?' (a
                        // Windows game's log ends its lines \r\n: each line ended in '?' before).
                        text.extend(body.iter().map(|&b| if b < 0x20 && b != b'\n' && b != b'\t' && b != b'\r' { b'?' } else { b }));
                        self.client_log_out.push((file, text));
                    }
                    blob::KIND_HELLO_DROPS if !p.drops && self.cfg.weapon_drops => {
                        p.drops = true;
                        self.blob_to(id, blob::KIND_HELLO_DROPS, &[]);
                        // What lies on the ground now: a player who joins late sees it too.
                        for d in self.drops.all() {
                            self.blob_to(id, blob::KIND_DROPPED, &blob::dropped(&d));
                        }
                    }
                    blob::KIND_DROP if p.drops => {
                        if let Some((weapon, ammo, pos)) = blob::read_drop(&body) {
                            self.on_drop(id, weapon, ammo, pos);
                        }
                    }
                    blob::KIND_PICKUP if p.drops => {
                        if let Some(drop_id) = blob::read_pickup(&body) {
                            self.on_pickup(id, drop_id);
                        }
                    }
                    blob::KIND_SYNC_REPORT => {
                        if let Some(r) = blob::read_sync_report(&body) {
                            self.on_sync_report(id, &r);
                        }
                    }
                    blob::KIND_STATE => {
                        if let Some((bag, key, value)) = blob::read_state(&body) {
                            // Only its own bag, a key and a value of a sane size, and not faster than STATE_RATE: each
                            // write goes on to every client.
                            let fair = p.state_writes.take(self.now, STATE_RATE, STATE_BURST);
                            if bag != format!("player:{id}") || key.len() > STATE_MAX_KEY {
                                // Not its own: nothing (the scripts would ignore it too).
                            } else if value.len() > STATE_MAX_VALUE {
                                let who = self.who(id);
                                self.log.push(format!("state: {who} wrote {} bytes to {key}: the most is {STATE_MAX_VALUE}, dropped", value.len()));
                            } else if fair {
                                self.script_in.push(ScriptIn::State { from: id, bag, key, value });
                            }
                        }
                    }
                    _ => {}
                }
            }
            Item::Entity { .. } => {}
        }
    }

    /// The key a player's PvP state is kept by: its license when its HELLO had one, else its name.
    fn pvp_key(&self, id: u16) -> String {
        match self.players.get(&id) {
            Some(p) => match &p.license {
                Some(l) => format!("license:{l}"),
                None => format!("name:{}", p.name.to_ascii_lowercase()),
            },
            None => String::new(),
        }
    }

    /// Every player who takes part in weapon drops (HELLO_DROPS).
    fn drop_players(&self) -> Vec<u16> {
        self.players.iter().filter(|(_, p)| p.drops).map(|(k, _)| *k).collect()
    }

    /// Player `id` dropped a weapon: on the ground for everyone, if `drops` lets it.
    fn on_drop(&mut self, id: u16, weapon: u64, ammo: u16, pos: [f32; 3]) {
        let at = self.player_pos(id);
        match self.drops.drop(id, at, weapon, ammo, pos, self.now) {
            drops::Verdict::Dropped { drop, gone } => {
                let name = self.players.get(&id).map(|p| p.name.clone()).unwrap_or_default();
                self.log.push(format!(
                    "drops: {name} (id {id}) dropped weapon 0x{weapon:X} ({ammo} rounds) at {:.1} {:.1} {:.1}: #{}",
                    pos[0], pos[1], pos[2], drop.id
                ));
                for to in self.drop_players() {
                    for g in &gone {
                        self.blob_to(to, blob::KIND_PICKED, &blob::picked(*g, 0));
                    }
                    self.blob_to(to, blob::KIND_DROPPED, &blob::dropped(&drop));
                }
                for g in &gone {
                    self.script_in.push(ScriptIn::WeaponDropGone { drop: *g, by: 0 });
                }
                self.script_in.push(ScriptIn::WeaponDropped { drop: drop.id, by: id, weapon, ammo, pos });
            }
            drops::Verdict::Refused(why) => self.log.push(format!("drops: a drop by id {id} refused: {why}")),
            drops::Verdict::Picked { .. } => {}
        }
    }

    /// Player `id` asks for weapon `drop_id`: the first near enough gets it, and everyone is told it is gone.
    fn on_pickup(&mut self, id: u16, drop_id: u32) {
        let at = self.player_pos(id);
        match self.drops.pickup(id, at, drop_id, self.now) {
            drops::Verdict::Picked { drop } => {
                let name = self.players.get(&id).map(|p| p.name.clone()).unwrap_or_default();
                self.log.push(format!("drops: {name} (id {id}) picked up #{drop_id} (weapon 0x{:X})", drop.weapon));
                for to in self.drop_players() {
                    self.blob_to(to, blob::KIND_PICKED, &blob::picked(drop_id, id));
                }
                self.script_in.push(ScriptIn::WeaponDropGone { drop: drop_id, by: id });
            }
            drops::Verdict::Refused(why) => {
                self.log.push(format!("drops: id {id} may not pick up #{drop_id}: {why}"));
                // It may have missed that the weapon went: tell it alone (by 0: gone, not yours).
                if self.drops.all().iter().all(|d| d.id != drop_id) {
                    self.blob_to(id, blob::KIND_PICKED, &blob::picked(drop_id, 0));
                }
            }
            drops::Verdict::Dropped { .. } => {}
        }
    }

    /// Weapons that lay too long go; a line when drops were counted since the last one, at most once a minute.
    fn drops_step(&mut self, now: u64) {
        let old = self.drops.expire(now);
        for g in &old {
            self.script_in.push(ScriptIn::WeaponDropGone { drop: *g, by: 0 });
        }
        if !old.is_empty() {
            for to in self.drop_players() {
                for g in &old {
                    self.blob_to(to, blob::KIND_PICKED, &blob::picked(*g, 0));
                }
            }
        }
        if now.saturating_sub(self.drops_log_at) < 60_000 || self.drops_logged == self.drops.stats {
            return;
        }
        self.drops_log_at = now;
        self.drops_logged = self.drops.stats;
        let s = self.drops.stats;
        self.log.push(format!(
            "drops: {} dropped, {} picked up, {} gone by time, {} refused; {} on the ground",
            s.dropped,
            s.picked,
            s.expired,
            s.refused,
            self.drops.len()
        ));
    }

    /// A client's report of what it sent and drew: compared with what was relayed, the differences to the console.
    fn on_sync_report(&mut self, id: u16, r: &blob::SyncReport) {
        // At most one entry per player there is: a longer report is not a client's.
        if r.entries.len() > self.players.len() + 8 {
            return;
        }
        let names: HashMap<u16, String> = self.players.iter().map(|(k, p)| (*k, format!("{} (id {k})", p.name))).collect();
        let held: HashMap<u16, sync::Held> = self
            .players
            .keys()
            .map(|k| {
                let h = self.entities.get(k).and_then(|e| e.nodes.get(&NODE_WEAPON)).and_then(|(_, d)| sync::read_weapon_node(d));
                (*k, h.unwrap_or_default())
            })
            .collect();
        let name = |k: u16| names.get(&k).cloned().unwrap_or_else(|| format!("id {k}"));
        let lines = self.sync.report(id, r, &name, &|k| held.get(&k).copied());
        self.log.extend(lines);
    }

    /// The audit's summary, when it has one.
    fn sync_log(&mut self, now: u64) {
        let names: HashMap<u16, String> = self.players.iter().map(|(k, p)| (*k, p.name.clone())).collect();
        let lines = self.sync.summary(now, &|k| names.get(&k).cloned().unwrap_or_else(|| format!("id {k}")));
        self.log.extend(lines);
    }

    /// A player's own SHOOT: within the caps of `combat` (rate, a finite target near the shooter).
    fn shot_passes(&mut self, id: u16, data: &[u8]) -> bool {
        let from = self.player_pos(id);
        let now = self.now;
        let ok = read_shot(data).is_some_and(|t| combat::shot_ok(t, from))
            && self.players.get_mut(&id).is_some_and(|p| p.shots.take(now, combat::SHOT_RATE, combat::SHOT_BURST));
        if ok {
            self.combat.shots_relayed += 1;
        } else {
            self.combat.shots_dropped += 1;
        }
        ok
    }

    /// A HIT from player `id`: the caps of `combat`, then the PvP rule; then to the scripts' weaponDamageEvent
    /// (when scripts run) or straight to its victim.
    fn on_hit(&mut self, id: u16, target: u16, damage: u16, weapon: u64) {
        let now = self.now;
        let ok = target != id
            && damage > 0
            && self.players.get(&target).is_some_and(|p| p.combat)
            && combat::hit_in_range(self.player_pos(id), self.player_pos(target))
            && self.players.get_mut(&id).is_some_and(|p| p.hits.take(now, combat::HIT_RATE, combat::HIT_BURST));
        if !ok {
            self.combat.hits_dropped += 1;
            return;
        }
        let (a, b) = (self.pvp_key(id), self.pvp_key(target));
        if self.pvp.may_damage(&a, &b, now).is_err() {
            self.combat.hits_dropped += 1;
            return;
        }
        if damage > combat::DAMAGE_CAP {
            self.combat.damage_capped += 1;
        }
        let damage = damage.min(combat::DAMAGE_CAP);
        if self.script_damage {
            self.script_in.push(ScriptIn::WeaponDamage { from: id, target, damage, weapon });
        } else {
            self.deliver_hurt(id, target, damage, weapon);
        }
    }

    /// A hit on the copy of a shared person (KIND_NPC_HIT): to the person's owner as KIND_NPC_HURT, if the hitter sees
    /// the person, is near it and not hitting faster than a player may (the same bucket as player hits).
    fn on_npc_hit(&mut self, id: u16, npc: u16, damage: u16, weapon: u64) {
        let now = self.now;
        let target = self.entities.get(&npc).filter(|e| e.kind == ENTITY_PED).map(|e| (e.owner, e.pose.map(|(_, p)| p.pos)));
        let ok = self.cfg.npc_damage
            && damage > 0
            && target.is_some_and(|(owner, _)| owner != id && self.players.get(&owner).is_some_and(|p| p.npcs))
            && self.players.get(&id).is_some_and(|p| p.sees.contains(&npc))
            && combat::hit_in_range(self.player_pos(id), target.and_then(|t| t.1))
            && self.players.get_mut(&id).is_some_and(|p| p.hits.take(now, combat::HIT_RATE, combat::HIT_BURST));
        let Some((owner, _)) = target.filter(|_| ok) else {
            self.combat.npc_hits_dropped += 1;
            return;
        };
        if damage > combat::DAMAGE_CAP {
            self.combat.damage_capped += 1;
        }
        self.combat.npc_hits_delivered += 1;
        self.blob_to(owner, blob::KIND_NPC_HURT, &blob::npc_hurt(npc, id, damage.min(combat::DAMAGE_CAP), weapon));
    }

    /// A hit the scripts let through (or any, with no scripts): to its victim, as KIND_HURT. The shooter may not
    /// go passive for a while (`pvp`).
    pub fn deliver_hurt(&mut self, from: u16, target: u16, damage: u16, weapon: u64) {
        if !self.players.contains_key(&from) || !self.players.get(&target).is_some_and(|p| p.combat) {
            self.combat.hits_dropped += 1;
            return;
        }
        let key = self.pvp_key(from);
        self.pvp.hurt_someone(&key, self.now);
        self.combat.hits_delivered += 1;
        let now = self.now;
        if let Some(p) = self.players.get_mut(&target) {
            p.last_hurt = Some((from, now, weapon));
        }
        self.blob_to(target, blob::KIND_HURT, &blob::hurt(from, damage.min(combat::DAMAGE_CAP), weapon));
    }

    /// A player's HEALTH node: when it says they died, the scripts' playerDied and the console's line.
    fn on_health_node(&mut self, id: u16, dead: bool) {
        let now = self.now;
        let Some(p) = self.players.get_mut(&id) else { return };
        let was = std::mem::replace(&mut p.dead, dead);
        if !dead {
            if was {
                p.last_hurt = None;  // alive again: an old hit kills no one
                self.script_in.push(ScriptIn::Life { id, dead: false, killer: None, weapon: 0 });
            }
            return;
        }
        if was {
            return;
        }
        let victim = p.name.clone();
        let by = p.last_hurt.take().filter(|&(k, at, _)| k != id && now.saturating_sub(at) <= KILL_CREDIT_MS);
        self.script_in.push(ScriptIn::Life { id, dead: true, killer: by.map(|(k, _, _)| k), weapon: by.map_or(0, |(_, _, w)| w) });
        let line = match by.and_then(|(k, _, w)| self.players.get(&k).map(|kp| (kp.name.clone(), w))) {
            Some((killer, 0)) => format!("{killer} ran over {victim}"),
            Some((killer, _)) => format!("{killer} killed {victim}"),
            None => format!("{victim} died"),
        };
        // The chat line is the chat resource's (playerDied).
        self.log.push(format!("death: {line}"));
    }

    /// A hit a weaponDamageEvent handler cancelled.
    pub fn hurt_canceled(&mut self) {
        self.combat.hits_canceled += 1;
    }

    /// A console line when shots or hits were counted since the last one, at most once a minute.
    fn combat_log(&mut self, now: u64) {
        if now.saturating_sub(self.combat_log_at) < 60_000 || self.combat_logged == (self.combat, self.pvp.stats) {
            return;
        }
        self.combat_log_at = now;
        self.combat_logged = (self.combat, self.pvp.stats);
        let (c, p) = (self.combat, self.pvp.stats);
        self.log.push(format!(
            "combat: shots relayed {} dropped {}; hits delivered {} dropped {} cancelled {} capped {}; on people {} dropped {} (pvp {}: refused off {}, passive {}, same team {})",
            c.shots_relayed, c.shots_dropped, c.hits_delivered, c.hits_dropped, c.hits_canceled, c.damage_capped,
            c.npc_hits_delivered, c.npc_hits_dropped,
            self.pvp.rule.name(), p.refused_rule_off, p.refused_passive, p.refused_same_team
        ));
    }

    /// An event a client sent, as its rate limiters judged it.
    fn net_event(&mut self, from: u16, name: String, args: Vec<u8>, verdict: ratelimit::Verdict) {
        match verdict {
            ratelimit::Verdict::Take => self.script_in.push(ScriptIn::Event { from, name, args }),
            ratelimit::Verdict::Ignore => {}
            ratelimit::Verdict::Drop(why) => {
                self.put_out(from, "kicked from the server", &why, &why);
            }
        }
    }

    /// A chat line from player id: cleaned, rate limited, then to every player that shows chat (the
    /// sender too: that is how it sees its line went through).
    fn on_chat(&mut self, id: u16, body: &[u8]) {
        let Some(line) = blob::clean_chat(body) else { return };
        let now = self.now;
        let Some(p) = self.players.get_mut(&id) else { return };
        while p.said.front().is_some_and(|&t| now.saturating_sub(t) >= CHAT_WINDOW_MS) {
            p.said.pop_front();
        }
        if p.said.len() >= CHAT_BURST {
            self.chat_to(id, 0, "", "Slow down: wait a moment before the next line.");
            return;
        }
        p.said.push_back(now);
        let name = p.name.clone();
        self.log.push(format!("chat: {name}: {line}"));
        // "/kick 3", "/ban ..", "/players": a command of the server's or of a resource, not a line
        // for the others.
        let word = line.strip_prefix('/').and_then(|l| l.split_whitespace().next()).map(str::to_ascii_lowercase);
        if word.is_some_and(|w| admin::COMMANDS.contains(&w.as_str()) || self.script_commands.contains(&w)) {
            self.script_in.push(ScriptIn::Command { from: id, line });
            return;
        }
        if !self.features.chat {
            return;  // no chat resource: only commands get through (the client's console sends them)
        }
        if self.reject_muted_chat(id) {
            return;
        }
        if self.script_chat {
            self.script_in.push(ScriptIn::Chat { from: id, name, line });
        } else {
            self.deliver_chat(id, &name, &line);
        }
    }

    /// A player's chat line to every player that shows chat (the sender too). The caller ran the scripts'
    /// chatMessage first when scripts run (ScriptIn::Chat).
    pub fn deliver_chat(&mut self, id: u16, name: &str, line: &str) {
        if !self.features.chat || self.reject_muted_chat(id) {
            return;
        }
        let body = blob::chat(id, name, line);
        let to: Vec<u16> = self.players.iter().filter(|(_, p)| p.chat).map(|(&i, _)| i).collect();
        for i in to {
            self.blob_to(i, blob::KIND_CHAT, &body);
        }
    }

    /// The optional parts the started resources turn on (features.rs). True if that changed.
    pub fn set_features(&mut self, f: features::Features) -> bool {
        std::mem::replace(&mut self.features, f) != f
    }

    pub fn features(&self) -> features::Features {
        self.features
    }

    /// `/passive`, `/pvp` or `/team N` from player `id` (the pvp resource's commands, VimpPvpCommand): the answer
    /// goes to their chat, and a line to the others when their state changed.
    pub fn pvp_command(&mut self, id: u16, line: &str) {
        let Some(name) = self.players.get(&id).map(|p| p.name.clone()) else { return };
        let key = self.pvp_key(id);
        let now = self.now;
        let line = if line.starts_with('/') { line.to_string() } else { format!("/{line}") };
        let Some(r) = self.pvp.command(&key, &name, &line, now) else { return };
        self.log.push(format!("pvp: {name}: {line} -> {}", r.to_sender));
        self.chat_to(id, 0, "", &r.to_sender);
        if let Some(o) = r.to_others {
            let to: Vec<u16> = self.players.iter().filter(|(&i, p)| i != id && p.chat).map(|(&i, _)| i).collect();
            for i in to {
                self.chat_to(i, 0, "", &o);
            }
        }
    }

    /// The chat commands this server answers, for info.json ("vimpChat"): the
    /// admin ones and the resources' (RegisterCommand). A client sends these to the server and runs its own others.
    pub fn chat_commands(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        out.extend(admin::COMMANDS.iter().map(|c| c.to_string()));
        let mut scripts: Vec<String> = self.script_commands.iter().filter(|c| !out.contains(c)).cloned().collect();
        scripts.sort();
        out.extend(scripts);
        out
    }

    /// The commands the server scripts have registered now.
    pub fn set_script_commands(&mut self, names: impl IntoIterator<Item = String>) {
        self.script_commands.clear();
        self.script_commands.extend(names);
    }

    /// A line from the server itself (joins, leaves, the console) to every player that shows chat.
    pub fn say(&mut self, line: &str) {
        if !self.features.chat {
            return;
        }
        let Some(line) = blob::clean_chat(line.as_bytes()) else { return };
        let body = blob::chat(0, "", &line);
        let to: Vec<u16> = self.players.iter().filter(|(_, p)| p.chat).map(|(&i, _)| i).collect();
        for i in to {
            self.blob_to(i, blob::KIND_CHAT, &body);
        }
    }

    /// Every player in the server, as KIND_PLAYERS carries them: the in-game list shows the far ones too.
    fn roster(&self) -> Vec<u8> {
        blob::players(self.players.iter().map(|(&id, p)| (id, p.shown.as_deref().unwrap_or(p.name.as_str()))))
    }

    /// Someone joined or left: the whole list again to every player that lists them (HELLO_PLAYERS). A name is
    /// about 20 bytes, so even a full server's list is a few blob pieces, and only on a join or a leave.
    fn roster_news(&mut self) {
        let body = self.roster();
        let to: Vec<u16> = self.players.iter().filter(|(_, p)| p.roster).map(|(&i, _)| i).collect();
        for i in to {
            self.blob_to(i, blob::KIND_PLAYERS, &body);
        }
    }

    fn chat_to(&mut self, id: u16, from: u16, name: &str, line: &str) {
        if self.players.get(&id).is_some_and(|p| p.chat) {
            self.blob_to(id, blob::KIND_CHAT, &blob::chat(from, name, line));
        }
    }

    fn blob_to(&mut self, id: u16, kind: u8, body: &[u8]) {
        if let Some(p) = self.players.get_mut(&id) {
            for it in blob::split(kind, body) {
                p.tx.push(it);
            }
        }
    }

    fn remove_entity(&mut self, net: u16) {
        if self.entities.remove(&net).is_some() {
            self.script_in.push(ScriptIn::EntityRemoved { net });
        }
        self.traffic.remove(net);
        for p in self.players.values_mut() {
            if p.sees.remove(&net) {
                p.tx.push(Item::Gone { net });
            }
        }
    }

    pub fn drop_player(&mut self, id: u16, why: &str) {
        let key = self.pvp_key(id);
        let Some(p) = self.players.remove(&id) else { return };
        self.pvp.leave(&key, self.now);
        self.by_addr.remove(&p.addr);
        self.limits.forget(id);
        self.flood.forget(id);
        self.sync.forget(id);
        self.drops.forget(id);
        self.world_objects.forget(id);
        self.rate_next.retain(|&(to, net), _| to != id && net != id);
        self.log.push(format!("leave: {} (id {id}): {why}", p.name));
        self.roster_news();
        self.script_in.push(ScriptIn::Dropped { id, reason: why.to_string() });
        // Its seats go free.
        let mut freed = Vec::new();
        for (&net, e) in self.entities.iter_mut() {
            let seats: Vec<i8> = e.seats.iter().filter(|(_, s)| s.0 == id).map(|(&s, _)| s).collect();
            for s in seats {
                e.seats.remove(&s);
                freed.push((net, s));
            }
        }
        for (net, s) in freed {
            self.seat_news(net, s, 0);
        }
        // Its vehicles go to the nearest player who can take them, else the server keeps them where they are,
        // as long as someone could take them later (with only older clients in, they go, as they always did).
        let anyone = self.players.values().any(|p| p.vehicles);
        let owned: Vec<u16> = self.entities.iter().filter(|(_, e)| e.owner == id).map(|(&n, _)| n).collect();
        for net in owned {
            let e = &self.entities[&net];
            match e.pose {
                Some((_, pose)) if e.kind == ENTITY_VEHICLE && anyone => {
                    let to = self.nearest_capable(pose.pos, &[], net).unwrap_or(0);
                    self.hand_over(net, to, blob::OWNER_LEFT);
                }
                Some((_, pose)) if e.kind == ENTITY_PED && self.cfg.npc_handover => {
                    if let Some(to) = self.nearest_npc_capable(pose.pos, &[id], net) {
                        self.hand_over_npc(net, to, blob::OWNER_LEFT);
                    } else {
                        self.remove_entity(net);
                    }
                }
                _ => self.remove_entity(net),
            }
        }
    }

    // ---- vehicles: who drives them, who sits where ----------------------------------------------------------

    fn capable(&self, id: u16) -> bool {
        self.players.get(&id).is_some_and(|p| p.vehicles)
    }

    /// The vehicle's owner (0: the server) and its epoch, for the tests and the console.
    pub fn vehicle_owner(&self, net: u16) -> Option<(u16, u16)> {
        self.entities.get(&net).filter(|e| e.kind == ENTITY_VEHICLE).map(|e| (e.owner, e.epoch))
    }

    /// Who sits in a vehicle's seat (asked for or said by their VEHICLE node).
    pub fn seat_holder(&self, net: u16, seat: i8) -> Option<u16> {
        self.entities.get(&net).and_then(|e| e.seats.get(&seat)).map(|s| s.0)
    }

    /// The routing bucket of entity `net` (the default one if it is unknown).
    fn bucket_of(&self, net: u16) -> i32 {
        self.entities.get(&net).map_or(entities::DEFAULT_BUCKET, |e| e.bucket)
    }

    /// The nearest player within OWNER_REACH of `pos` who takes vehicles and is in entity `net`'s routing bucket,
    /// but those in `skip`.
    fn nearest_capable(&self, pos: [f32; 3], skip: &[u16], net: u16) -> Option<u16> {
        let bucket = self.bucket_of(net);
        let mut best: Option<(f32, u16)> = None;
        for (&id, p) in &self.players {
            if !p.vehicles || p.bucket != bucket || skip.contains(&id) {
                continue;
            }
            let Some(at) = self.player_pos(id) else { continue };
            let d = (at[0] - pos[0]).powi(2) + (at[1] - pos[1]).powi(2) + (at[2] - pos[2]).powi(2);
            if d <= OWNER_REACH * OWNER_REACH && best.is_none_or(|b| d < b.0) {
                best = Some((d, id));
            }
        }
        best.map(|b| b.1)
    }

    /// S16: Nearest player within OWNER_REACH who announced both HELLO_VEHICLES and HELLO_TRAFFIC (excluding `skip`).
    fn nearest_traffic_capable(&self, pos: [f32; 3], skip: &[u16], net: u16) -> Option<u16> {
        let bucket = self.bucket_of(net);
        let mut best: Option<(f32, u16)> = None;
        for (&id, p) in &self.players {
            if !p.vehicles || !p.traffic || p.bucket != bucket || skip.contains(&id) {
                continue;
            }
            let Some(at) = self.player_pos(id) else { continue };
            let d = (at[0] - pos[0]).powi(2) + (at[1] - pos[1]).powi(2) + (at[2] - pos[2]).powi(2);
            if d <= OWNER_REACH * OWNER_REACH && best.is_none_or(|b| d < b.0) {
                best = Some((d, id));
            }
        }
        best.map(|(_, id)| id)
    }

    /// S10: Nearest player within OWNER_REACH who announced HELLO_NPCS (excluding `skip`).
    fn nearest_npc_capable(&self, pos: [f32; 3], skip: &[u16], net: u16) -> Option<u16> {
        let bucket = self.bucket_of(net);
        let mut best: Option<(f32, u16)> = None;
        for (&id, p) in &self.players {
            if !p.npcs || p.bucket != bucket || skip.contains(&id) {
                continue;
            }
            let Some(at) = self.player_pos(id) else { continue };
            let d = (at[0] - pos[0]).powi(2) + (at[1] - pos[1]).powi(2) + (at[2] - pos[2]).powi(2);
            if d <= OWNER_REACH * OWNER_REACH && best.is_none_or(|b| d < b.0) {
                best = Some((d, id));
            }
        }
        best.map(|b| b.1)
    }

    /// S10: Hands over an ENTITY_PED to another player via KIND_OWNER, preserving its nodes.
    fn hand_over_npc(&mut self, net: u16, to: u16, reason: u8) {
        let now = self.now;
        let Some(e) = self.entities.get_mut(&net) else { return };
        if e.kind != ENTITY_PED {
            return;
        }
        let from = e.owner;
        e.owner = to;
        e.epoch = e.epoch.wrapping_add(1);
        e.seq_known = false;
        e.handed_at = Some(now);
        let epoch = e.epoch;
        if let Some(p) = self.players.get_mut(&to) {
            p.sees.remove(&net);
        }
        self.log.push(format!("npc {net}: {} -> {} (epoch {epoch}: {})", self.who(from), self.who(to), owner_reason(reason)));
        let body = blob::owner(net, to, epoch, reason);
        let tell: Vec<u16> = self
            .players
            .iter()
            .filter(|(&i, p)| p.npcs && (p.sees.contains(&net) || i == to || i == from))
            .map(|(&i, _)| i)
            .collect();
        for i in tell {
            self.blob_to(i, blob::KIND_OWNER, &body);
        }
    }

    fn on_npc_release(&mut self, id: u16, net: u16) {
        let Some(e) = self.entities.get(&net) else { return };
        if e.kind != ENTITY_PED || e.owner != id {
            return;
        }
        let pos = e.pose.map(|p| p.1.pos);
        if let Some(to) = pos.and_then(|p| self.nearest_npc_capable(p, &[id], net)) {
            self.hand_over_npc(net, to, blob::OWNER_NEAREST);
        } else {
            self.remove_entity(net);
        }
    }

    fn who(&self, id: u16) -> String {
        match self.players.get(&id) {
            _ if id == 0 => "the server".into(),
            Some(p) => format!("{} (id {id})", p.name),
            None => format!("id {id} (gone)"),
        }
    }

    /// Vehicle `net` is `to`'s now (0: the server keeps it, still): its epoch goes up, and every player who
    /// takes vehicles and sees it, its old owner and its new one are told (KIND_OWNER). The new owner stops
    /// being sent its poses; the old one starts to (it comes into its range as anyone else's vehicle).
    fn hand_over(&mut self, net: u16, to: u16, reason: u8) {
        let now = self.now;
        let Some(e) = self.entities.get_mut(&net) else { return };
        let from = e.owner;
        e.owner = to;
        e.epoch = e.epoch.wrapping_add(1);
        e.seq_known = false;
        e.handed_at = (to != 0).then_some(now);
        e.kept_since = (to == 0).then_some(now);
        let epoch = e.epoch;
        if let Some(p) = self.players.get_mut(&to) {
            p.sees.remove(&net);
        }
        let line = format!("vehicle {net}: {} -> {} (epoch {epoch}: {})", self.who(from), self.who(to), owner_reason(reason));
        self.log.push(line);
        let body = blob::owner(net, to, epoch, reason);
        let tell: Vec<u16> = self
            .players
            .iter()
            .filter(|(&i, p)| p.vehicles && (p.sees.contains(&net) || i == to || i == from))
            .map(|(&i, _)| i)
            .collect();
        for i in tell {
            self.blob_to(i, blob::KIND_OWNER, &body);
        }
    }

    /// A vehicle's owner and seats, to one player that takes vehicles (it came into its range).
    fn vehicle_state_to(&mut self, id: u16, net: u16) {
        let Some(e) = self.entities.get(&net) else { return };
        if e.kind != ENTITY_VEHICLE {
            return;
        }
        let mut bodies = vec![(blob::KIND_OWNER, blob::owner(net, e.owner, e.epoch, 0))];
        for (&s, &(p, _, _)) in &e.seats {
            bodies.push((blob::KIND_SEAT, blob::seat(net, s, p, blob::SEAT_OK)));
        }
        for (k, b) in bodies {
            self.blob_to(id, k, &b);
        }
    }

    /// Who sits in a seat now (0: free), to every player that takes vehicles and sees the vehicle or owns it,
    /// and to the one in the seat.
    fn seat_news(&mut self, net: u16, seat: i8, player: u16) {
        let owner = self.entities.get(&net).map_or(0, |e| e.owner);
        let body = blob::seat(net, seat, player, blob::SEAT_OK);
        let tell: Vec<u16> = self
            .players
            .iter()
            .filter(|(&i, p)| p.vehicles && (p.sees.contains(&net) || i == owner || i == player))
            .map(|(&i, _)| i)
            .collect();
        for i in tell {
            self.blob_to(i, blob::KIND_SEAT, &body);
        }
    }

    /// A player's VEHICLE node: the seats it held elsewhere go free, the one it names is its, and a driver who
    /// takes vehicles becomes the owner (an older client keeps its own vehicle).
    fn on_vehicle_node(&mut self, id: u16, data: &[u8]) {
        let Some((mut vnet, seat)) = read_vehicle(data) else { return };
        let now = self.now;
        // Just pulled out of that seat by a jack: its game still names it until its ped is out.
        if let Some(e) = self.entities.get_mut(&vnet) {
            e.jacked.retain(|_, j| now < j.1);
            if e.jacked.get(&seat).is_some_and(|j| j.0 == id) {
                vnet = 0;
            }
        }
        // A seat another player holds (as a seat request would refuse it: taken) is not this player's, and neither
        // is the vehicle: its game may have mistaken that vehicle for one of its own (a parked car of the same model
        // close by), and taking it would hand the car over and wreck it for the one who drives it.
        let held = self.entities.get(&vnet).and_then(|e| e.seats.get(&seat)).and_then(|&(h, since, said)| {
            (h != id && self.players.contains_key(&h) && (said || now.saturating_sub(since) < SEAT_HOLD_MS)).then_some(h)
        });
        if let Some(h) = held {
            let (who, holder) = (self.who(id), self.who(h));
            self.log.push(format!("vehicle {vnet}: {who} says it sits in seat {seat}, held by {holder}: ignored"));
            vnet = 0;
        }
        // A seat of a vehicle that is not its own, not given by a request (which checks the distance), is believed only if the player is within
        // SEAT_REACH of the vehicle's last pose: a node cannot name a car across the map.
        if vnet != 0 && !self.entities.get(&vnet).is_some_and(|e| e.owner == id || e.seats.get(&seat).is_some_and(|h| h.0 == id)) {
            if let Some(false) = self.within_seat_reach(id, vnet) {
                let who = self.who(id);
                self.log.push(format!("vehicle {vnet}: {who} says it sits in seat {seat}, but is more than {SEAT_REACH} m away: ignored"));
                vnet = 0;
            }
        }
        let mut news = Vec::new();
        let mut left_driving = Vec::new();
        for (&net, e) in self.entities.iter_mut() {
            let old: Vec<i8> = e.seats.iter().filter(|(&s, h)| h.0 == id && !(net == vnet && s == seat)).map(|(&s, _)| s).collect();
            for s in old {
                e.seats.remove(&s);
                news.push((net, s, 0));
                if s == -1 {
                    left_driving.push(net);
                }
            }
        }
        if vnet != 0 {
            if let Some(e) = self.entities.get_mut(&vnet).filter(|e| e.kind == ENTITY_VEHICLE) {
                let had = e.seats.insert(seat, (id, now, true));
                if had.map(|h| h.0) != Some(id) {
                    news.push((vnet, seat, id));
                }
            }
        }
        for (net, s, p) in news {
            self.seat_news(net, s, p);
        }
        if vnet != 0 && seat == -1 {
            self.driver_takes(vnet, id);
        }
        for net in left_driving {
            self.driver_left(net);
        }
    }

    /// Whether player `id`'s last pose is within SEAT_REACH of vehicle `net`'s last pose, and in its routing bucket
    /// (None: either pose is unknown).
    fn within_seat_reach(&self, id: u16, net: u16) -> Option<bool> {
        let me = self.player_pos(id)?;
        let vp = self.entities.get(&net).and_then(|e| e.pose).map(|p| p.1.pos)?;
        if self.players.get(&id).map(|p| p.bucket) != Some(self.bucket_of(net)) {
            return Some(false); // another world: it does not see the vehicle
        }
        Some((me[0] - vp[0]).powi(2) + (me[1] - vp[1]).powi(2) + (me[2] - vp[2]).powi(2) <= SEAT_REACH * SEAT_REACH)
    }

    /// `id` sits at the wheel of `net`: it drives it now, if it takes vehicles and the owner is not an older
    /// client (which keeps its own).
    fn driver_takes(&mut self, net: u16, id: u16) {
        let Some(e) = self.entities.get(&net) else { return };
        if e.kind != ENTITY_VEHICLE || e.owner == id || !self.capable(id) {
            return;
        }
        if self.players.contains_key(&e.owner) && !self.capable(e.owner) {
            return;
        }
        // Never from afar (a seat request or a jack checked it already; a VEHICLE node did not need to).
        if self.within_seat_reach(id, net) != Some(true) {
            let who = self.who(id);
            self.log.push(format!("vehicle {net}: {who} is not within {SEAT_REACH} m of it: it does not take the wheel"));
            return;
        }
        self.hand_over(net, id, blob::OWNER_DRIVER);
    }

    /// No one at the wheel of `net` any more: the nearest player who takes vehicles drives it (simulates and
    /// reports it); with no one within reach it stays with its owner.
    fn driver_left(&mut self, net: u16) {
        let Some(e) = self.entities.get(&net) else { return };
        if e.kind != ENTITY_VEHICLE || e.seats.contains_key(&-1) {
            return;
        }
        if e.owner != 0 && !self.capable(e.owner) {
            return;
        }
        let (owner, Some((_, pose))) = (e.owner, e.pose) else { return };
        if let Some(to) = self.nearest_capable(pose.pos, &[], net) {
            if to != owner {
                self.hand_over(net, to, blob::OWNER_NEAREST);
            }
        }
    }

    /// `id` leaves its vehicle `net` behind (KIND_PARK): the nearest other player who can take it drives it from now,
    /// else the server keeps it where it stands, for everyone (vimp_vehicle_keep). Not while someone drives it.
    fn on_park(&mut self, id: u16, net: u16) {
        let Some(e) = self.entities.get(&net) else { return };
        if e.kind != ENTITY_VEHICLE || e.owner != id || e.seats.contains_key(&-1) {
            return;
        }
        let Some((_, pose)) = e.pose else { return };
        match self.nearest_capable(pose.pos, &[id], net) {
            Some(to) => self.hand_over(net, to, blob::OWNER_NEAREST),
            None => self.hand_over(net, 0, blob::OWNER_PARKED),
        }
    }

    /// A player asks for (or leaves) a seat: refused if the vehicle is unknown, the player is beyond
    /// SEAT_REACH of it, or someone else holds the seat; else it is theirs (told to all who see the vehicle),
    /// and the driver's seat of a vehicle with no driver makes them its owner.
    fn on_seat_request(&mut self, id: u16, net: u16, seat: i8, take: bool) {
        let now = self.now;
        let refuse = |core: &mut Core, result: u8, holder: u16| {
            let name = core.who(id);
            let why = match result {
                blob::SEAT_TAKEN => "taken",
                blob::SEAT_TOO_FAR => "too far",
                _ => "no such vehicle",
            };
            core.log.push(format!("vehicle {net}: seat {seat} refused to {name}: {why}"));
            core.blob_to(id, blob::KIND_SEAT, &blob::seat(net, seat, holder, result));
        };
        let Some(e) = self.entities.get(&net).filter(|e| e.kind == ENTITY_VEHICLE) else {
            return refuse(self, blob::SEAT_NO_VEHICLE, 0);
        };
        if !take {
            if e.seats.get(&seat).is_some_and(|s| s.0 == id) {
                self.entities.get_mut(&net).unwrap().seats.remove(&seat);
                self.seat_news(net, seat, 0);
                if seat == -1 {
                    self.driver_left(net);
                }
            }
            return;
        }
        let Some((_, vp)) = e.pose else { return refuse(self, blob::SEAT_NO_VEHICLE, 0) };
        // A vehicle of another routing bucket does not exist for the player.
        if self.players.get(&id).is_some_and(|p| p.bucket != e.bucket) {
            return refuse(self, blob::SEAT_NO_VEHICLE, 0);
        }
        let near = self.player_pos(id).is_some_and(|me| {
            (me[0] - vp.pos[0]).powi(2) + (me[1] - vp.pos[1]).powi(2) + (me[2] - vp.pos[2]).powi(2) <= SEAT_REACH * SEAT_REACH
        });
        if !near {
            return refuse(self, blob::SEAT_TOO_FAR, 0);
        }
        if let Some(&(h, since, said)) = e.seats.get(&seat) {
            if h != id && self.players.contains_key(&h) && (said || now.saturating_sub(since) < SEAT_HOLD_MS) {
                return refuse(self, blob::SEAT_TAKEN, h);
            }
        }
        self.entities.get_mut(&net).unwrap().seats.insert(seat, (id, now, false));
        self.seat_news(net, seat, id);
        if seat == -1 {
            self.driver_takes(net, id);
        }
    }

    /// A player asks to take a seat from the player in it (a jack). With vimp_jacking on and the asker within
    /// SEAT_REACH, the seat is theirs: the one pulled out is told (blob::SEAT_JACKED, their game gets their ped out),
    /// everyone who sees the vehicle is told who sits there now, and the wheel makes the asker its owner. A free
    /// seat is simply given. Otherwise it is refused as an ordinary request would be.
    fn on_jack_request(&mut self, id: u16, net: u16, seat: i8) {
        let now = self.now;
        let holder = self.entities.get(&net).filter(|e| e.kind == ENTITY_VEHICLE).and_then(|e| e.seats.get(&seat).copied());
        let victim = match holder {
            Some((h, since, said)) if h != id && self.players.contains_key(&h) && (said || now.saturating_sub(since) < SEAT_HOLD_MS) => h,
            _ => return self.on_seat_request(id, net, seat, true),
        };
        if !self.cfg.jacking {
            let name = self.who(id);
            self.log.push(format!("vehicle {net}: seat {seat} refused to {name}: jacking is off (vimp_jacking)"));
            self.blob_to(id, blob::KIND_SEAT, &blob::seat(net, seat, victim, blob::SEAT_TAKEN));
            return;
        }
        let vp = self.entities.get(&net).and_then(|e| e.pose).map(|p| p.1.pos);
        let same_world = self.players.get(&id).zip(self.entities.get(&net)).is_some_and(|(p, e)| p.bucket == e.bucket);
        let near = same_world && match (vp, self.player_pos(id)) {
            (Some(v), Some(me)) => (me[0] - v[0]).powi(2) + (me[1] - v[1]).powi(2) + (me[2] - v[2]).powi(2) <= SEAT_REACH * SEAT_REACH,
            _ => false,
        };
        if !near {
            return self.on_seat_request(id, net, seat, true); // refused: too far (or no such vehicle)
        }
        let e = self.entities.get_mut(&net).unwrap();
        e.seats.insert(seat, (id, now, false));
        e.jacked.insert(seat, (victim, now + JACK_HOLD_MS));
        let (a, b) = (self.who(id), self.who(victim));
        self.log.push(format!("vehicle {net}: {a} takes seat {seat} from {b} (a jack)"));
        self.blob_to(victim, blob::KIND_SEAT, &blob::seat(net, seat, id, blob::SEAT_JACKED));
        self.seat_news(net, seat, id);
        if seat == -1 {
            self.driver_takes(net, id);
        }
    }

    /// Owner proximity, once a second: driverless vehicles (and shared people) go to whoever is near them when their
    /// owner is far, and what the server holds goes to the first capable player who comes near.
    fn area_step(&mut self, now: u64) {
        if now.saturating_sub(self.area_at) < AREA_EVERY_MS {
            return;
        }
        self.area_at = now;
        let (join2, leave2) = (AREA_JOIN * AREA_JOIN, AREA_LEAVE * AREA_LEAVE);
        let d2 = |a: [f32; 3], b: [f32; 3]| (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2);
        let mut moves: Vec<(u16, u16, bool)> = Vec::new();
        let mut seen = HashSet::new();
        for (&net, e) in &self.entities {
            let ped = e.kind == ENTITY_PED;
            if !(e.kind == ENTITY_VEHICLE || ped && self.cfg.npc_handover) || e.handed_at.is_some() {
                continue;
            }
            let Some((_, pose)) = e.pose else { continue };
            if e.kind == ENTITY_VEHICLE && e.seats.contains_key(&-1) {
                continue;
            }
            let traffic = self.traffic.kind(net) != traffic::TRAFFIC_PLAYER;
            if traffic && !self.cfg.traffic_handover {
                continue;
            }
            // Its owner must be far (or be the server); an owner that cannot take part keeps what it has.
            if e.owner != 0 {
                let Some(at) = self.player_pos(e.owner) else { continue };
                let capable = self.players.get(&e.owner).is_some_and(|p| if ped { p.npcs } else { p.vehicles });
                if !capable || d2(at, pose.pos) <= leave2 {
                    continue;
                }
            }
            let mut best: Option<(f32, u16)> = None;
            for (&id, p) in &self.players {
                let able = if ped { p.npcs } else { p.vehicles && (!traffic || p.traffic) };
                if !able || id == e.owner || p.bucket != e.bucket || e.skipped.contains(&id) {
                    continue;
                }
                let Some(at) = self.player_pos(id) else { continue };
                let d = d2(at, pose.pos);
                if d <= join2 && best.is_none_or(|b| d < b.0) {
                    best = Some((d, id));
                }
            }
            let Some((_, to)) = best else { continue };
            seen.insert(net);
            let since = match self.area_wait.get(&net) {
                Some(&(who, t)) if who == to => t,
                _ => {
                    self.area_wait.insert(net, (to, now));
                    now
                }
            };
            if e.owner == 0 || now.saturating_sub(since) >= AREA_DWELL_MS {
                moves.push((net, to, ped));
            }
        }
        self.area_wait.retain(|n, _| seen.contains(n));
        for (net, to, ped) in moves {
            self.area_wait.remove(&net);
            if ped {
                self.hand_over_npc(net, to, blob::OWNER_AREA);
            } else {
                self.hand_over(net, to, blob::OWNER_AREA);
            }
        }
    }

    /// Each tick: hand-overs no one answered, seats asked for and never sat in, vehicles kept too long.
    fn vehicles_step(&mut self, now: u64) {
        let late: Vec<u16> = self
            .entities
            .iter()
            .filter(|(_, e)| e.owner != 0 && e.handed_at.is_some_and(|t| now.saturating_sub(t) > HANDOVER_MS))
            .map(|(&n, _)| n)
            .collect();
        for net in late {
            let e = self.entities.get_mut(&net).unwrap();
            let (kind, failed) = (e.kind, e.owner);
            e.skipped.push(failed);
            let (skip, pos) = (e.skipped.clone(), e.pose.map(|p| p.1.pos));
            let name = self.who(failed);
            if kind == ENTITY_PED {
                self.log.push(format!("npc {net}: {name} sent no pose of it in {HANDOVER_MS} ms"));
                if let Some(to) = pos.and_then(|p| self.nearest_npc_capable(p, &skip, net)) {
                    self.hand_over_npc(net, to, blob::OWNER_SILENT);
                } else {
                    self.remove_entity(net);
                }
            } else {
                let to = pos.and_then(|p| self.nearest_capable(p, &skip, net)).unwrap_or(0);
                self.log.push(format!("vehicle {net}: {name} sent no pose of it in {HANDOVER_MS} ms"));
                self.hand_over(net, to, blob::OWNER_SILENT);
            }
        }
        let mut stale = Vec::new();
        for (&net, e) in self.entities.iter_mut() {
            let gone: Vec<i8> =
                e.seats.iter().filter(|(_, h)| !h.2 && now.saturating_sub(h.1) > SEAT_HOLD_MS).map(|(&s, _)| s).collect();
            for s in gone {
                e.seats.remove(&s);
                stale.push((net, s));
            }
        }
        for (net, s) in stale {
            self.seat_news(net, s, 0);
        }
        let keep = self.cfg.vehicle_keep_ms;
        let mut kept: Vec<(u64, u16)> =
            self.entities.iter().filter(|(_, e)| e.owner == 0).filter_map(|(&n, e)| e.kept_since.map(|t| (t, n))).collect();
        kept.sort_unstable();
        let over = kept.len().saturating_sub(MAX_KEPT);
        for (i, &(since, net)) in kept.iter().enumerate() {
            let held = now.saturating_sub(since);
            if i < over {
                self.log.push(format!("vehicle {net}: the server keeps {MAX_KEPT} vehicles at most: the one kept longest removed"));
            } else if keep > 0 && held > keep {
                self.log.push(format!("vehicle {net}: kept {} s with no one taking it: removed", keep / 1000));
            } else {
                continue;
            }
            self.remove_entity(net);
        }
    }

    /// One tick (`Config::tick_hz`, 20 a second by default): timeouts, who sees what, snapshots, reliable items due, acks.
    pub fn step(&mut self, now: u64) {
        self.now = now;
        self.poll(now);
        self.tick = self.tick.wrapping_add(1);
        let gone: Vec<u16> =
            self.players.iter().filter(|(_, p)| now.saturating_sub(p.last_seen) > TIMEOUT_MS).map(|(&id, _)| id).collect();
        for id in gone {
            self.drop_player(id, "timed out");
        }
        self.kicked.retain(|_, k| now < k.until);
        self.connecting_step(now);
        self.integrity_step(now);
        if let Some((players, unauth)) = self.flood.report(now) {
            for (id, moves, nodes) in players {
                let name = self.players.get(&id).map_or_else(|| "?".to_string(), |p| p.name.clone());
                self.log.push(format!(
                    "flood: {name} (id {id}) over the limits in the last {} s: {moves} MOVE and {nodes} NODE dropped",
                    ratelimit::FLOOD_LOG_MS / 1000
                ));
            }
            if unauth > 0 {
                self.log.push(format!("flood: {unauth} replies to addresses outside a session refused in the last {} s", ratelimit::FLOOD_LOG_MS / 1000));
            }
        }
        self.vehicles_step(now);
        self.area_step(now);
        self.combat_log(now);
        self.drops_step(now);
        self.sync_log(now);
        if self.cfg.world && self.clock.step(now) {
            self.log.push(format!("world: the weather changes to {}", self.clock.weather_name));
            self.tell_world();
        }
        if self.cfg.world && now.saturating_sub(self.world_told_at) >= world::WORLD_EVERY_MS {
            self.tell_world();
        }
        let e = (self.explosions.told, self.explosions.same, self.explosions.refused);
        if now.saturating_sub(self.explosions_log_at) >= 60_000 && e != self.explosions_logged {
            self.explosions_log_at = now;
            self.explosions_logged = e;
            self.log.push(format!("explosions: {} told, {} the same one from another game, {} refused (so far)", e.0, e.1, e.2));
        }
        if now.saturating_sub(self.rate_log_at) >= 60_000 {
            self.rate_log_at = now;
            let (sent, held) = (std::mem::take(&mut self.rate_sent), std::mem::take(&mut self.rate_held));
            if held > 0 {
                let all = (sent + held).max(1);
                self.log.push(format!(
                    "rates: {sent} poses went on, {held} of far entities held back ({}% fewer) in the last minute",
                    held * 100 / all
                ));
            }
        }
        let o = (self.world_objects.accepted, self.world_objects.deduped, self.world_objects.refused);
        if now.saturating_sub(self.objects_log_at) >= 60_000 && o != self.objects_logged {
            self.objects_log_at = now;
            self.objects_logged = o;
            self.log.push(format!("objects: {} tracked ({} accepted, {} deduped, {} refused)", self.world_objects.len(), o.0, o.1, o.2));
        }

        let (rin, rout) = (self.cfg.range_in * self.cfg.range_in, self.cfg.range_out * self.cfg.range_out);
        // The buffers of this tick are the last tick's, emptied: no allocation per player per tick.
        let mut sc = std::mem::take(&mut self.scratch);
        sc.ids.clear();
        sc.ids.extend(self.players.keys().copied());
        // Entities by place, for who is in range of whom (a world of few entities is scanned as it was).
        let grid_on = self.entities.len() >= self.grid_min;
        if grid_on {
            self.grid.rebuild(self.entities.iter().filter_map(|(&net, e)| e.pose.map(|(_, p)| (net, p.pos))));
        }
        for k in 0..sc.ids.len() {
            let id = sc.ids[k];
            let me = self.entities.get(&id).and_then(|e| e.pose).map(|p| p.1);
            let my_bucket = self.players.get(&id).map(|p| p.bucket).unwrap_or(entities::DEFAULT_BUCKET);
            let p = self.players.get_mut(&id).unwrap();
            let TickScratch { moved, scope_in, scope_out, prio_cands, prio_flat, prio_range, cand, .. } = &mut sc;
            moved.clear();
            scope_in.clear();
            scope_out.clear();
            prio_cands.clear();
            prio_flat.clear();
            prio_range.clear();
            let mut sees = std::mem::take(&mut p.sees_spare);
            sees.clear();
            // Who could be in range: from the grid cells around it (the same ones, in the same order, as all of them
            // would give), or all of them (no pose yet: it sees everyone; or too few for a grid to pay).
            cand.clear();
            match (me, grid_on) {
                (Some(m), true) => self.grid.near(m.pos, rout, cand),
                _ => cand.extend(self.entities.keys().copied()),
            }
            for &net in cand.iter() {
                let Some(e) = self.entities.get(&net) else { continue };
                let Some((t, pose)) = e.pose else { continue };
                if e.owner == id {
                    continue;
                }
                if e.bucket != my_bucket {
                    continue;
                }
                // A player with no pose yet sees everyone; then within range, with hysteresis.
                let keep = me.is_none_or(|me| me.dist2(&pose) <= if p.sees.contains(&net) { rout } else { rin });
                if !keep {
                    continue;
                }
                sees.insert(net);
                let dist_sq = me.map(|m| m.dist2(&pose)).unwrap_or(0.0);
                // relay_instant: this tick's newest pose already reached the players who saw the entity.
                let relayed = e.relayed && e.fresh_since_tick && p.sees.contains(&net);
                // The poses that came since the last tick before the newest, oldest first (the receiver puts each in
                // time order and ignores a repeat; an older client does the same); which go now is the priority
                // accumulator's call, below.
                if !relayed {
                    let speed = (pose.vel[0] * pose.vel[0] + pose.vel[1] * pose.vel[1] + pose.vel[2] * pose.vel[2]).sqrt();
                    let parked = e.kind == ENTITY_VEHICLE && (e.owner == 0 || self.traffic.is_parked(net));
                    prio_cands.push((net, e.kind, dist_sq, speed, parked));
                    let start = prio_flat.len();
                    for &(ft, fpose) in &e.fresh {
                        prio_flat.push(Moved { net, t: ft, pose: fpose });
                    }
                    prio_flat.push(Moved { net, t, pose });
                    prio_range.insert(net, (start, prio_flat.len()));
                }
                if !p.sees.contains(&net) {
                    if e.kind == ENTITY_PLAYER && net != id {
                        scope_in.push(net);
                    }
                    self.script_in.push(ScriptIn::EntitySeen { for_player: id, net });
                    // Coming into range: the entity and everything known of it, in that order.
                    p.tx.push(Item::Entity { net, owner: e.owner, kind: e.kind, local: 0 });
                    for (&node, (version, data)) in &e.nodes {
                        p.tx.push(Item::Node { net, node, version: *version, data: data.clone() });
                    }
                    if p.vehicles && e.kind == ENTITY_VEHICLE {
                        let mut bodies = vec![(blob::KIND_OWNER, blob::owner(net, e.owner, e.epoch, 0))];
                        for (&s, &(h, _, _)) in &e.seats {
                            bodies.push((blob::KIND_SEAT, blob::seat(net, s, h, blob::SEAT_OK)));
                        }
                        for (k, b) in bodies {
                            for it in blob::split(k, &b) {
                                p.tx.push(it);
                            }
                        }
                    }
                }
            }
            for &net in p.sees.difference(&sees) {
                p.tx.push(Item::Gone { net });
                self.rate_next.remove(&(id, net));
                p.prio.forget(net);
                if self.entities.get(&net).is_some_and(|e| e.kind == ENTITY_PLAYER) {
                    scope_out.push(net);
                }
            }
            p.sees_spare = std::mem::replace(&mut p.sees, sees);
            if !prio_cands.is_empty() {
                let entry_bytes = if (p.net_caps & blob::NET_QUANT) != 0 { 24 } else { 43 };
                let budget_bytes = if self.cfg.net_budget_kbps > 0 {
                    (self.cfg.net_budget_kbps as usize * 125) / self.cfg.tick_hz.max(1) as usize
                } else {
                    0
                };
                for net in p.prio.pick(prio_cands, entry_bytes, budget_bytes) {
                    if let Some((a, b)) = prio_range.remove(&net) {
                        moved.extend_from_slice(&prio_flat[a..b]);
                    }
                }
            }
            for &other in scope_in.iter() {
                self.script_in.push(ScriptIn::PlayerScope { for_player: id, other, entered: true });
            }
            for &other in scope_out.iter() {
                self.script_in.push(ScriptIn::PlayerScope { for_player: id, other, entered: false });
            }
            // The next pieces of its latent events, behind what is already waiting.
            for piece in p.latent_out.pump(now, p.tx.unacked()) {
                for it in blob::split(blob::KIND_LATENT, &piece) {
                    p.tx.push(it);
                }
            }
            let addr = p.addr;
            let tok = p.session_token;
            let use_batch = (p.net_caps & blob::NET_BATCH) != 0;
            let use_quant = (p.net_caps & blob::NET_QUANT) != 0;
            let max_dgram = self.cfg.max_dgram_bytes.clamp(512, vimp_proto::SNAPSHOT_MAX_BYTES);
            let mut out: Vec<Vec<u8>> = Vec::new();
            let mut ack_opt = (use_batch && p.rx.is_ack_due()).then(|| p.rx.ack_pair());
            if use_quant {
                if ack_opt.is_some() {
                    p.rx.clear_ack_due();
                }
                p.quant_seq = p.quant_seq.wrapping_add(1).max(1);
                let qseq = p.quant_seq;
                out.extend(Msg::encode_snapshot_quant(qseq, moved, ack_opt.take(), max_dgram));
            } else {
                if moved.is_empty() {
                    if ack_opt.is_some() {
                        p.rx.clear_ack_due();
                    }
                    out.push(Msg::snapshot_with_ack(self.tick, &[], ack_opt.take()));
                }
                let cap = if ack_opt.is_some() { max_dgram.saturating_sub(9) } else { max_dgram };
                for chunk in vimp_proto::snapshot_chunks(moved, PER_PACKET, cap) {
                    if ack_opt.is_some() {
                        p.rx.clear_ack_due();
                    }
                    out.push(Msg::snapshot_with_ack(self.tick, chunk, ack_opt.take()));
                }
            }
            if use_batch {
                let (upto, mask) = p.rx.ack_pair();
                let batches = p.tx.due_batches(now, 64, max_dgram, upto, mask);
                if !batches.is_empty() {
                    p.rx.clear_ack_due();
                    for m in batches {
                        out.push(m.encode());
                    }
                }
            } else {
                for m in p.tx.due(now, 64) {
                    out.push(m.encode());
                }
            }
            if let Some(a) = p.rx.take_ack() {
                out.push(a.encode());
            }
            for d in out {
                self.send_player_raw(addr, tok, d);
            }
        }
        self.scratch = sc;
        self.rebuild_seers();
        // Every player had this tick's poses: the next snapshot starts from the newest again.
        for e in self.entities.values_mut() {
            e.fresh.clear();
            e.fresh_since_tick = false;
            e.relayed = false;
        }
    }
}
