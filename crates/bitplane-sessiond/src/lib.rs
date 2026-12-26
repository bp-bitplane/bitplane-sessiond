pub mod adjutant;
pub mod agent;
pub mod autostart;
pub mod build;
pub mod client;
pub mod config_file;
pub mod connection;
pub mod dev;
pub mod env;
pub mod fs;
pub mod git;
pub mod git_cli;
pub mod job;
pub mod lifecycle;
pub mod module;
pub mod paths;
pub mod pidfile;
pub mod plane;
pub mod probe;
pub mod process;
pub mod server;
pub mod session;
pub mod settings;
pub mod state_file;
pub mod status;
pub mod stdio;
pub mod watch;

pub const DAEMON_NAME: &str = "bitplane-sessiond";
pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

/// What `version` prints, one JSON line: who this binary is and the
/// protocol range it speaks.
pub fn version_line() -> String {
    serde_json::to_string(&bitplane_protocol::subcommand::VersionLine {
        name: DAEMON_NAME.into(),
        version: DAEMON_VERSION.into(),
        protocol_version: bitplane_protocol::PROTOCOL_VERSION,
        min_protocol_version: bitplane_protocol::MIN_PROTOCOL_VERSION,
    })
    .expect("protocol types serialize")
}
