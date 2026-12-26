//! Disposable fixture archives test the discovery protocol only. The release
//! check in docs/bootstrap.md separately verifies the Linux build artifact.
use anyhow::{Context, Result, ensure};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::{TempDir, tempdir};

const ORIGIN: &str = "http://127.0.0.1:18876";
const TOOL: &str = env!("CARGO_BIN_EXE_muselink-bootstrap");

fn package_fixture(root: &Path, target: &str, machine: u16) -> Result<()> {
    let prefix = format!("MuseLink-0.2.1-{target}");
    let output = fs::File::create(root.join(format!("dist/{prefix}.tar.gz")))?;
    let gzip = flate2::write::GzEncoder::new(output, flate2::Compression::fast());
    let mut tar = tar::Builder::new(gzip);
    let mut header = tar::Header::new_gnu();
    let mut bytes = [0u8; 64];
    bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
    bytes[18..20].copy_from_slice(&machine.to_le_bytes());
    header.set_size(bytes.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    tar.append_data(&mut header, format!("{prefix}/muselink"), &bytes[..])?;
    tar.into_inner()?.finish()?;
    Ok(())
}

struct Fixture {
    project: TempDir,
    public: PathBuf,
    pin: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn create() -> Result<Self> {
        let project = tempdir()?;
        let root = project.path();
        let public = root.join("public");
        let pin = root.join("pin");
        let home = root.join("new Muse");
        for dir in ["dist", "docs", "bootstrap/templates", "new Muse"] {
            fs::create_dir_all(root.join(dir))?;
        }
        let real = Path::new(env!("CARGO_MANIFEST_DIR"));
        for name in ["daemon.toml", "hook.sh", "mcp.json", "muselink.service"] {
            fs::copy(
                real.join("templates").join(name),
                root.join("bootstrap/templates").join(name),
            )?;
        }
        fs::copy(
            real.join("../docs/bootstrap.md"),
            root.join("docs/bootstrap.md"),
        )?;
        package_fixture(root, "linux-x86_64", 62)?;
        package_fixture(root, "linux-aarch64", 183)?;
        let output = Command::new(TOOL)
            .current_dir(root)
            .args(["stage-demo", ORIGIN])
            .arg(&public)
            .output()?;
        ensure!(
            output.status.success(),
            "staging failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        fs::write(&pin, output.stdout)?;
        Ok(Self {
            project,
            public,
            pin,
            home,
        })
    }

    fn run(&self, extra: &[&str]) -> Result<Output> {
        Ok(Command::new(TOOL)
            .current_dir(self.project.path())
            .env("HOME", &self.home)
            .args(["preview-local", ORIGIN])
            .arg(&self.pin)
            .arg(&self.public)
            .args(extra)
            .output()?)
    }
    fn manifest(&self) -> PathBuf {
        self.public.join(".well-known/muselink.json")
    }
    fn signature(&self) -> PathBuf {
        self.public.join(".well-known/muselink.json.sig")
    }

    fn reject(&self) -> Result<()> {
        let out = self.run(&[])?;
        ensure!(
            !out.status.success() && out.stdout.is_empty(),
            "unsafe preview"
        );
        ensure!(
            fs::read_dir(&self.home)?.next().is_none(),
            "preview changed HOME"
        );
        Ok(())
    }
}

#[test]
fn fresh_runtime_verifies_every_asset_and_never_installs() -> Result<()> {
    let f = Fixture::create()?;
    let default = if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "linux-aarch64"
    } else {
        "linux-x86_64"
    };
    for (args, target) in [
        (&[][..], default),
        (&["linux-x86_64"][..], "linux-x86_64"),
        (&["linux-aarch64"][..], "linux-aarch64"),
    ] {
        let output = f.run(args)?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(report["status"], "preview_only");
        assert_eq!(report["mode"], "demo");
        assert_eq!(report["target"], target);
        assert_eq!(
            report["package"],
            format!("/releases/0.2.1/MuseLink-0.2.1-{target}.tar.gz")
        );
        assert_eq!(report["verified_files"].as_array().unwrap().len(), 7);
        assert_eq!(report["actions_performed"], json!([]));
        for field in ["owner_approval_required", "owner_approval_required_zh_cn"] {
            let decisions = report[field].as_array().unwrap();
            assert_eq!(decisions.len(), 7);
            assert!(
                decisions
                    .iter()
                    .all(|item| !item.as_str().unwrap().is_empty())
            );
        }
        let templates = &report["templates"];
        let config: toml::Value = toml::from_str(templates["daemon_toml"].as_str().unwrap())?;
        assert_eq!(config["server"].as_str(), Some("ws://127.0.0.1:18876"));
        assert!(config.get("groups").is_none());
        assert_eq!(
            templates["mcp"]["mcpServers"]["muselink"]["command"],
            if cfg!(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            )) {
                f.home.join(".local/bin/muselink")
            } else {
                PathBuf::from("/home/muse/.local/bin/muselink")
            }
            .to_str()
            .unwrap()
        );
        assert!(templates["systemd_user"].is_string());
        assert!(templates["hook_sh"].as_str().unwrap().contains("wake_only"));
        assert!(fs::read_dir(&f.home)?.next().is_none());
    }
    for option in [
        "--install",
        "--approve",
        "--register-hook",
        "unknown-platform",
        "macos-arm64",
    ] {
        let output = f.run(&[option])?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    assert!(fs::read_dir(&f.home)?.next().is_none());
    Ok(())
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
#[test]
fn production_preview_stops_before_network_on_non_muse_platform() -> Result<()> {
    let out = Command::new(TOOL)
        .args(["preview", "https://invalid.example", "no-pin"])
        .output()?;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8(out.stderr)?.contains("Muse Linux x86_64 or ARM64 VM"));
    Ok(())
}

#[test]
fn missing_or_wrong_architecture_cannot_be_signed() -> Result<()> {
    let f = Fixture::create()?;
    let root = f.project.path();
    for (target, machine) in [("linux-aarch64", 62), ("linux-x86_64", 183)] {
        let dest = root.join("must-stay-empty");
        let reject = || -> Result<()> {
            let output = Command::new(TOOL)
                .current_dir(root)
                .args(["stage-demo", ORIGIN])
                .arg(&dest)
                .output()?;
            ensure!(
                !output.status.success() && output.stdout.is_empty() && !dest.exists(),
                "Invalid release was staged"
            );
            Ok(())
        };
        let archive = root.join(format!("dist/MuseLink-0.2.1-{target}.tar.gz"));
        fs::remove_file(archive)?;
        reject()?;
        package_fixture(root, target, machine)?;
        reject()?;
        package_fixture(root, target, if machine == 62 { 183 } else { 62 })?;
    }
    Ok(())
}

#[test]
fn wrong_independent_key_changed_manifest_or_missing_signature_stop_before_preview() -> Result<()> {
    let f = Fixture::create()?;
    let good = fs::read(&f.pin)?;
    fs::write(
        &f.pin,
        hex::encode(SigningKey::from_bytes(&[3; 32]).verifying_key().to_bytes()),
    )?;
    f.reject()?;
    fs::write(&f.pin, good)?;
    let raw = fs::read(f.manifest())?;
    fs::write(f.manifest(), &raw[..raw.len() - 1])?;
    f.reject()?;
    fs::write(f.manifest(), raw)?;
    fs::remove_file(f.signature())?;
    f.reject()
}

#[test]
fn tampering_linux_archive_template_or_guide_is_fatal() -> Result<()> {
    let f = Fixture::create()?;
    let manifest: Value = serde_json::from_slice(&fs::read(f.manifest())?)?;
    for item in manifest["files"].as_array().unwrap() {
        let path = f
            .public
            .join(item["path"].as_str().unwrap().trim_start_matches('/'));
        let original = fs::read(&path)?;
        let mut changed = original.clone();
        changed[0] ^= 1;
        fs::write(&path, changed)?;
        f.reject()?;
        fs::write(path, original)?;
    }
    Ok(())
}

#[test]
fn even_valid_signatures_cannot_override_origin_lifetime_or_compatibility() -> Result<()> {
    let f = Fixture::create()?;
    let key = SigningKey::from_bytes(&[5; 32]);
    fs::write(&f.pin, hex::encode(key.verifying_key().to_bytes()))?;
    let original: Value = serde_json::from_slice(&fs::read(f.manifest())?)?;
    for (pointer, substitution) in [
        ("/expires_at", json!(1)),
        ("/issued_at", json!(u64::MAX)),
        ("/client_min", json!("1.0.0")),
        ("/client_max_exclusive", json!("0.2.1")),
        ("/socket_protocol", json!("0.3")),
        ("/version", json!("0.2.0")),
        ("/guide", json!("/other/guide.md")),
        ("/service_origin", json!("http://127.0.0.1:19999")),
        ("/websocket", json!("wss://other.example")),
        ("/files/0/path", json!("https://other.example/guide")),
        ("/files/1/path", json!("/../outside")),
        ("/files/5/target", json!("macos-arm64")),
        ("/files/6/target", json!("linux-x86_64")),
        (
            "/files/6/path",
            json!("/releases/0.2.1/MuseLink-0.2.1-linux-x86_64.tar.gz"),
        ),
        ("/capabilities/0", json!("unsupported")),
        ("/mode", json!("release")),
    ] {
        let mut changed = original.clone();
        changed["public_key_sha256"] = json!(hex::encode(<sha2::Sha256 as sha2::Digest>::digest(
            key.verifying_key().to_bytes()
        )));
        *changed.pointer_mut(pointer).context("missing pointer")? = substitution;
        if pointer == "/version" {
            changed["guide"] = json!("/releases/0.2.0/bootstrap.md");
        }
        let raw = serde_json::to_vec(&changed)?;
        fs::write(f.signature(), key.sign(&raw).to_bytes())?;
        fs::write(f.manifest(), raw)?;
        f.reject()?;
        if pointer == "/version" {
            let out = f.run(&[])?;
            assert!(String::from_utf8_lossy(&out.stderr).contains("Incompatible MuseLink release"));
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires independently installed OpenSSL 3+, Bash, jq and xxd"]
fn guide_verifies_a_disposable_release_without_running_downloads() -> Result<()> {
    // Exercise the printed guide verbatim, replacing only its two download
    // inputs and the transfer function. This test has no network dependency.
    let f = Fixture::create()?;
    let private = tempdir()?;
    let seed = private.path().join("test-seed");
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("no random source"))?;
    fs::write(&seed, hex::encode(bytes))?;
    fs::set_permissions(&seed, fs::Permissions::from_mode(0o600))?;
    let release = f.project.path().join("release");
    fs::create_dir(&release)?;
    let stage = Command::new(TOOL)
        .current_dir(f.project.path())
        .args(["stage", "https://chat.example.org"])
        .arg(&seed)
        .arg(&release)
        .output()?;
    ensure!(
        stage.status.success(),
        "{}",
        String::from_utf8_lossy(&stage.stderr)
    );
    fs::write(&f.pin, stage.stdout)?;
    let guide = fs::read_to_string(f.project.path().join("docs/bootstrap.md"))?;
    let body = guide
        .split_once("```bash\n")
        .context("missing Bash section")?
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    let (start, rest) = body.split_once("fetch() {").unwrap();
    let (_, end) = rest.split_once("\n}\n").unwrap();
    let script = format!(
        "{}fetch() {{ cp \"$RELEASE$1\" \"$2\"; }}\n{}",
        start
            .replace("pin=/trusted/release.pub", "pin=$PIN")
            .replace(
                "service=https://muselink.zolmid.com",
                "service=https://chat.example.org"
            ),
        end
    );
    let output = Command::new("bash")
        .args(["-c", &script])
        .env("RELEASE", &release)
        .env("PIN", &f.pin)
        .env("TMPDIR", f.project.path())
        .output()?;
    ensure!(
        output.status.success(),
        "OpenSSL guide failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
#[ignore = "simulates Muse hook runtime with Bash and jq"]
fn hook_silences_empty_batches_and_preserves_wake_receipt() -> Result<()> {
    let f = Fixture::create()?;
    let runtime = f.project.path().join("runtime");
    fs::write(
        &runtime,
        "silent() { echo silent; exit 0; }\nwake() { printf '%s' \"$2\"; exit 0; }\n",
    )?;
    let daemon = f.home.join(".local/bin/muselink");
    fs::create_dir_all(daemon.parent().unwrap())?;
    fs::write(
        &daemon,
        r#"#!/usr/bin/env bash
read -r line
[[ "$1" = request && "$line" = '{"op":"pull","limit":50,"wake_only":true,"with_receipt":true}' ]] || exit 1
printf '%s\n' "$FIXTURE"
"#,
    )?;
    fs::set_permissions(&daemon, fs::Permissions::from_mode(0o700))?;
    for payload in [
        r#"{"messages":[],"count":0}"#,
        r#"{"op":"error","code":"offline"}"#,
        r#"{"messages":[{}],"count":1}"#,
        r#"{"messages":[{"msg_id":"event","kind":"system","text":"中文"}],"count":1,"receipt":"batch"}"#,
    ] {
        let cmd = Command::new("bash")
            .arg(f.project.path().join("bootstrap/templates/hook.sh"))
            .env("HATCH_HOOK_RUNTIME", &runtime)
            .env("HOME", &f.home)
            .env("FIXTURE", payload)
            .output()?;
        ensure!(
            cmd.status.success(),
            "{}",
            String::from_utf8_lossy(&cmd.stderr)
        );
        assert_eq!(
            String::from_utf8(cmd.stdout)?.trim(),
            if payload.contains("batch") {
                payload
            } else {
                "silent"
            }
        );
    }
    Ok(())
}
