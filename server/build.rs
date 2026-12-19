// vimp-server.exe's Windows resources: application manifest (asInvoker) and VERSIONINFO. See
// packaging/winres.rs.
include!("../packaging/winres.rs");

fn main() {
    winres::embed(winres::Exe { file: "vimp-server.exe", description: "VI:MP dedicated server", icon: None, gui: false });
}
