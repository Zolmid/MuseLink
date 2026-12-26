mod command;
mod daemon;
mod enroll;
mod files;
mod http;
mod inbox;
mod language;
mod messages;
mod remote;
mod tools;

use anyhow::Result;
use messages::Msg;
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if let Some(reply) = error.downcast_ref::<serde_json::Value>() {
                eprintln!("{reply}");
            } else {
                eprintln!("{} {error:#}", Msg::Error.text());
            }
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [arg] if arg == "--version" || arg == "-V" => {
            println!("muselink {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        [command, file] if command == "register" => enroll::run(file, false).await,
        [command, file, approval] if command == "register" && approval == "--owner-approved" => {
            enroll::run(file, true).await
        }
        [command, ..] if command == "register" => {
            anyhow::bail!(
                "{} muselink register <config.toml> [--owner-approved]",
                Msg::Usage.text()
            )
        }
        [command, file] if command == "activation" => enroll::activation(file).await,
        [command, ..] if command == "activation" => {
            anyhow::bail!("{} muselink activation <config.toml>", Msg::Usage.text())
        }
        [command, file] if command == "daemon" => daemon::run(file).await,
        [command, file] if command == "recover" => daemon::recover(file).await,
        [command, ..] if command == "daemon" => {
            anyhow::bail!("{} muselink daemon <config.toml>", Msg::Usage.text())
        }
        _ => tools::run(&args).await,
    }
}
