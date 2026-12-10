//! Main entry point for the mujina-miner daemon.

use clap::{Arg, ArgAction, Command};

use mujina_miner::{daemon::Daemon, env_help, job_source::bitcoin_ipc, tracing};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The daemon takes no positional arguments; clap is here to handle
    // --help (documenting the control environment variables), --version,
    // and --supported-core-versions (for the update script).
    let matches = Command::new("mujina-minerd")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Bitcoin ASIC mining daemon")
        .after_help(env_help::help_text())
        .arg(
            Arg::new("supported-core-versions")
                .long("supported-core-versions")
                .action(ArgAction::SetTrue)
                .help("Print the Bitcoin Core major versions this build can mine to over IPC, then exit"),
        )
        .get_matches();
    if matches.get_flag("supported-core-versions") {
        let v: Vec<String> = bitcoin_ipc::supported_core_versions()
            .iter()
            .map(u8::to_string)
            .collect();
        println!("{}", v.join(" "));
        return Ok(());
    }

    tracing::init();

    let daemon = Daemon::new();
    daemon.run().await
}
