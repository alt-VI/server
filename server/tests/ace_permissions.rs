use std::collections::HashMap;
use vimp_server::script::{Out, Runtime};

#[test]
fn player_deny_overrides_license_group_allow_for_admin_commands() {
    let mut rt = Runtime::new(HashMap::new());
    rt.player_joined(7, "admin", "127.0.0.1:1", Some("0123456789abcdef"));
    assert!(rt.command("add_ace group.admin command allow", 0));
    assert!(rt.command("add_principal identifier.license:0123456789abcdef group.admin", 0));
    assert!(rt.command("add_ace player.7 command.kick deny", 0));
    rt.take_out();

    assert!(!rt.player_may(7, "command.kick"));
    assert!(rt.player_may(7, "command.ban"));
    assert!(rt.command("kick 8", 7));
    assert!(rt.take_out().iter().any(|out| matches!(out, Out::Admin { allowed: false, .. })));

    assert!(rt.command("remove_ace player.7 command.kick deny", 0));
    assert!(rt.player_may(7, "command.kick"));
    assert!(rt.command("kick 8", 7));
    assert!(rt.take_out().iter().any(|out| matches!(out, Out::Admin { allowed: true, .. })));
}
