//! The optional parts of VI:MP a server turns on by running a resource (the server decides).
//!
//! Chat, the player list, name tags and player blips are drawn by the client itself (native, in C++), but only
//! while the server runs a resource of that name, or one whose fxmanifest says `provide '<name>'`:
//!
//! | resource      | what every player gets                          |
//! |---------------|-------------------------------------------------|
//! | `chat`        | the text chat (and the server relays chat lines) |
//! | `playerlist`  | the player list                                 |
//! | `playernames` | name tags over the other players                |
//! | `playerblips` | a blip on every other player                    |
//!
//! The server tells the clients in the replicated convar [`CONVAR`]: the names with commas, or `none`. It is
//! sent to a player when they join and to everyone when a resource starts or stops. A server without a
//! server.cfg (no resources at all) says nothing, and everything stays on, as before resources decided.

pub const CONVAR: &str = "vimp_features";
pub const NAMES: [&str; 4] = ["chat", "playerlist", "playernames", "playerblips"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Features {
    pub chat: bool,
    pub playerlist: bool,
    pub playernames: bool,
    pub playerblips: bool,
}

impl Features {
    pub const ALL: Features = Features { chat: true, playerlist: true, playernames: true, playerblips: true };
    pub const NONE: Features = Features { chat: false, playerlist: false, playernames: false, playerblips: false };

    /// From the names of the started resources and what they `provide`.
    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Features {
        let mut f = Features::NONE;
        for n in names {
            match n {
                "chat" => f.chat = true,
                "playerlist" => f.playerlist = true,
                "playernames" => f.playernames = true,
                "playerblips" => f.playerblips = true,
                _ => {}
            }
        }
        f
    }

    fn flags(&self) -> [bool; 4] {
        [self.chat, self.playerlist, self.playernames, self.playerblips]
    }

    /// The value of [`CONVAR`]: `chat,playerlist`, or `none`.
    pub fn convar(&self) -> String {
        let on: Vec<&str> = NAMES.iter().zip(self.flags()).filter(|(_, on)| *on).map(|(n, _)| *n).collect();
        if on.is_empty() { "none".into() } else { on.join(",") }
    }
}

impl Default for Features {
    fn default() -> Self {
        Features::ALL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn features_come_from_resource_names() {
        let f = Features::from_names(["oxmysql", "chat", "my-blips", "playerblips"]);
        assert_eq!(f, Features { chat: true, playerlist: false, playernames: false, playerblips: true });
        assert_eq!(f.convar(), "chat,playerblips");
        assert_eq!(Features::from_names(["hello"]).convar(), "none");
        assert_eq!(Features::ALL.convar(), "chat,playerlist,playernames,playerblips");
    }
}
