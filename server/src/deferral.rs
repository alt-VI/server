//! playerConnecting with deferrals (FiveM): a player who sends HELLO is asked about before it joins.
//! Until the scripts answer it is "connecting": it has a temporary id, no ped and no slot, and its
//! client shows the text the scripts give it (CONNECTING). Without scripts nobody is asked.
//!
//! The rules are FiveM's (ClientDeferral), written from its behaviour.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use vimp_proto::Msg;

use crate::{Core, Kicked, ScriptIn, KICKED_MEMORY_MS, TIMEOUT_MS};

/// Ids from here on are those of players still connecting (FiveM's temporary source): no player or
/// entity ever has one.
pub const TEMP_IDS: u16 = 65_000;
/// Players connecting at once, and of them from one address: a HELLO past it waits for its turn.
pub const MAX_PENDING: usize = 32;
pub const MAX_PENDING_PER_IP: usize = 4;
/// The most time scripts have to decide (convar `vimp_deferral_timeout`, in seconds).
pub const DEFERRAL_TIMEOUT_MS: u64 = 120_000;
/// FiveM's reason when a resource cancels the event and gives none.
pub const DEFAULT_REASON: &str = "Resource prevented connection.";

/// What the scripts say of a player who is connecting.
#[derive(Debug, Clone, PartialEq)]
pub enum Connect {
    /// Not decided yet: the text for its screen.
    Wait(String),
    Allow,
    /// Not let in, with this reason.
    Deny(String),
}

#[derive(Debug)]
struct Deferral {
    message: String,
    done: bool,
}

/// One connection's deferrals, one per resource that deferred it.
#[derive(Debug, Default)]
pub struct Deferrals {
    by: BTreeMap<String, Deferral>,
    /// setKickReason: the reason if the event is canceled.
    kick_reason: Option<String>,
    rejected: Option<String>,
}

impl Deferrals {
    fn of(&mut self, resource: &str) -> &mut Deferral {
        self.by.entry(resource.to_string()).or_insert_with(|| Deferral { message: "Deferring connection...".into(), done: false })
    }

    pub fn defer(&mut self, resource: &str) {
        self.of(resource).done = false;
    }

    pub fn update(&mut self, resource: &str, message: &str) {
        self.of(resource).message = message.to_string();
    }

    pub fn done(&mut self, resource: &str) {
        self.of(resource).done = true;
    }

    pub fn reject(&mut self, resource: &str, reason: &str) {
        self.of(resource).done = true;
        self.rejected.get_or_insert_with(|| reason.to_string());
    }

    pub fn set_kick_reason(&mut self, reason: &str) {
        self.kick_reason = Some(reason.to_string());
    }

    /// True if `resource` deferred and has not said `done`.
    pub fn waits_for(&self, resource: &str) -> bool {
        self.by.get(resource).is_some_and(|d| !d.done)
    }

    /// Where things stand: a refusal wins; with every deferral done (or none) the player joins; else
    /// the screen shows a line per resource still at work.
    pub fn state(&self) -> Connect {
        if let Some(r) = &self.rejected {
            return Connect::Deny(r.clone());
        }
        let lines: Vec<String> = self.by.iter().filter(|(_, d)| !d.done).map(|(r, d)| format!("{r}: {}", d.message)).collect();
        if lines.is_empty() {
            Connect::Allow
        } else {
            Connect::Wait(lines.join("\n"))
        }
    }

    /// The same, right after the playerConnecting handlers ran, which may have canceled the event.
    pub fn after_event(&self, canceled: bool) -> Connect {
        match canceled {
            true => Connect::Deny(self.rejected.clone().or_else(|| self.kick_reason.clone()).unwrap_or_else(|| DEFAULT_REASON.into())),
            false => self.state(),
        }
    }
}

/// A player who said HELLO and has not been let in yet.
#[derive(Debug)]
pub(crate) struct Pending {
    pub(crate) addr: SocketAddr,
    pub(crate) name: String,
    pub(crate) license: Option<String>,
    pub(crate) session: Option<u64>,
    /// The session numbers this address had before (see Player::replaced).
    pub(crate) replaced: Vec<u64>,
    started: u64,
    seen: u64,
    /// What its screen shows.
    message: String,
}

impl Core {
    /// From here on a new player is asked about (ScriptIn::Connecting) and joins only when
    /// `connecting` says Allow. Off: it joins with its HELLO.
    pub fn ask_before_joining(&mut self, ask: bool) {
        self.ask = ask;
    }

    pub fn connecting_count(&self) -> usize {
        self.pending.len()
    }

    pub(crate) fn pending_at(&self, addr: SocketAddr) -> Option<u16> {
        self.pending.iter().find(|(_, p)| p.addr == addr).map(|(&id, _)| id)
    }

    /// A HELLO from an address that is still connecting. True: it is dealt with. False: it is
    /// another start of the client, which takes the place of the one before; `replaced` gets what
    /// that one knew of earlier starts.
    pub(crate) fn hello_while_connecting(&mut self, id: u16, session: Option<u64>, replaced: &mut Vec<u64>, now: u64) -> bool {
        let Some(p) = self.pending.get_mut(&id) else { return false };
        if session == p.session {
            p.seen = now;
            self.show_connecting(id);
            return true;
        }
        if session.is_some_and(|n| p.replaced.contains(&n)) {
            return true;
        }
        *replaced = std::mem::take(&mut p.replaced);
        replaced.extend(p.session);
        if replaced.len() > crate::REPLACED_KEPT {
            replaced.drain(..replaced.len() - crate::REPLACED_KEPT);
        }
        self.cancel_connecting(id, "started over");
        false
    }

    /// Keeps a new player waiting for the scripts. Past the limits its HELLO is not answered (it
    /// sends another in a second).
    pub(crate) fn hold(&mut self, from: SocketAddr, name: String, license: Option<String>, session: Option<u64>, replaced: Vec<u64>, now: u64) {
        let from_here = self.pending.values().filter(|p| p.addr.ip() == from.ip()).count();
        if self.pending.len() >= MAX_PENDING || from_here >= MAX_PENDING_PER_IP {
            return;
        }
        while self.pending.contains_key(&self.next_temp) || self.next_temp < TEMP_IDS {
            self.next_temp = self.next_temp.wrapping_add(1).max(TEMP_IDS);
        }
        let id = self.next_temp;
        self.next_temp = self.next_temp.wrapping_add(1).max(TEMP_IDS);
        self.log.push(format!("connecting: {name} ({id}) from {from}"));
        self.script_in.push(ScriptIn::Connecting { id, name: name.clone(), endpoint: from.to_string(), license: license.clone() });
        self.pending.insert(id, Pending { addr: from, name, license, session, replaced, started: now, seen: now, message: String::new() });
    }

    fn show_connecting(&mut self, id: u16) {
        let Some(p) = self.pending.get(&id) else { return };
        if !p.message.is_empty() {
            self.out.push((p.addr, Msg::connecting(p.session.unwrap_or(0), &p.message)));
        }
    }

    /// What the scripts decided about connecting player `id`.
    pub fn connecting(&mut self, id: u16, verdict: Connect) {
        match verdict {
            Connect::Wait(message) => {
                let Some(p) = self.pending.get_mut(&id) else { return };
                if p.message != message {
                    p.message = message;
                    self.show_connecting(id);
                }
            }
            Connect::Allow => {
                let Some(p) = self.pending.remove(&id) else { return };
                // A ban made while it waited counts too.
                if !self.refuse_banned(p.addr, &p.name, p.license.as_deref()) {
                    self.enter(p.addr, p.name, p.license, p.session, p.replaced, Some(id), self.now);
                }
                if !self.by_addr.contains_key(&p.addr) {
                    self.script_in.push(ScriptIn::ConnectingGone { id });
                }
            }
            Connect::Deny(reason) => {
                self.refuse_connecting(id, &reason);
            }
        }
    }

    /// REFUSE to a connecting player. False: no such one.
    pub(crate) fn refuse_connecting(&mut self, id: u16, reason: &str) -> bool {
        let Some(p) = self.pending.remove(&id) else { return false };
        let reason = if reason.trim().is_empty() { DEFAULT_REASON } else { reason.trim() };
        self.log.push(format!("refused {} ({}): {reason}", p.addr, p.name));
        // The short reason is all an older client reads: the start of the whole one.
        let refuse = Msg::refuse_with_text(&reason.replace('\n', " "), reason);
        self.out.push((p.addr, refuse.clone()));
        self.kicked.insert(p.addr, Kicked { session: p.session, refuse, until: self.now + KICKED_MEMORY_MS });
        self.script_in.push(ScriptIn::ConnectingGone { id });
        true
    }

    pub(crate) fn cancel_connecting(&mut self, id: u16, why: &str) {
        if let Some(p) = self.pending.remove(&id) {
            self.log.push(format!("gave up connecting: {} ({id}): {why}", p.name));
            self.script_in.push(ScriptIn::ConnectingGone { id });
        }
    }

    pub(crate) fn connecting_step(&mut self, now: u64) {
        let gone: Vec<u16> = self.pending.iter().filter(|(_, p)| now.saturating_sub(p.seen) > TIMEOUT_MS).map(|(&id, _)| id).collect();
        for id in gone {
            self.cancel_connecting(id, "timed out");
        }
        let limit = self.deferral_timeout_ms;
        let late: Vec<u16> = self.pending.iter().filter(|(_, p)| now.saturating_sub(p.started) > limit).map(|(&id, _)| id).collect();
        for id in late {
            self.refuse_connecting(id, "connection timed out");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_deferral_must_be_done_and_one_refusal_wins() {
        let mut d = Deferrals::default();
        assert_eq!(d.after_event(false), Connect::Allow);
        d.defer("queue");
        d.defer("allowlist");
        d.update("queue", "you are number 2");
        assert_eq!(d.state(), Connect::Wait("allowlist: Deferring connection...\nqueue: you are number 2".into()));
        d.done("allowlist");
        assert!(d.waits_for("queue") && !d.waits_for("allowlist"));
        assert_eq!(d.state(), Connect::Wait("queue: you are number 2".into()));
        d.done("queue");
        assert_eq!(d.state(), Connect::Allow);
        d.reject("late", "not on the list");
        assert_eq!(d.state(), Connect::Deny("not on the list".into()));
    }

    #[test]
    fn a_canceled_event_refuses_with_the_kick_reason() {
        let mut d = Deferrals::default();
        assert_eq!(d.after_event(true), Connect::Deny(DEFAULT_REASON.into()));
        d.set_kick_reason("bad name");
        assert_eq!(d.after_event(true), Connect::Deny("bad name".into()));
        assert_eq!(d.after_event(false), Connect::Allow);
    }
}
