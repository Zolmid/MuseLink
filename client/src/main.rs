mod command;
mod daemon;
mod enroll;
mod inbox;
mod remote;
mod tools;

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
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
            anyhow::bail!("usage: muselink register <config.toml>")
        }
        [command, file] if command == "daemon" => daemon::run(file).await,
        [command, file] if command == "recover" => daemon::recover(file).await,
        [command, ..] if command == "daemon" => {
            anyhow::bail!("usage: muselink daemon <config.toml>")
        }
        _ => tools::run(&args).await,
    }
}
