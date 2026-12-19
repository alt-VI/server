//! The protocol side of a client, with no socket and no game: what to send, and what is known
//! of the other entities. vimp-bot and the tests use it; client/vimp.cpp does the same in C++.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::{blob, latent};
use crate::{newer16, ClockSync, Item, Moved, Msg, Pose, RelRecv, RelSend, Timeline, VERSION};

/// An entity of someone else's, as this client knows it.
#[derive(Debug, Default)]
pub struct Remote {
    pub owner: u16,
    pub kind: u8,
    /// node kind -> (version, data)
    pub nodes: BTreeMap<u8, (u16, Vec<u8>)>,
    pub timeline: Timeline,
}

/// An event from someone else: (entity, shared-clock time, kind, data).
pub type Event = (u16, u32, u8, Vec<u8>);

#[derive(Debug)]
pub struct Client {
    pub name: String,
    /// The install's key, said in HELLO (the server makes the `license:` identifier of it).
    pub key: Option<String>,
    /// This start's session number, said in HELLO and repeated in WELCOME (0: an older client, sends none).
    pub session: u64,
    pub id: Option<u16>,
    pub refused: Option<String>,
    /// What the server's scripts show while they decide whether to let us in (CONNECTING).
    pub connecting: Option<String>,
    pub clock: ClockSync,
    tx: RelSend,
    rx: RelRecv,
    pub remotes: BTreeMap<u16, Remote>,
    /// My entities other than my player: my number for it -> its network id.
    pub mine: BTreeMap<u16, u16>,
    /// Events received, for the caller to take.
    pub events: Vec<Event>,
    /// Whole blobs from the server (kind, body), for the caller to take.
    pub blobs: Vec<(u8, Vec<u8>)>,
    /// The server hands vehicles over and checks seats (it answered HELLO_VEHICLES).
    pub vehicles: bool,
    /// The server answered HELLO_GLOBAL_BLIPS.
    pub global_blips: bool,
    /// Unreliable position chunks received for global player blips.
    pub global_blip_packets: Vec<Msg>,
    /// Vehicles the server handed to me (or kept with me): net -> epoch. Their MOVEs carry the epoch.
    pub driving: BTreeMap<u16, u16>,
    /// Every vehicle's owner as the server last said: net -> (owner, epoch).
    pub owners: BTreeMap<u16, (u16, u16)>,
    /// Who sits where, as the server says: (vehicle, seat) -> player.
    pub seats: BTreeMap<(u16, i8), u16>,
    /// Seat requests of mine the server refused: (vehicle, seat, who holds it, blob::SEAT_*).
    pub refused_seats: Vec<(u16, i8, u16, u8)>,
    /// Seats I was pulled out of by a jack: (vehicle, seat, who took it).
    pub jacked: Vec<(u16, i8, u16)>,
    /// The server puts latent events back together (it answered HELLO_LATENT).
    pub latent: bool,
    /// Negotiated `KIND_HELLO_NET` capability bits (`blob::NET_*`) and per-session token (N12).
    pub net_caps: u8,
    pub net_want: u8,
    pub session_token: u32,
    pub max_dgram: usize,
    /// Ring of recent decoded quantized snapshot states by tick (N4 exact baseline lookup).
    quant_history: std::collections::VecDeque<(u32, HashMap<u16, Pose>)>,
    last_snap_tick: Option<u32>,
    latent_out: latent::Outbox,
    latent_in: latent::Inbox,
    asm: blob::Asm,
    my_nodes: HashMap<(u16, u8), (u16, Vec<u8>)>,
    last_hello: Option<u64>,
    last_ping: Option<u64>,
    pings: u32,
    move_seq: u32,
    out: Vec<Vec<u8>>,
}

/// A session number for a new start: never 0, different for each start in this process.
fn new_session(name: &str) -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STARTS: AtomicU64 = AtomicU64::new(0);
    let mut h: u64 = 0x9E37_79B9_7F4A_7C15 ^ STARTS.fetch_add(1, Ordering::Relaxed).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    for c in name.bytes() {
        h = (h ^ c as u64).wrapping_mul(0x0100_0000_01B3);
    }
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    (h ^ t).max(1)
}

impl Client {
    pub fn new(name: &str) -> Client {
        Client {
            name: name.to_string(),
            id: None,
            refused: None,
            connecting: None,
            clock: ClockSync::default(),
            tx: RelSend::default(),
            rx: RelRecv::default(),
            remotes: BTreeMap::new(),
            mine: BTreeMap::new(),
            events: Vec::new(),
            blobs: Vec::new(),
            vehicles: false,
            global_blips: false,
            global_blip_packets: Vec::new(),
            driving: BTreeMap::new(),
            owners: BTreeMap::new(),
            seats: BTreeMap::new(),
            refused_seats: Vec::new(),
            jacked: Vec::new(),
            latent: false,
            net_caps: 0,
            net_want: 0,
            session_token: 0,
            max_dgram: crate::SNAPSHOT_MAX_BYTES,
            quant_history: std::collections::VecDeque::new(),
            last_snap_tick: None,
            latent_out: latent::Outbox::default(),
            latent_in: latent::Inbox::default(),
            asm: blob::Asm::default(),
            my_nodes: HashMap::new(),
            last_hello: None,
            key: None,
            session: new_session(name),
            last_ping: None,
            pings: 0,
            move_seq: 0,
            out: Vec::new(),
        }
    }

    /// Configures N2 reliability options (Jacobson/Karels RTO + fast retransmit on ACK gap).
    pub fn set_rto(&mut self, rto_mode: bool, fast_retransmit: bool) {
        self.tx.rto_mode = rto_mode;
        self.tx.fast_retransmit = fast_retransmit;
    }

    /// Announces network transport capabilities (`blob::NET_*`) after WELCOME.
    pub fn hello_net(&mut self, flags: u8) {
        self.net_want = flags;
        if flags != 0 {
            self.send_blob(blob::KIND_HELLO_NET, &blob::hello_net(flags, 0));
        }
    }

    fn emit(&mut self, dgram: Vec<u8>) {
        if self.session_token != 0 && (self.net_caps & blob::NET_TOKEN) != 0 {
            self.out.push(Msg::wrap_token(self.session_token, &dgram));
        } else {
            self.out.push(dgram);
        }
    }

    pub fn on_datagram(&mut self, b: &[u8], now: u64) {
        let unwrapped;
        let b = if let Some((tok, inner)) = Msg::unwrap_token(b) {
            if self.session_token != 0 && tok != self.session_token {
                return;
            }
            unwrapped = inner;
            &unwrapped[..]
        } else {
            b
        };
        if let Some((tick, ack, moved)) = Msg::decode_snapshot_quant(b, |bt, net| {
            self.quant_history.iter().rev().find(|(t, _)| *t == bt).and_then(|(_, m)| m.get(&net).copied())
        }) {
            self.last_snap_tick = Some(tick);
            if let Some((upto, mask)) = ack {
                self.tx.on_ack_at(upto, mask, now);
            }
            if self.quant_history.back().map(|(t, _)| *t) == Some(tick) {
                if let Some((_, map)) = self.quant_history.back_mut() {
                    for Moved { net, t, pose } in moved {
                        map.insert(net, pose);
                        if let Some(r) = self.remotes.get_mut(&net) {
                            r.timeline.push(t, pose);
                        }
                    }
                }
            } else {
                // Start from the base_tick snapshot if present (matching server's p.quant_confirmed), else empty.
                let base_tick = if b.len() >= 13 && (b[8] & 2) != 0 {
                    let off = if (b[8] & 1) != 0 { 17 } else { 9 };
                    b.get(off..off + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]])).unwrap_or(0)
                } else {
                    0
                };
                let mut snap_map = if base_tick != 0 {
                    self.quant_history.iter().rev().find(|(t, _)| *t == base_tick).map(|(_, m)| m.clone()).unwrap_or_default()
                } else {
                    HashMap::new()
                };
                for Moved { net, t, pose } in moved {
                    snap_map.insert(net, pose);
                    if let Some(r) = self.remotes.get_mut(&net) {
                        r.timeline.push(t, pose);
                    }
                }
                self.quant_history.push_back((tick, snap_map));
                while self.quant_history.len() > 128 {
                    self.quant_history.pop_front();
                }
            }
            return;
        }
        if let Some((session, text)) = Msg::read_connecting(b) {
            if self.id.is_none() && session == self.session {
                self.connecting = Some(text);
            }
            return;
        }
        let Some(m) = Msg::decode(b) else { return };
        match m {
            // A WELCOME for another start of ours (it came late) is not ours.
            Msg::Welcome { .. } if Msg::welcome_session(b).is_some_and(|s| self.session != 0 && s != self.session) => {}
            Msg::Welcome { id, server_ms, .. } if self.id.is_none() => {
                self.id = Some(id);
                if self.clock.offset.is_none() {
                    self.clock.offset = Some(server_ms as i64 - now as i64);
                }
                // Everything already set goes again: the server is new to us.
                let nodes: Vec<_> = self.my_nodes.iter().map(|(k, v)| (*k, v.clone())).collect();
                for ((net, node), (version, data)) in nodes {
                    self.tx.push(Item::Node { net, node, version, data });
                }
            }
            Msg::Refuse { reason } => self.refused = Some(Msg::refuse_text(b).unwrap_or(reason)),
            Msg::Pong { t, server_ms } => self.clock.on_pong(t, server_ms, now),
            Msg::Snapshot { moved, .. } => {
                if let Some((upto, mask)) = Msg::snapshot_ack(b) {
                    self.tx.on_ack_at(upto, mask, now);
                }
                for Moved { net, t, pose } in moved {
                    if let Some(r) = self.remotes.get_mut(&net) {
                        r.timeline.push(t, pose);
                    }
                }
            }
            Msg::Ack { upto, mask } => self.tx.on_ack_at(upto, mask, now),
            Msg::Rel { seq, item } => {
                for it in self.rx.on_rel(seq, item) {
                    self.on_item(it);
                }
            }
            Msg::RelBatch { ack_upto, ack_mask, items } => {
                self.tx.on_ack_at(ack_upto, ack_mask, now);
                for (seq, item) in items {
                    for it in self.rx.on_rel(seq, item) {
                        self.on_item(it);
                    }
                }
            }
            m @ Msg::GlobalBlips { .. } => self.global_blip_packets.push(m),
            _ => {}
        }
    }

    fn on_item(&mut self, it: Item) {
        match it {
            Item::Entity { net, owner, kind, local } => {
                if Some(owner) == self.id && local != 0 {
                    self.mine.insert(local, net);
                    return;
                }
                let r = self.remotes.entry(net).or_default();
                r.owner = owner;
                r.kind = kind;
            }
            Item::Gone { net } => {
                self.remotes.remove(&net);
            }
            Item::Node { net, node, version, data } => {
                let r = self.remotes.entry(net).or_default();
                let take = r.nodes.get(&node).is_none_or(|(v, _)| newer16(version, *v));
                if take {
                    r.nodes.insert(node, (version, data));
                }
            }
            Item::Event { net, t, event, data } => self.events.push((net, t, event, data)),
            Item::Blob { kind, more, data } => {
                if let Some((kind, body)) = self.asm.push(kind, more, &data) {
                    match kind {
                        // A latent event: handed over as an ordinary one once it is whole.
                        blob::KIND_LATENT => {
                            if let Some(event) = self.latent_in.push(&body) {
                                self.blobs.push((blob::KIND_EVENT, event));
                            }
                        }
                        _ => {
                            self.latent |= kind == blob::KIND_HELLO_LATENT;
                            if kind == blob::KIND_HELLO_GLOBAL_BLIPS {
                                self.global_blips = true;
                            }
                            if kind == blob::KIND_HELLO_NET {
                                if let Some((flags, tok)) = blob::read_hello_net(&body) {
                                    self.net_caps = flags & self.net_want;
                                    if (self.net_caps & blob::NET_TOKEN) != 0 && tok != 0 {
                                        self.session_token = tok;
                                    }
                                }
                            }
                            self.on_vehicle_blob(kind, &body);
                            self.blobs.push((kind, body));
                        }
                    }
                }
            }
            Item::Claim { .. } => {}
        }
    }

    /// HELLO_VEHICLES, KIND_OWNER and KIND_SEAT from the server.
    fn on_vehicle_blob(&mut self, kind: u8, body: &[u8]) {
        match kind {
            blob::KIND_HELLO_VEHICLES => self.vehicles = true,
            blob::KIND_OWNER => {
                let Some((net, owner, epoch, _)) = blob::read_owner(body) else { return };
                self.owners.insert(net, (owner, epoch));
                if Some(owner) == self.id {
                    // Mine to drive now: the server stops sending its poses (it is no longer someone else's).
                    self.driving.insert(net, epoch);
                    self.remotes.remove(&net);
                } else {
                    self.driving.remove(&net);
                    if let Some((&local, _)) = self.mine.iter().find(|(_, &n)| n == net) {
                        self.mine.remove(&local);
                    }
                }
            }
            blob::KIND_SEAT => {
                let Some((net, seat, player, result)) = blob::read_seat(body) else { return };
                if result == blob::SEAT_JACKED {
                    self.jacked.push((net, seat, player));
                } else if result != blob::SEAT_OK {
                    self.refused_seats.push((net, seat, player, result));
                } else if player == 0 {
                    self.seats.remove(&(net, seat));
                } else {
                    self.seats.insert((net, seat), player);
                }
            }
            _ => {}
        }
    }

    /// Say we take vehicles the server hands us (HELLO_VEHICLES).
    pub fn hello_vehicles(&mut self) {
        self.send_blob(blob::KIND_HELLO_VEHICLES, &[]);
    }

    /// Ask for a seat of a vehicle (-1 the driver's), or leave it.
    pub fn request_seat(&mut self, net: u16, seat: i8, take: bool) {
        self.send_blob(blob::KIND_SEAT_REQUEST, &blob::seat_request(net, seat, take));
    }

    /// Ask to take a seat from the player in it (a jack).
    pub fn request_seat_jack(&mut self, net: u16, seat: i8) {
        self.send_blob(blob::KIND_SEAT_REQUEST, &blob::seat_request_jack(net, seat));
    }

    /// A pose of a vehicle the server handed me, with its epoch; of one of my own (claimed) vehicles, with
    /// the epoch the server last said (0 at first).
    pub fn send_vehicle_move(&mut self, net: u16, pose: Pose, now: u64) {
        let (Some(_), Some(t)) = (self.id, self.server_now(now)) else { return };
        let epoch = self.driving.get(&net).copied().or(self.owners.get(&net).map(|o| o.1)).unwrap_or(0);
        self.move_seq = self.move_seq.wrapping_add(1);
        self.emit(Msg::move_with_epoch(net, self.move_seq, t, &pose, epoch));
    }

    /// The shared clock now, once known.
    pub fn server_now(&self, now: u64) -> Option<u32> {
        self.clock.server_now(now)
    }

    /// My pose (or that of an entity of mine), stamped with the shared clock.
    pub fn send_move(&mut self, net: u16, pose: Pose, now: u64) {
        let (Some(_), Some(t)) = (self.id, self.server_now(now)) else { return };
        self.move_seq = self.move_seq.wrapping_add(1);
        self.emit(Msg::Move { net, seq: self.move_seq, t, pose }.encode());
    }

    /// A state node of mine: sent (reliably) only when it changes, and again after a rejoin.
    pub fn set_node(&mut self, net: u16, node: u8, data: Vec<u8>) {
        let e = self.my_nodes.entry((net, node)).or_insert((0, Vec::new()));
        if e.0 != 0 && e.1 == data {
            return;
        }
        e.0 = e.0.wrapping_add(1).max(1);
        e.1 = data.clone();
        let version = e.0;
        if self.id.is_some() {
            self.tx.push(Item::Node { net, node, version, data });
        }
    }

    pub fn event(&mut self, net: u16, event: u8, data: Vec<u8>, now: u64) {
        let (Some(_), Some(t)) = (self.id, self.server_now(now)) else { return };
        self.tx.push(Item::Event { net, t, event, data });
    }

    /// A blob to the server (HELLO_SCRIPTS, a script event), reliably and in order.
    pub fn send_blob(&mut self, kind: u8, body: &[u8]) {
        for it in blob::split(kind, body) {
            self.tx.push(it);
        }
    }

    /// Say we put latent events back together (HELLO_LATENT).
    pub fn hello_latent(&mut self) {
        self.send_blob(blob::KIND_HELLO_LATENT, &[]);
    }

    /// TriggerLatentServerEvent: in pieces at `rate` bytes a second (0: the default); at once to a
    /// server that has not answered HELLO_LATENT. False: too big, or too much waits already.
    pub fn latent_event(&mut self, name: &str, args: &[u8], rate: i64) -> bool {
        let body = blob::event(name, args);
        if self.latent {
            return self.latent_out.push(Arc::new(body), rate);
        }
        self.send_blob(blob::KIND_EVENT, &body);
        true
    }

    pub fn claim(&mut self, local: u16, kind: u8) {
        self.tx.push(Item::Claim { local, kind });
    }

    pub fn release(&mut self, local: u16) {
        if let Some(net) = self.mine.remove(&local) {
            self.tx.push(Item::Gone { net });
        }
    }

    /// Call often (every frame or tick): HELLO until welcomed, PINGs (4 quick ones, then one a
    /// second), reliable items due, the ACK. Returns the datagrams to send.
    pub fn tick(&mut self, now: u64) -> Vec<Vec<u8>> {
        if self.id.is_none() {
            if self.refused.is_none() && self.last_hello.is_none_or(|t| now.saturating_sub(t) >= 1000) {
                self.out.push(match (&self.key, self.session) {
                    (k, s) if s != 0 => Msg::hello_with_version(&self.name, k.as_deref().unwrap_or(""), "", s, env!("CARGO_PKG_VERSION")),
                    (Some(k), _) => Msg::hello_with_key(&self.name, k),
                    (None, _) => Msg::Hello { version: VERSION, name: self.name.clone() }.encode(),
                });
                self.last_hello = Some(now);
            }
        } else {
            let every = if self.pings < 4 { 250 } else { 1000 };
            if self.last_ping.is_none_or(|t| now.saturating_sub(t) >= every) {
                self.emit(Msg::Ping { t: now }.encode());
                self.last_ping = Some(now);
                self.pings += 1;
            }
            for piece in self.latent_out.pump(now, self.tx.unacked()) {
                self.send_blob(blob::KIND_LATENT, &piece);
            }
            if (self.net_caps & blob::NET_BATCH) != 0 {
                let (upto, mask) = self.rx.ack_pair();
                let batches = self.tx.due_batches(now, 32, self.max_dgram, upto, mask);
                if !batches.is_empty() {
                    self.rx.clear_ack_due();
                    for m in batches {
                        self.emit(m.encode());
                    }
                }
            } else {
                for m in self.tx.due(now, 32) {
                    self.emit(m.encode());
                }
            }
        }
        if let Some(a) = self.rx.take_ack() {
            if let Msg::Ack { upto, mask } = a {
                let st = if (self.net_caps & blob::NET_DELTA) != 0 { self.last_snap_tick.take() } else { None };
                self.emit(Msg::ack_with_snap(upto, mask, st));
            }
        } else if (self.net_caps & blob::NET_DELTA) != 0 {
            if let Some(st) = self.last_snap_tick.take() {
                let (upto, mask) = self.rx.ack_pair();
                self.emit(Msg::ack_with_snap(upto, mask, Some(st)));
            }
        }
        std::mem::take(&mut self.out)
    }

    pub fn bye(&mut self) -> Vec<u8> {
        Msg::Bye.encode()
    }

    pub fn unacked(&self) -> usize {
        self.tx.unacked()
    }
}
