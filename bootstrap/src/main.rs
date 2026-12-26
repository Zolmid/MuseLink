//! Offline release staging and a strictly read-only bootstrap preview.
//! No entry point registers a device, unpacks an archive or runs a template.
mod release;

use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::{SigningKey, VerifyingKey};
use release::{Mode, Source, TARGETS, preview, runtime_target, stage};
use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

fn native_target() -> Option<&'static str> {
    runtime_target(env::consts::OS, env::consts::ARCH)
}

fn demo_target() -> &'static str {
    native_target().unwrap_or(TARGETS[0])
}

fn public_key(file: &str) -> Result<VerifyingKey> {
    let data = fs::read_to_string(file).context("Read independently trusted public key")?;
    let mut raw = [0; 32];
    hex::decode_to_slice(data.trim(), &mut raw).context("Expected Ed25519 public key in hex")?;
    Ok(VerifyingKey::from_bytes(&raw)?)
}

fn release_key(file: &str, root: &str) -> Result<SigningKey> {
    let meta = fs::symlink_metadata(file)?;
    ensure!(
        meta.is_file()
            && meta.permissions().mode() & 0o777 == 0o600
            && (64..=66).contains(&meta.len()),
        "Use a private regular 0600 file holding one hex-encoded 32-byte release seed"
    );
    let seed_path = fs::canonicalize(file)?;
    ensure!(
        !seed_path.starts_with(fs::canonicalize(root)?)
            && !seed_path.starts_with(env::current_dir()?.canonicalize()?),
        "The signing seed must be outside the project and public asset directories"
    );
    ensure!(
        fs::read_dir(root)?.next().is_none(),
        "Stage production assets into a clean, empty directory"
    );
    let seed = Zeroizing::new(fs::read_to_string(file)?);
    let mut raw = Zeroizing::new([0; 32]);
    hex::decode_to_slice(seed.trim(), &mut *raw)
        .map_err(|_| anyhow::anyhow!("Invalid signing seed"))?;
    Ok(SigningKey::from_bytes(&raw))
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let project = env::current_dir()?;
    let (origin, pin, mode, source, target) = match args.as_slice() {
        [command, origin, root] if command == "stage-demo" => {
            let mut raw = Zeroizing::new([0u8; 32]);
            getrandom::fill(&mut *raw).map_err(|_| anyhow::anyhow!("No random source"))?;
            let key = SigningKey::from_bytes(&raw);
            stage(Mode::Demo, origin, &project, Path::new(root), &key, now)?;
            println!("{}", hex::encode(key.verifying_key().as_bytes()));
            return Ok(());
        }
        [command, origin, seed, root] if command == "stage" => {
            let key = release_key(seed, root)?;
            stage(Mode::Release, origin, &project, Path::new(root), &key, now)?;
            println!("{}", hex::encode(key.verifying_key().as_bytes()));
            return Ok(());
        }
        [command, origin, pin] if command == "preview" => {
            let target = native_target()
                .context("MuseLink preview requires a Muse Linux x86_64 or ARM64 VM")?;
            (origin, pin, Mode::Release, Source::http()?, target)
        }
        [command, origin, pin, rest @ ..] if command == "preview-demo" && rest.len() <= 1 => {
            let target = rest.first().map(String::as_str).unwrap_or(demo_target());
            (origin, pin, Mode::Demo, Source::http()?, target)
        }
        [command, origin, pin, root, rest @ ..]
            if command == "preview-local" && rest.len() <= 1 =>
        {
            let target = match rest.first() {
                Some(t) => t.as_str(),
                None => demo_target(),
            };
            (
                origin,
                pin,
                Mode::Demo,
                Source::Disk(Path::new(root)),
                target,
            )
        }
        _ => bail!(
            "usage: muselink-bootstrap stage-demo http://127.0.0.1:PORT PUBLIC_DIR | stage https://HOST SEED_FILE PUBLIC_DIR | preview https://HOST PINNED_PUBLIC_KEY_FILE | preview-demo http://127.0.0.1:PORT DEMO_PUBLIC_KEY_FILE [linux-x86_64|linux-aarch64] | preview-local http://127.0.0.1:PORT DEMO_PUBLIC_KEY_FILE PUBLIC_DIR [linux-x86_64|linux-aarch64]"
        ),
    };
    let key = public_key(pin)?;
    let home = if mode == Mode::Demo && native_target().is_none() {
        "/home/muse".to_owned()
    } else {
        env::var("HOME").context("HOME is required for configuration preview")?
    };
    let report = preview(mode, origin, &source, &key, now, target, &home)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
