mod command;
mod daemon;
mod inbox;
mod remote;
mod tools;

use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [command, file] if command == "daemon" => daemon::run(file).await,
        [command, file] if command == "recover" => daemon::recover(file).await,
        [command, ..] if command == "daemon" => {
            anyhow::bail!("usage: muselink daemon <config.toml>")
        }
        _ => tools::run(&args).await,
    }
}
