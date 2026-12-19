//! The server's own commands to put players out: `kick`, `ban`, `unban`, `banlist`. From the
//! console, or from a player or a resource with ACE `command.<name>` (script.rs checks it). A
//! resource that registers a command of one of these names takes its place.

use crate::Core;

pub const COMMANDS: &[&str] = &["kick", "ban", "unban", "banlist", "worldtime", "worldweather", "worldscale", "license_links", "license_link", "license_unlink"];

/// Runs `words` (the command and its arguments) for `by`; the lines to answer with.
pub fn run(core: &mut Core, words: &[String], by: &str) -> Vec<String> {
    let args = &words[1.min(words.len())..];
    let player = |core: &Core, a: &String| a.parse::<u16>().ok().filter(|&id| core.known_name(id).is_some());
    match words.first().map(|w| w.to_ascii_lowercase()).as_deref() {
        // vimp_world: the clock and weather every game shows.
        Some("worldtime") => {
            let Some((h, m)) = args.first().and_then(|a| crate::world::Clock::parse_time(a)) else {
                let now = match core.clock.time(core.now()) {
                    Some((h, m, _)) => format!("it is {h:02}:{m:02}"),
                    None => "no clock now".into(),
                };
                return vec![format!("usage: worldtime HH:MM ({now}); vimp_time real or off in server.cfg or SetConvar")];
            };
            core.set_world_time(h, m);
            vec![format!("the time is {h:02}:{m:02} in every game")]
        }
        Some("worldweather") => {
            let Some(w) = args.first() else {
                return vec![format!("usage: worldweather <id, such as am_sunny or am_rain> | none | auto (now: {})", core.clock.describe())];
            };
            match core.set_world_weather(w) {
                Ok(()) => vec![core.clock.describe()],
                Err(e) => vec![e],
            }
        }
        Some("worldscale") => {
            let Some(ms) = args.first().and_then(|a| a.parse::<u16>().ok()) else {
                return vec!["usage: worldscale <real ms a game minute lasts; 2000 the game's own, 0 stands still>".into()];
            };
            core.set_world_scale(ms);
            vec![core.clock.describe_scale(ms)]
        }
        Some("kick") => {
            let Some(first) = args.first() else { return vec!["usage: kick <id> [reason]".into()] };
            let Some(id) = player(core, first) else { return vec![format!("no player {first}")] };
            let name = core.known_name(id).unwrap_or_default().to_string();
            core.kick(id, &args[1..].join(" "));
            vec![format!("kicked {name} (id {id})")]
        }
        Some("ban") => {
            let Some(target) = args.first() else { return vec!["usage: ban <id|identifier> [minutes] [reason]  (0 minutes: permanent)".into()] };
            // The word after the target is the minutes when it is a whole number.
            let minutes = args.get(1).and_then(|m| m.parse::<u64>().ok());
            let reason = args[(1 + usize::from(minutes.is_some())).min(args.len())..].join(" ");
            let done = match player(core, target) {
                Some(id) => core.ban_player(id, minutes, &reason, by),
                None if target.contains(':') => core.ban_identifier(target, minutes, &reason, by),
                None => None,
            };
            let Some((ban, saved)) = done else { return vec![format!("no player {target}")] };
            let who = if ban.name.is_empty() { ban.identifiers.join(" ") } else { ban.name.clone() };
            let mut out = vec![format!("banned {who} {} (#{})", ban.until(), ban.id)];
            if let Err(e) = saved {
                out.push(e);
            } else if !core.bans().kept() {
                out.push("kept until the server stops: start it with --cfg to keep bans in bans.json".into());
            }
            out
        }
        Some("unban") => {
            let Some(what) = args.first() else { return vec!["usage: unban <identifier|#n>  (see banlist)".into()] };
            match core.unban(what) {
                Ok(0) => vec![format!("{what} is not banned")],
                Ok(n) => vec![format!("lifted {n} ban(s)")],
                Err(e) => vec![e],
            }
        }
        Some("banlist") => {
            let now = core.unix_time();
            let bans = core.bans().active(now);
            if bans.is_empty() {
                return vec!["no bans".into()];
            }
            bans.iter()
                .map(|b| format!("#{} {} [{}] {}, by {}: {}", b.id, b.name, b.identifiers.join(" "), b.until(), b.by, b.reason))
                .collect()
        }
        // Per-server keys (keys.rs, docs/SERVER-KEYS.md).
        Some("license_links") => {
            let rows = core.links().list();
            if rows.is_empty() {
                return vec!["no license is linked to a server key".into()];
            }
            let mut out: Vec<String> =
                rows.iter().map(|(k, l)| format!("license:{} <- server key license:{k} (since {})", l.license, crate::bans::utc(l.since))).collect();
            out.push(format!("{} link(s)", rows.len()));
            out
        }
        Some("license_link") => {
            let (Some(now_has), Some(give)) = (args.first(), args.get(1)) else {
                return vec!["usage: license_link <license the player has now> <license to give back>".into()];
            };
            let now = core.unix_time();
            match core.links_mut().link(now_has, give, now) {
                Ok(l) => vec![l],
                Err(e) => vec![e],
            }
        }
        Some("license_unlink") => {
            let Some(what) = args.first() else { return vec!["usage: license_unlink <license>  (see license_links)".into()] };
            match core.links_mut().unlink(what) {
                Ok(0) => vec![format!("{what} is not linked to a server key")],
                Ok(n) => vec![format!("unlinked {n}: that license may come in with its install's key again")],
                Err(e) => vec![e],
            }
        }
        _ => vec![format!("unknown command: {}", words.join(" "))],
    }
}
