//! Access control, with FiveM's rules (its ACE system), written from its documented behaviour.
//!
//! An entry (ACE) allows or denies a *principal* an *object*. Both are dotted names:
//! `add_ace group.admin command allow`. A principal may inherit from others
//! (`add_principal identifier.license:<key> group.admin`), and every principal inherits from
//! `builtin.everyone`. An entry on `a.b` covers `a.b.c`. One matching deny beats every allow.
//!
//! Who is who: a player is `player.<id>` and `identifier.<each identifier>`; the server's console
//! is `system.console`, allowed every `command`; a resource is `resource.<name>`.
//!
//! `identifier.vimp:<name>` is the name a player picks and `identifier.ip:<address>` is shared by everyone behind
//! one router: giving either a right gives it to whoever takes that name or address, so the console says so.

use std::collections::BTreeSet;

pub const EVERYONE: &str = "builtin.everyone";
pub const CONSOLE: &str = "system.console";

/// What the console says when a right is given to a principal anyone can take (see the top of this file).
fn weak_principal(principal: &str) -> Option<String> {
    let p = principal.to_ascii_lowercase();
    let kind = if p.starts_with("identifier.vimp:") {
        "a name, which any player can type"
    } else if p.starts_with("identifier.ip:") {
        "an address, which everyone on that network shares"
    } else {
        return None;
    };
    Some(format!(
        "warning: {principal} is {kind}: whoever has it gets this. Use identifier.license:<license> (see `players`)."
    ))
}

/// The console commands that change or show the lists.
pub const COMMANDS: &[&str] =
    &["add_ace", "remove_ace", "add_principal", "remove_principal", "test_ace", "list_aces", "list_principals"];

#[derive(Debug, Clone, PartialEq)]
struct Ace {
    principal: String,
    object: String,
    allow: bool,
}

#[derive(Debug, Clone)]
pub struct Acl {
    aces: Vec<Ace>,
    /// (child, parent)
    inherits: Vec<(String, String)>,
}

impl Default for Acl {
    fn default() -> Self {
        let mut a = Acl { aces: Vec::new(), inherits: Vec::new() };
        a.add_ace(CONSOLE, "command", true);
        a
    }
}

impl Acl {
    /// True if the entry is new (false: it was there already).
    pub fn add_ace(&mut self, principal: &str, object: &str, allow: bool) -> bool {
        let e = Ace { principal: principal.into(), object: object.into(), allow };
        if self.aces.contains(&e) {
            return false;
        }
        self.aces.push(e);
        true
    }

    pub fn remove_ace(&mut self, principal: &str, object: &str, allow: bool) {
        self.aces.retain(|e| !(e.principal == principal && e.object == object && e.allow == allow));
    }

    pub fn add_principal(&mut self, child: &str, parent: &str) {
        let e = (child.to_string(), parent.to_string());
        if !self.inherits.contains(&e) {
            self.inherits.push(e);
        }
    }

    pub fn remove_principal(&mut self, child: &str, parent: &str) {
        self.inherits.retain(|(c, p)| !(c == child && p == parent));
    }

    /// `principal`, everything it inherits from, and `builtin.everyone`.
    fn expand(&self, principal: &str) -> BTreeSet<String> {
        let mut set = BTreeSet::from([principal.to_string(), EVERYONE.to_string()]);
        let mut todo = vec![principal.to_string()];
        if principal != EVERYONE {
            todo.push(EVERYONE.to_string());
        }
        while let Some(p) = todo.pop() {
            for (c, parent) in &self.inherits {
                if *c == p && set.insert(parent.clone()) {
                    todo.push(parent.clone());
                }
            }
        }
        set
    }

    /// May `principal` use `object`? Allowed by an entry on the object or one of its parents
    /// (`a.b.c`, `a.b`, `a`), for the principal or one it inherits from, unless one of them denies.
    pub fn check(&self, principal: &str, object: &str) -> bool {
        self.check_any(&[principal], object)
    }

    /// Evaluate all principals together; a matching deny overrides every allow.
    pub fn check_any<S: AsRef<str>>(&self, principals: &[S], object: &str) -> bool {
        let who: BTreeSet<String> = principals.iter().flat_map(|p| self.expand(p.as_ref())).collect();
        let mut allowed = false;
        let mut obj = object;
        loop {
            for e in self.aces.iter().filter(|e| e.object == obj && who.contains(&e.principal)) {
                if !e.allow {
                    return false;
                }
                allowed = true;
            }
            match obj.rfind('.') {
                Some(i) => obj = &obj[..i],
                None => return allowed,
            }
        }
    }

    pub fn is_command(word: &str) -> bool {
        COMMANDS.contains(&word.to_ascii_lowercase().as_str())
    }

    /// Runs one of `COMMANDS` (`words[0]` is its name). The lines to print, or an error for the caller.
    pub fn command(&mut self, words: &[String]) -> Result<Vec<String>, String> {
        let w: Vec<&str> = words.iter().map(|s| s.as_str()).collect();
        let allow = |s: &str| match s.to_ascii_lowercase().as_str() {
            "allow" => Ok(true),
            "deny" => Ok(false),
            _ => Err(format!("{}: allow or deny, not {s}", w[0])),
        };
        match (w[0].to_ascii_lowercase().as_str(), w.len()) {
            ("add_ace", 4) => {
                let allowing = allow(w[3])?;
                self.add_ace(w[1], w[2], allowing);
                return Ok(weak_principal(w[1]).filter(|_| allowing).into_iter().collect());
            }
            ("remove_ace", 4) => self.remove_ace(w[1], w[2], allow(w[3])?),
            ("add_principal", 3) => {
                self.add_principal(w[1], w[2]);
                return Ok(weak_principal(w[1]).into_iter().collect());
            }
            ("remove_principal", 3) => self.remove_principal(w[1], w[2]),
            ("test_ace", 3) => return Ok(vec![format!("{} -> {} = {}", w[1], w[2], self.check(w[1], w[2]))]),
            ("list_aces", 1) => {
                return Ok(self
                    .aces
                    .iter()
                    .map(|e| format!("{} -> {} = {}", e.principal, e.object, if e.allow { "ALLOW" } else { "DENY" }))
                    .collect())
            }
            ("list_principals", 1) => return Ok(self.inherits.iter().map(|(c, p)| format!("{c} <- {p}")).collect()),
            ("add_ace" | "remove_ace", _) => return Err(format!("usage: {} <principal> <object> <allow|deny>", w[0])),
            ("add_principal" | "remove_principal", _) => return Err(format!("usage: {} <child> <parent>", w[0])),
            ("test_ace", _) => return Err("usage: test_ace <principal> <object>".into()),
            _ => return Err(format!("usage: {}", w[0])),
        }
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(a: &mut Acl, line: &str) -> Vec<String> {
        a.command(&line.split_whitespace().map(String::from).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn rights_by_name_or_address_are_warned_about() {
        let mut a = Acl::default();
        let w = cmd(&mut a, "add_principal identifier.vimp:Ana group.admin");
        assert!(w.len() == 1 && w[0].contains("any player can type"), "{w:?}");
        assert!(cmd(&mut a, "add_ace identifier.ip:1.2.3.4 command.kick allow")[0].contains("network shares"));
        assert!(cmd(&mut a, "add_ace identifier.ip:1.2.3.4 command.kick deny").is_empty(), "a deny takes nothing away from anyone");
        assert!(cmd(&mut a, "add_principal identifier.license:0123456789abcdef group.admin").is_empty());
    }

    #[test]
    fn parents_inheritance_and_deny() {
        let mut a = Acl::default();
        assert!(a.check(CONSOLE, "command.anything"));
        assert!(!a.check("player.1", "command.kick"));
        cmd(&mut a, "add_ace group.admin command allow");
        cmd(&mut a, "add_ace group.admin command.quit deny");
        cmd(&mut a, "add_principal group.owner group.admin");
        cmd(&mut a, "add_principal identifier.vimp:ana group.owner");
        // An entry on a parent object covers its children; inheritance goes through two levels.
        assert!(a.check("identifier.vimp:ana", "command.kick"));
        assert!(a.check("identifier.vimp:ana", "command"));
        // A deny beats the allow on the parent.
        assert!(!a.check("identifier.vimp:ana", "command.quit"));
        assert!(!a.check("identifier.vimp:eva", "command.kick"));
        // Not the other way: `command.kick` does not give `command`.
        cmd(&mut a, "add_ace group.mod command.kick allow");
        assert!(a.check("group.mod", "command.kick"));
        assert!(!a.check("group.mod", "command"));
        assert!(!a.check("group.mod", "command.kickall"));
        // Everyone.
        cmd(&mut a, "add_ace builtin.everyone command.help allow");
        assert!(a.check("player.9", "command.help"));
        // A deny for everyone reaches the admins too (FiveM: deny always wins).
        cmd(&mut a, "add_ace builtin.everyone vip deny");
        cmd(&mut a, "add_ace group.admin vip allow");
        assert!(!a.check("group.admin", "vip"));
        assert!(a.check_any(&["player.3", "identifier.vimp:ana"], "command.kick"));
        assert!(!a.check_any(&["player.3", "identifier.vimp:eva"], "command.kick"));
    }

    #[test]
    fn deny_on_any_principal_overrides_allows() {
        let mut a = Acl::default();
        a.add_ace("group.admin", "command", true);
        a.add_principal("identifier.license:abc", "group.admin");
        a.add_ace("player.3", "command.kick", false);
        for principals in [
            ["player.3", "identifier.license:abc"],
            ["identifier.license:abc", "player.3"],
        ] {
            assert!(!a.check_any(&principals, "command.kick"));
            assert!(a.check_any(&principals, "command.ban"));
        }
        a.remove_ace("player.3", "command.kick", false);
        assert!(a.check_any(&["player.3", "identifier.license:abc"], "command.kick"));
        assert!(!a.check_any::<&str>(&[], "command.kick"));
    }

    #[test]
    fn everyone_inherits_its_groups_for_other_principals() {
        let mut a = Acl::default();
        a.add_principal(EVERYONE, "group.shared");
        a.add_principal("group.shared", "group.parent");
        a.add_principal("group.parent", EVERYONE);
        a.add_ace("group.parent", "command.kick", false);
        a.add_ace("group.shared", "chat.send", true);
        a.add_ace("player.3", "command", true);
        assert!(!a.check_any(&["player.3", "identifier.license:abc"], "command.kick"));
        assert!(a.check_any(&["player.3"], "command.ban"));
        assert!(a.check("player.3", "chat.send"));
        assert!(a.check(EVERYONE, "chat.send"));
    }

    #[test]
    fn commands_list_and_remove() {
        let mut a = Acl::default();
        cmd(&mut a, "add_ace group.admin command allow");
        cmd(&mut a, "add_principal identifier.vimp:ana group.admin");
        assert_eq!(cmd(&mut a, "test_ace identifier.vimp:ana command.x"), vec!["identifier.vimp:ana -> command.x = true"]);
        assert!(cmd(&mut a, "list_aces").contains(&"group.admin -> command = ALLOW".to_string()));
        assert_eq!(cmd(&mut a, "list_principals"), vec!["identifier.vimp:ana <- group.admin"]);
        cmd(&mut a, "remove_principal identifier.vimp:ana group.admin");
        assert!(!a.check("identifier.vimp:ana", "command.x"));
        cmd(&mut a, "remove_ace group.admin command allow");
        assert!(!a.check("group.admin", "command.x"));
        assert!(a.command(&["add_ace".into(), "x".into()]).is_err());
        assert!(a.command(&["add_ace".into(), "a".into(), "b".into(), "maybe".into()]).is_err());
        assert!(Acl::is_command("ADD_ACE") && !Acl::is_command("ensure"));
    }
}
