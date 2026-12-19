//! What every game should show the same that is not anyone's entity: the clock and the weather (vimp_world), and the
//! explosions players' games report (EVENT_EXPLOSION), checked and told once.
//!
//! The clock (`vimp_time`): a time of day that runs at `vimp_time_scale` (the game's own pace: a game minute every 2
//! real seconds; 0 stands still), the real time (`real`: the server's UTC clock plus `vimp_time_utc_offset` hours),
//! or none (`off`: each game keeps its own). The weather (`vimp_weather`): one id, a list that changes every
//! `vimp_weather_cycle` minutes (in order, or at random by weight with `vimp_weather_random`), or none; a change
//! takes `vimp_weather_blend` seconds in the games. Every one of these may change while the server runs (SetConvar,
//! the console's worldtime, worldweather and worldscale). Games that said KIND_HELLO_WORLD are sent KIND_WORLD at
//! once, every WORLD_EVERY_MS and on each change. A resource that sets the time or weather itself
//! (vimp-timeweather, the trainer) wins in the games: they stop applying this while one does.

use vimp_proto::blob;

/// How often games are told the world again (they also correct a clock that drifted).
pub const WORLD_EVERY_MS: u64 = 30_000;
/// The game's own pace: a game minute lasts 2 real seconds.
pub const DEFAULT_MS_PER_MINUTE: u16 = 2_000;
/// The convars this reads (server.cfg, and SetConvar while it runs).
pub const CONVARS: &[&str] = &[
    "vimp_time",
    "vimp_time_scale",
    "vimp_time_utc_offset",
    "vimp_weather",
    "vimp_weather_cycle",
    "vimp_weather_random",
    "vimp_weather_blend",
];

/// An explosion reported within this of one told less than EXPLOSION_SAME_MS ago is the same one (two games that
/// both had it, or a report that came twice).
pub const EXPLOSION_SAME_M: f32 = 4.0;
pub const EXPLOSION_SAME_MS: u64 = 1_500;
/// The farthest from its reporter an explosion is taken (its game cannot see farther anyway).
pub const EXPLOSION_REACH_M: f32 = 400.0;
/// A player's explosions a second, and the burst (a car bomb chain, a minigun of grenades).
pub const EXPLOSION_RATE: f64 = 8.0;
pub const EXPLOSION_BURST: f64 = 16.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeMode {
    /// A time of day that runs at `ms_per_minute` (0: stands still).
    Fixed,
    /// The server's UTC clock plus the offset.
    Real,
    /// No clock: each game keeps its own.
    Off,
}

#[derive(Debug, Clone)]
struct Weather {
    name: String,
    hash: u32,
    weight: u32,
}

#[derive(Debug, Clone)]
pub struct Clock {
    pub mode: TimeMode,
    /// Fixed: minutes of the day at the server's clock 0, and the real ms a game minute lasts (0: stands still).
    start_minutes: f64,
    ms_per_minute: u16,
    /// Real: minutes added to UTC, and the unix time (ms) at the server's clock 0.
    utc_offset_min: i32,
    unix_ms_at_zero: u64,
    /// The weathers it picks from (one: it stays), the one now (0: each game keeps its own), and its id.
    list: Vec<Weather>,
    pub weather: u32,
    pub weather_name: String,
    /// The next change of weather (server ms; 0: none planned), how often (0: never), at random or in order.
    next_change: u64,
    pub cycle_ms: u64,
    pub random: bool,
    /// Picked by hand (worldweather <id>): the cycle stops until `worldweather auto`.
    pinned: bool,
    pub blend_s: u16,
    rng: u64,
}

impl Default for Clock {
    fn default() -> Self {
        let mut c = Clock {
            mode: TimeMode::Fixed,
            start_minutes: 12.0 * 60.0,
            ms_per_minute: DEFAULT_MS_PER_MINUTE,
            utc_offset_min: 0,
            unix_ms_at_zero: 0,
            list: Vec::new(),
            weather: 0,
            weather_name: String::new(),
            next_change: 0,
            cycle_ms: 30 * 60_000,
            random: false,
            pinned: false,
            blend_s: 30,
            rng: 0x9E37_79B9_7F4A_7C15,
        };
        let _ = c.set_weathers(0, "am_sunny");
        c
    }
}

impl Clock {
    /// "HH:MM" (or "HH"), else None.
    pub fn parse_time(s: &str) -> Option<(u8, u8)> {
        let mut it = s.trim().splitn(2, ':');
        let h: u8 = it.next()?.trim().parse().ok()?;
        let m: u8 = match it.next() {
            Some(m) => m.trim().parse().ok()?,
            None => 0,
        };
        (h < 24 && m < 60).then_some((h, m))
    }

    /// The unix time (ms) at the server's clock 0, for `real`.
    pub fn set_unix(&mut self, unix_ms_at_zero: u64) {
        self.unix_ms_at_zero = unix_ms_at_zero;
    }

    /// Sets the time of day it is at `now` (the server's clock, ms); a real or no clock becomes a running one.
    pub fn set_time(&mut self, now: u64, hour: u8, minute: u8) {
        self.mode = TimeMode::Fixed;
        let elapsed = self.elapsed_minutes(now);
        self.start_minutes = (f64::from(hour) * 60.0 + f64::from(minute) - elapsed).rem_euclid(24.0 * 60.0);
    }

    /// The pace from `now` on, keeping the time of day it is.
    pub fn set_scale(&mut self, now: u64, ms_per_minute: u16) {
        let current = if self.mode == TimeMode::Fixed { self.time(now) } else { None };
        self.ms_per_minute = ms_per_minute;
        if let Some((h, m, _)) = current {
            self.set_time(now, h, m);
        }
    }

    pub fn describe_scale(&self, ms_per_minute: u16) -> String {
        match self.mode {
            TimeMode::Off => format!("scale {ms_per_minute} ms saved for a fixed clock; the clock is off"),
            TimeMode::Real => format!("scale {ms_per_minute} ms saved for a fixed clock; the clock uses real time"),
            TimeMode::Fixed if ms_per_minute == 0 => "the clock stands still".into(),
            TimeMode::Fixed => format!("a game minute lasts {ms_per_minute} ms"),
        }
    }

    /// One weather ("am_sunny"), a list ("am_sunny:30, am_clouds:10, am_rain": id and how often, 1 if not said), or
    /// none ("", "none", "off": each game keeps its own). From `now` the cycle starts again; a hand pick ends.
    pub fn set_weathers(&mut self, now: u64, spec: &str) -> Result<(), String> {
        let spec = spec.trim().to_ascii_lowercase();
        let mut list = Vec::new();
        if !matches!(spec.as_str(), "" | "none" | "off") {
            for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                let (name, weight) = match part.split_once(':') {
                    Some((n, w)) => (n.trim(), w.trim().parse::<u32>().map_err(|_| format!("{part}: the weight is not a whole number"))?),
                    None => (part, 1),
                };
                if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(format!("{part} is not a weather id (such as am_sunny)"));
                }
                if weight > 0 {
                    list.push(Weather { name: name.to_string(), hash: crate::script::joaat(name), weight });
                }
            }
            if list.is_empty() {
                return Err("no weather with a weight above 0".into());
            }
        }
        self.list = list;
        self.pinned = false;
        match self.list.first().cloned() {
            None => {
                self.weather = 0;
                self.weather_name.clear();
            }
            Some(first) => {
                let w = if self.random { self.pick(None) } else { first };
                self.weather = w.hash;
                self.weather_name = w.name;
            }
        }
        self.plan(now);
        Ok(())
    }

    /// worldweather <id>: this one, and the cycle stops; "auto": the list's cycle again.
    pub fn pick_weather(&mut self, now: u64, name: &str) -> Result<(), String> {
        let name = name.trim().to_ascii_lowercase();
        if name == "auto" {
            self.pinned = false;
            self.plan(now);
            return Ok(());
        }
        if matches!(name.as_str(), "" | "none" | "off") {
            self.weather = 0;
            self.weather_name.clear();
            self.pinned = true;
            return Ok(());
        }
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!("{name} is not a weather id (such as am_sunny)"));
        }
        self.weather = crate::script::joaat(&name);
        self.weather_name = name;
        self.pinned = true;
        Ok(())
    }

    /// Whether the weather changes by itself.
    pub fn cycles(&self) -> bool {
        self.list.len() > 1 && self.cycle_ms > 0 && !self.pinned
    }

    fn plan(&mut self, now: u64) {
        self.next_change = if self.cycles() { now + self.cycle_ms } else { 0 };
    }

    /// The next weather: at random by weight (not the one now, when there is another), else the next in the list.
    fn pick(&mut self, now_hash: Option<u32>) -> Weather {
        if !self.random {
            let i = self.list.iter().position(|w| Some(w.hash) == now_hash).map_or(0, |i| (i + 1) % self.list.len());
            return self.list[i].clone();
        }
        let others: Vec<&Weather> = self.list.iter().filter(|w| Some(w.hash) != now_hash).collect();
        let from: Vec<&Weather> = if others.is_empty() { self.list.iter().collect() } else { others };
        let total: u64 = from.iter().map(|w| u64::from(w.weight)).sum();
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        let mut r = self.rng % total.max(1);
        for w in &from {
            if r < u64::from(w.weight) {
                return (*w).clone();
            }
            r -= u64::from(w.weight);
        }
        from[0].clone()
    }

    /// The weather's turn to change (the list's cycle): true when it did.
    pub fn step(&mut self, now: u64) -> bool {
        if self.next_change == 0 || now < self.next_change || !self.cycles() {
            return false;
        }
        let w = self.pick(Some(self.weather));
        self.weather = w.hash;
        self.weather_name = w.name;
        self.next_change = now + self.cycle_ms;
        true
    }

    /// A server.cfg or SetConvar value for one of CONVARS: what it says now (for the log), or why not.
    pub fn convar(&mut self, now: u64, name: &str, value: &str) -> Result<String, String> {
        let v = value.trim();
        match name {
            "vimp_time" => match v.to_ascii_lowercase().as_str() {
                "real" => {
                    self.mode = TimeMode::Real;
                    Ok("the real time".into())
                }
                "off" | "none" => {
                    self.mode = TimeMode::Off;
                    Ok("no clock: each game keeps its own".into())
                }
                _ => {
                    let (h, m) = Self::parse_time(v).ok_or_else(|| format!("vimp_time {v} is not HH:MM, real or off"))?;
                    self.set_time(now, h, m);
                    Ok(format!("{h:02}:{m:02}"))
                }
            },
            "vimp_time_scale" => {
                let ms = v.parse::<u16>().map_err(|_| format!("vimp_time_scale {v} is not the real ms a game minute lasts (2000; 0 stands still)"))?;
                self.set_scale(now, ms);
                Ok(self.describe_scale(ms))
            }
            "vimp_time_utc_offset" => {
                let h = v.parse::<f64>().ok().filter(|h| (-14.0..=14.0).contains(h)).ok_or_else(|| format!("vimp_time_utc_offset {v} is not hours from -14 to 14"))?;
                self.utc_offset_min = (h * 60.0).round() as i32;
                Ok(format!("real time is UTC{h:+}"))
            }
            "vimp_weather" => {
                self.set_weathers(now, v)?;
                Ok(self.describe())
            }
            "vimp_weather_cycle" => {
                let m = v.parse::<u64>().map_err(|_| format!("vimp_weather_cycle {v} is not minutes (0: never)"))?;
                self.cycle_ms = m * 60_000;
                self.plan(now);
                Ok(self.describe())
            }
            "vimp_weather_random" => {
                self.random = match v.to_ascii_lowercase().as_str() {
                    "on" | "1" | "true" | "yes" => true,
                    "off" | "0" | "false" | "no" => false,
                    _ => return Err(format!("vimp_weather_random {v} is not on or off")),
                };
                Ok(self.describe())
            }
            "vimp_weather_blend" => {
                self.blend_s = v.parse::<u16>().map_err(|_| format!("vimp_weather_blend {v} is not seconds"))?;
                Ok(format!("a change of weather takes {} s", self.blend_s))
            }
            _ => Err(format!("{name} is not a world convar")),
        }
    }

    /// The weather setting in words, for the log.
    pub fn describe(&self) -> String {
        match self.list.len() {
            0 if self.weather == 0 => "each game keeps its own weather".into(),
            _ if self.pinned || !self.cycles() => format!("the weather is {}", self.weather_name),
            n => format!(
                "the weather is {}, then one of {n} every {} min{}",
                self.weather_name,
                self.cycle_ms / 60_000,
                if self.random { " at random" } else { " in order" }
            ),
        }
    }

    fn elapsed_minutes(&self, now: u64) -> f64 {
        if self.ms_per_minute == 0 { 0.0 } else { now as f64 / f64::from(self.ms_per_minute) }
    }

    /// Hour, minute and second of the day at `now`; None with no clock.
    pub fn time(&self, now: u64) -> Option<(u8, u8, u8)> {
        let m = match self.mode {
            TimeMode::Off => return None,
            TimeMode::Real => {
                let ms = self.unix_ms_at_zero as i64 + now as i64 + i64::from(self.utc_offset_min) * 60_000;
                ms.rem_euclid(86_400_000) as f64 / 60_000.0
            }
            TimeMode::Fixed => (self.start_minutes + self.elapsed_minutes(now)).rem_euclid(24.0 * 60.0),
        };
        let whole = m.floor();
        Some(((whole / 60.0) as u8 % 24, (whole % 60.0) as u8, ((m - whole) * 60.0) as u8 % 60))
    }

    pub fn message(&self, now: u64) -> blob::World {
        let (hour, minute, second) = self.time(now).unwrap_or((0, 0, 0));
        let (frozen, ms_per_minute) = match self.mode {
            TimeMode::Real => (false, 60_000),
            _ => (self.ms_per_minute == 0, self.ms_per_minute),
        };
        blob::World {
            hour,
            minute,
            second,
            frozen,
            no_clock: self.mode == TimeMode::Off,
            ms_per_minute,
            weather: self.weather,
            blend_s: self.blend_s,
        }
    }
}

/// The explosions told lately, to tell each only once.
#[derive(Debug, Default)]
pub struct Explosions {
    recent: Vec<(u64, [f32; 3])>,
    pub told: u64,
    pub same: u64,
    pub refused: u64,
}

impl Explosions {
    /// Whether an explosion at `at`, reported by a player at `from`, is to be told: a real place near its reporter
    /// and not one told already. Counts what it decides.
    pub fn take(&mut self, now: u64, at: [f32; 3], from: Option<[f32; 3]>) -> bool {
        if !at.iter().all(|v| v.is_finite()) || from.is_some_and(|f| dist2(f, at) > EXPLOSION_REACH_M * EXPLOSION_REACH_M) {
            self.refused += 1;
            return false;
        }
        self.recent.retain(|(t, _)| now.saturating_sub(*t) < EXPLOSION_SAME_MS);
        if self.recent.iter().any(|(_, p)| dist2(*p, at) < EXPLOSION_SAME_M * EXPLOSION_SAME_M) {
            self.same += 1;
            return false;
        }
        self.recent.push((now, at));
        self.told += 1;
        true
    }
}

fn dist2(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_runs_at_the_games_pace_and_can_be_set() {
        let mut c = Clock::default();
        assert_eq!(c.time(0), Some((12, 0, 0)));
        assert_eq!(c.time(2_000), Some((12, 1, 0)));
        assert_eq!(c.time(1_000), Some((12, 0, 30)));
        assert_eq!(c.time(24 * 60 * 2_000), Some((12, 0, 0)), "a whole day later");
        c.set_time(10_000, 23, 59);
        assert_eq!(c.time(10_000), Some((23, 59, 0)));
        assert_eq!(c.time(12_000), Some((0, 0, 0)), "past midnight");
        c.set_scale(12_000, 0);
        assert_eq!(c.time(500_000), Some((0, 0, 0)), "stands still");
        assert!(c.message(500_000).frozen);
        assert_eq!(Clock::parse_time("7:05"), Some((7, 5)));
        assert_eq!(Clock::parse_time("18"), Some((18, 0)));
        assert_eq!(Clock::parse_time("24:00"), None);
        assert_eq!(Clock::parse_time("noon"), None);
        let m = Clock::default().message(2_000);
        assert_eq!((m.weather, m.blend_s, m.no_clock), (crate::script::joaat("am_sunny"), 30, false));
        assert_eq!(blob::read_world(&blob::world(&m)), Some(m));
        let mut short = blob::world(&m);
        short.truncate(10);
        assert_eq!(blob::read_world(&short).map(|w| w.blend_s), Some(0), "a 10-byte WORLD has no blend");
    }

    #[test]
    fn configured_day_lengths_and_runtime_scale_changes() {
        for (scale, day_minutes) in [(2000_u16, 48_u64), (4000, 96), (6000, 144)] {
            let mut c = Clock::default();
            c.convar(0, "vimp_time_scale", &scale.to_string()).unwrap();
            c.set_time(0, 23, 59);
            assert_eq!(c.time(u64::from(scale)), Some((0, 0, 0)));
            assert_eq!(c.time(day_minutes * 60_000 / 2), Some((11, 59, 0)));
            assert_eq!(c.time(day_minutes * 60_000), Some((23, 59, 0)));
            assert_eq!(c.message(0).ms_per_minute, scale);
        }

        let mut c = Clock::default();
        c.set_time(0, 23, 59);
        c.convar(1_000, "vimp_time_scale", "0").unwrap();
        assert_eq!(c.time(10_000), Some((23, 59, 0)));
        assert!(c.message(10_000).frozen);
        c.convar(10_000, "vimp_time_scale", "4000").unwrap();
        assert_eq!(c.time(14_000), Some((0, 0, 0)));
        assert!(!c.message(14_000).frozen);
        assert!(c.convar(14_000, "vimp_time_scale", "65536").is_err());
        assert!(c.convar(14_000, "vimp_time_scale", "-1").is_err());
        assert_eq!(c.message(14_000).ms_per_minute, 4000);
        c.convar(14_000, "vimp_time", "off").unwrap();
        let said = c.convar(14_000, "vimp_time_scale", "6000").unwrap();
        assert!(said.contains("clock is off"));
        assert_eq!(c.time(14_000), None);
        assert!(c.message(14_000).no_clock);
        c.convar(14_000, "vimp_time", "23:59").unwrap();
        assert_eq!(c.time(20_000), Some((0, 0, 0)));

        c.set_unix(0);
        c.convar(20_000, "vimp_time", "real").unwrap();
        let before = c.time(20_000);
        let said = c.convar(20_000, "vimp_time_scale", "0").unwrap();
        assert!(said.contains("clock uses real time"));
        assert_eq!(c.mode, TimeMode::Real);
        assert_eq!(c.time(20_000), before);
        assert_eq!(c.time(120_000), Some((0, 2, 0)));
        assert_eq!(c.message(120_000).ms_per_minute, 60_000);
        assert!(!c.message(120_000).frozen);
    }

    #[test]
    fn real_time_and_no_clock() {
        let mut c = Clock::default();
        // 2026-12-14 15:30:00 UTC at the server's clock 0.
        c.set_unix(1_797_262_200_000);
        assert_eq!(c.convar(0, "vimp_time", "real"), Ok("the real time".into()));
        assert_eq!(c.time(0), Some((15, 30, 0)));
        c.convar(0, "vimp_time_utc_offset", "-5").unwrap();
        assert_eq!(c.time(60_000), Some((10, 31, 0)), "Miami in winter, a minute later");
        assert_eq!(c.message(0).ms_per_minute, 60_000);
        c.convar(0, "vimp_time_utc_offset", "5.5").unwrap();
        assert_eq!(c.time(0), Some((21, 0, 0)));
        assert!(c.convar(0, "vimp_time_utc_offset", "20").is_err());
        c.convar(0, "vimp_time", "off").unwrap();
        assert_eq!(c.time(0), None);
        assert!(c.message(0).no_clock);
        c.convar(0, "vimp_time", "06:15").unwrap();
        assert_eq!(c.time(0), Some((6, 15, 0)));
        assert!(c.convar(0, "vimp_time", "noon").is_err());
    }

    #[test]
    fn a_list_of_weathers_changes_in_order_or_at_random() {
        let h = crate::script::joaat;
        let mut c = Clock::default();
        c.convar(0, "vimp_weather_cycle", "10").unwrap();
        c.convar(0, "vimp_weather", "am_sunny, am_clouds, am_rain").unwrap();
        assert_eq!(c.weather, h("am_sunny"));
        assert!(!c.step(599_999));
        assert!(c.step(600_000));
        assert_eq!(c.weather_name, "am_clouds");
        assert!(c.step(1_200_000));
        assert!(c.step(1_800_000));
        assert_eq!(c.weather_name, "am_sunny", "in order, round again");
        // Picked by hand: it stays until auto.
        c.pick_weather(1_800_000, "am_thunder").unwrap();
        assert!(!c.step(10_000_000));
        assert_eq!(c.weather_name, "am_thunder");
        c.pick_weather(10_000_000, "auto").unwrap();
        assert!(c.step(10_600_000));
        // At random, by weight, never the same twice in a row.
        c.convar(0, "vimp_weather_random", "on").unwrap();
        c.convar(0, "vimp_weather", "am_sunny:30, am_rain:1").unwrap();
        let mut rain = 0;
        for k in 1..=40u64 {
            let before = c.weather;
            assert!(c.step(k * 600_000));
            assert_ne!(c.weather, before);
            rain += usize::from(c.weather == h("am_rain"));
        }
        assert_eq!(rain, 20, "two weathers, never the same twice: they alternate");
        // One weather: it never changes; none: each game keeps its own.
        c.convar(0, "vimp_weather", "am_fog").unwrap();
        assert!(!c.cycles() && !c.step(100_000_000));
        c.convar(0, "vimp_weather", "none").unwrap();
        assert_eq!(c.weather, 0);
        assert!(c.convar(0, "vimp_weather", "am sunny").is_err());
        assert!(c.convar(0, "vimp_weather", "am_sunny:x").is_err());
        assert_eq!(c.convar(0, "vimp_weather_blend", "5"), Ok("a change of weather takes 5 s".into()));
    }

    #[test]
    fn an_explosion_is_told_once_and_only_near_its_reporter() {
        let mut e = Explosions::default();
        let me = Some([0.0, 0.0, 0.0]);
        assert!(e.take(0, [10.0, 0.0, 0.0], me));
        assert!(!e.take(100, [11.0, 1.0, 0.0], Some([20.0, 0.0, 0.0])), "another game had the same one");
        assert!(e.take(100, [30.0, 0.0, 0.0], me), "another place");
        assert!(e.take(2_000, [10.0, 0.0, 0.0], me), "the same place, later: a new one");
        assert!(!e.take(2_000, [1000.0, 0.0, 0.0], me), "too far from its reporter");
        assert!(!e.take(2_000, [f32::NAN, 0.0, 0.0], me));
        assert_eq!((e.told, e.same, e.refused), (3, 1, 2));
    }
}
