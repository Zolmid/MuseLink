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
        [command, file, approval] if command == "register" && approval == "--owner-approved" => {
            enroll::run(file).await
        }
        [command, ..] if command == "register" => {
            anyhow::bail!(
                "usage: muselink register <config.toml> --owner-approved (only after explicit consent to create and save a device key and submit the registration)"
            )
        }
        [command, file] if command == "daemon" => daemon::run(file).await,
        [command, file] if command == "recover" => daemon::recover(file).await,
        [command, ..] if command == "daemon" => {
            anyhow::bail!("usage: muselink daemon <config.toml>")
        }
        _ => tools::run(&args).await,
    }
}
