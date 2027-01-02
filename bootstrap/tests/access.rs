//! Offline release discovery, installation and upgrade tests. Synthetic
//! executable bytes identify the selected architecture and are never run.
use anyhow::{Context, Result, ensure};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::{TempDir, tempdir};

const ORIGIN: &str = "http://127.0.0.1:18876";
const TOOL: &str = env!("CARGO_BIN_EXE_muselink-bootstrap");

type Member = (&'static str, Vec<u8>);

// Include the real documentation and templates. Only the machine-specific
// executable is synthetic. CI separately launches both packaged clients.
fn members(machine: u16) -> Result<Vec<Member>> {
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for name in include_str!("../package-files.txt").lines() {
        let data = match name {
            "muselink" => {
                let mut bytes = vec![0u8; 64];
                bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
                bytes[18..20].copy_from_slice(&machine.to_le_bytes());
                bytes
            }
            "LICENSE" => fs::read(project.join(name))?,
            "config.example.toml" => fs::read(project.join("client").join(name))?,
            n if n.ends_with(".md") => fs::read(project.join("docs").join(n))?,
            _ => fs::read(project.join("bootstrap/templates").join(name))?,
        };
        files.push((name, data));
    }
    Ok(files)
}

fn add_checksums(files: &mut Vec<Member>) {
    let mut sums = String::new();
    for (name, data) in files.iter() {
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(data)));
    }
    files.push(("SHA256SUMS", sums.into_bytes()));
}

fn write_package(root: &Path, target: &str, files: &[Member]) -> Result<()> {
    write_archive(&root.join("dist"), env!("CARGO_PKG_VERSION"), target, files)
}

fn write_archive(dir: &Path, version: &str, target: &str, files: &[Member]) -> Result<()> {
    let prefix = format!("MuseLink-{version}-{target}");
    let output = fs::File::create(dir.join(format!("{prefix}.tar.gz")))?;
    let gzip = flate2::write::GzEncoder::new(output, flate2::Compression::fast());
    let mut tar = tar::Builder::new(gzip);
    for (name, data) in files {
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(if *name == "muselink" { 0o755 } else { 0o644 });
        header.set_cksum();
        tar.append_data(&mut header, format!("{prefix}/{name}"), &data[..])?;
    }
    tar.into_inner()?.finish()?;
    Ok(())
}

fn package_fixture(root: &Path, target: &str, machine: u16) -> Result<()> {
    let mut files = members(machine)?;
    add_checksums(&mut files);
    write_package(root, target, &files)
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

    fn resign(&self, manifest: &mut Value) -> Result<()> {
        let key = SigningKey::from_bytes(&[5; 32]);
        fs::write(&self.pin, hex::encode(key.verifying_key().to_bytes()))?;
        manifest["public_key_sha256"] =
            json!(hex::encode(Sha256::digest(key.verifying_key().to_bytes())));
        let raw = serde_json::to_vec(manifest)?;
        fs::write(self.signature(), key.sign(&raw).to_bytes())?;
        fs::write(self.manifest(), raw)?;
        Ok(())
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

fn assert_plan(report: &Value, manifest: &Path) -> Result<()> {
    assert_eq!(report["status"], "preview_only");
    assert_eq!(report["next_action"], "apply_requires_owner_approval");
    assert_eq!(
        report["manifest_sha256"],
        hex::encode(Sha256::digest(fs::read(manifest)?))
    );
    assert_eq!(report["actions_performed"], json!([]));
    assert_eq!(
        report["planned_actions"],
        json!(["install_client", "configure_daemon", "prepare_mcp"])
    );
    assert_eq!(
        report["optional_actions"],
        json!([
            "pair_device",
            "save_device_key",
            "enable_service",
            "register_hook",
            "connect_mcp"
        ])
    );
    for field in ["guide", "templates", "install_after_owner_approval"] {
        assert!(report.get(field).is_none(), "embedded {field}");
    }
    for name in ["directory_sync", "enrollment_watch"] {
        assert!(
            report["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c == name)
        );
    }
    Ok(())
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
        assert_plan(&report, &f.manifest())?;
        assert_eq!(report["mode"], "demo");
        assert_eq!(report["target"], target);
        assert_eq!(
            report["package"],
            format!(
                "/releases/{0}/MuseLink-{0}-{target}.tar.gz",
                env!("CARGO_PKG_VERSION")
            )
        );
        assert_eq!(report["verified_files"].as_array().unwrap().len(), 7);
        assert_eq!(report["service_origin"], ORIGIN);
        assert_eq!(report["websocket"], "ws://127.0.0.1:18876");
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
        let archive = root.join(format!(
            "dist/MuseLink-{}-{target}.tar.gz",
            env!("CARGO_PKG_VERSION")
        ));
        fs::remove_file(archive)?;
        reject()?;
        package_fixture(root, target, machine)?;
        reject()?;
        package_fixture(root, target, if machine == 62 { 183 } else { 62 })?;
    }
    Ok(())
}

#[test]
fn incomplete_or_inconsistent_packages_fail_staging_and_preview() -> Result<()> {
    for (target, machine, selected) in [
        ("linux-x86_64", 62, "linux-aarch64"),
        ("linux-aarch64", 183, "linux-x86_64"),
    ] {
        let f = Fixture::create()?;
        let root = f.project.path();
        let dest = root.join("must-stay-empty");
        let manifest: Value = serde_json::from_slice(&fs::read(f.manifest())?)?;
        let check = |files: &[Member], reason: &str| -> Result<()> {
            write_package(root, target, files)?;
            let stage = Command::new(TOOL)
                .current_dir(root)
                .args(["stage-demo", ORIGIN])
                .arg(&dest)
                .output()?;
            ensure!(!stage.status.success() && stage.stdout.is_empty() && !dest.exists());
            ensure!(
                String::from_utf8_lossy(&stage.stderr).contains(reason),
                "stage: {reason}"
            );

            // Model an inconsistent build signed by an older publisher. Even
            // the package for the *other* architecture must pass every check.
            let mut signed = manifest.clone();
            let file = signed["files"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|file| file["target"] == target)
                .unwrap();
            let data = fs::read(root.join("dist").join(file["name"].as_str().unwrap()))?;
            file["bytes"] = json!(data.len());
            file["sha256"] = json!(hex::encode(Sha256::digest(&data)));
            fs::write(
                f.public
                    .join(file["path"].as_str().unwrap().trim_start_matches('/')),
                data,
            )?;
            f.resign(&mut signed)?;
            let preview = f.run(&[selected])?;
            ensure!(!preview.status.success() && preview.stdout.is_empty());
            ensure!(
                String::from_utf8_lossy(&preview.stderr).contains(reason),
                "preview: {reason}"
            );
            ensure!(fs::read_dir(&f.home)?.next().is_none());
            Ok(())
        };
        let original = members(machine)?;
        let mut files = original.clone();
        files.retain(|(name, _)| *name != "client-install.zh-CN.md");
        add_checksums(&mut files);
        check(&files, "Missing client-install.zh-CN.md")?;

        let mut files = original.clone();
        check(&files, "Incorrect package checksums")?;
        add_checksums(&mut files);
        files[0].1.push(1);
        check(&files, "Incorrect package checksums")?;
        files.push(("unexpected", vec![1]));
        check(&files, "Unexpected package file")?;

        for name in [
            "bootstrap.md",
            "daemon.toml",
            "mcp.json",
            "hook.sh",
            "muselink.service",
        ] {
            let mut files = original.clone();
            files
                .iter_mut()
                .find(|(n, _)| *n == name)
                .unwrap()
                .1
                .push(b'\n');
            add_checksums(&mut files);
            check(&files, &format!("disagrees with standalone {name}"))?;
        }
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
    let original: Value = serde_json::from_slice(&fs::read(f.manifest())?)?;
    for (pointer, substitution) in [
        ("/expires_at", json!(1)),
        ("/issued_at", json!(u64::MAX)),
        ("/client_min", json!("1.0.0")),
        ("/client_max_exclusive", json!(env!("CARGO_PKG_VERSION"))),
        ("/socket_protocol", json!("0.3")),
        ("/version", json!("0.2.0")),
        ("/guide", json!("/other/guide.md")),
        ("/service_origin", json!("http://127.0.0.1:19999")),
        ("/websocket", json!("wss://other.example")),
        ("/files/0/path", json!("https://other.example/guide")),
        ("/files/1/path", json!("/../outside")),
        ("/files/5/target", json!("macos-arm64")),
        ("/files/6/target", json!("linux-x86_64")),
        ("/files/6/path", original["files"][5]["path"].clone()),
        ("/capabilities/0", json!("unsupported")),
        ("/file_limits/chunk_size_bytes", json!(0)),
        ("/file_limits/max_parts", json!(1)),
        ("/file_limits/max_download_concurrency", json!(0)),
        ("/mode", json!("release")),
    ] {
        let mut changed = original.clone();
        *changed.pointer_mut(pointer).context("missing pointer")? = substitution;
        if pointer == "/version" {
            changed["guide"] = json!("/releases/0.2.0/bootstrap.md");
        }
        f.resign(&mut changed)?;
        f.reject()?;
        if pointer == "/version" {
            let out = f.run(&[])?;
            assert!(String::from_utf8_lossy(&out.stderr).contains("Incompatible MuseLink release"));
        }
    }
    Ok(())
}

// Serve a prior release with distinct binary bytes and versioned paths, signed
// by the same local key as the release produced by the staging command.
fn previous_release(current: &Path, prior: &Path, key: &SigningKey) -> Result<()> {
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(current.join(".well-known/muselink.json"))?)?;
    let version = "0.2.0";
    let dir = prior.join("releases").join(version);
    fs::create_dir_all(&dir)?;
    manifest["version"] = json!(version);
    manifest["client_min"] = json!(version);
    manifest["guide"] = json!(format!("/releases/{version}/bootstrap.md"));
    for file in manifest["files"].as_array_mut().unwrap() {
        let name = if let Some(target) = file["target"].as_str() {
            let mut files = members(match target {
                "linux-x86_64" => 62,
                "linux-aarch64" => 183,
                _ => anyhow::bail!("unexpected target"),
            })?;
            files
                .iter_mut()
                .find(|(n, _)| *n == "muselink")
                .unwrap()
                .1
                .push(1);
            add_checksums(&mut files);
            write_archive(&dir, version, target, &files)?;
            format!("MuseLink-{version}-{target}.tar.gz")
        } else {
            let name = file["name"].as_str().unwrap();
            let source = current.join(file["path"].as_str().unwrap().trim_start_matches('/'));
            fs::copy(source, dir.join(name))?;
            name.to_owned()
        };
        let data = fs::read(dir.join(&name))?;
        file["name"] = json!(name);
        file["path"] = json!(format!("/releases/{version}/{name}"));
        file["bytes"] = json!(data.len());
        file["sha256"] = json!(hex::encode(Sha256::digest(data)));
    }
    fs::create_dir(prior.join(".well-known"))?;
    let raw = serde_json::to_vec(&manifest)?;
    fs::write(
        prior.join(".well-known/muselink.json.sig"),
        key.sign(&raw).to_bytes(),
    )?;
    fs::write(prior.join(".well-known/muselink.json"), raw)?;
    Ok(())
}

// Use the signed local fixture for downloads. On macOS the test host supplies
// the equivalents of the Linux directory lock and no-follow rename.
fn offline_installer() -> Result<String> {
    let script = include_str!("../../scripts/install.sh");
    let (start, rest) = script
        .split_once("\nfetch() {\n")
        .context("installer fetch")?;
    let (_, end) = rest.split_once("\n}\n").context("end of installer fetch")?;
    let mut patched = String::new();
    for line in start.lines() {
        patched.push_str(match line {
            "service=https://muselink.zolmid.com" => "service=https://chat.example.org",
            s if s.starts_with("pub=") => "pub=$PIN",
            s if s.starts_with(r#"[[ "$(uname -s)" == Linux ]]"#) => ":",
            r#"arch="$(uname -m)""# => "arch=$ARCH",
            _ => line,
        });
        patched.push('\n');
    }
    // The VM has access only to discovery and its own architecture's package.
    patched.push_str(
        r#"fetch() {
    case "$1" in
        /.well-known/muselink.json|/.well-known/muselink.json.sig|/releases/*-linux-"$ARCH".tar.gz)
            cp "$RELEASE$1" "$2" ;;
        *) fail "Unexpected download $1" "Unexpected download $1" ;;
    esac
}
"#,
    );
    #[cfg(target_os = "macos")]
    patched.push_str(
        r#"flock() { perl -e 'flock(STDIN, 2) or die "flock: $!"' <&9; }
mv() {
    if [[ "$1" == -Tf ]]; then command mv -fh "$2" "$3"
    else command mv "$@"; fi
}
"#,
    );
    // The fixtures contain ELF headers only. Exercise the real failure path
    // with a simulated loader while CI starts both packaged executables.
    patched.push_str(
        r#"fixture_client() {
    [[ -x "$1" && "$2" == --version && ! -f "$HOME/no-loader" ]] || return 127
    printf 'muselink %s\n' "$version"
}
"#,
    );
    patched.push_str(&end.replace(
        r#""$stage/release/muselink" --version"#,
        r#"fixture_client "$stage/release/muselink" --version"#,
    ));
    Ok(patched)
}

// Model the VM's command set even on hosts where xxd happens to be installed.
fn installer_path(root: &Path) -> Result<PathBuf> {
    let tools = root.join("tools");
    fs::create_dir(&tools)?;
    let path = std::env::var_os("PATH").context("missing PATH")?;
    for tool in [
        "bash",
        "mktemp",
        "rm",
        "cat",
        "uname",
        "curl",
        "jq",
        "openssl",
        "tar",
        "gzip",
        "awk",
        "od",
        "cmp",
        "readlink",
        "dirname",
        "basename",
        "cp",
        "wc",
        "tr",
        "sha256sum",
        "shasum",
        "sed",
        "mkdir",
        "chmod",
        "mv",
        "install",
        "ln",
        "flock",
        "perl",
    ] {
        if let Some(exe) = std::env::split_paths(&path)
            .map(|dir| dir.join(tool))
            .find(|file| file.is_file())
        {
            std::os::unix::fs::symlink(exe, tools.join(tool))?;
        }
    }
    Ok(tools)
}

#[test]
fn installer_suggests_tcp_permission_only_for_initial_connection_failures() -> Result<()> {
    let home = tempdir()?;
    let vm = home.path().join("vm.sh");
    // Both the launcher and its embedded updater source this offline VM fixture.
    fs::write(
        &vm,
        r#"
uname() { if [[ $1 == -s ]]; then echo Linux; else echo x86_64; fi; }
jq() { return 99; }
openssl() { return 99; }
curl() {
    [[ " $* " == *" --write-out %{http_code}:%{num_connects} "* ]] || return 99
    echo "curl: ($RC)" >&2
    printf '%s' "$STATUS"
    return "$RC"
}
"#,
    )?;
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/install.sh");
    let en = "Settings → Permissions → Direct Network Protocols → Other TCP Connections";
    let zh = "设置 → 权限 → 直接网络协议 → 其他 TCP 连接";
    for (rc, status, lang, hint) in [
        (7, "000:0", "en", Some(en)),
        (7, "000:0", "zh-CN", Some(zh)),
        (28, "000:0", "en", Some(en)),
        (28, "000:0", "zh-CN", Some(zh)),
        (28, "000:1", "en", None),
        (22, "403:1", "zh-CN", None),
        (60, "000:0", "en", None),
    ] {
        let out = Command::new("bash")
            .arg(&script)
            .env("BASH_ENV", &vm)
            .env("HOME", home.path())
            .env("MUSELINK_LANG", lang)
            .env("STATUS", status)
            .env("RC", rc.to_string())
            .output()?;
        let error = String::from_utf8(out.stderr)?;
        assert_eq!(out.status.code(), Some(rc), "{error}");
        assert!(out.stdout.is_empty());
        let diagnostic = format!("curl: ({rc})\n");
        let extra = error
            .strip_prefix(&diagnostic)
            .context("missing curl error")?;
        match hint {
            Some(path) => assert!(extra.contains(path), "{error}"),
            None => assert!(extra.is_empty(), "{error}"),
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires OpenSSL 3+, Bash, jq, od and tar"]
fn installer_checks_signed_updates_and_preserves_existing_state() -> Result<()> {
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
    let pin = String::from_utf8(stage.stdout)?;
    let prior = f.project.path().join("prior");
    previous_release(&release, &prior, &SigningKey::from_bytes(&bytes))?;
    // A valid signature alone does not make a guide from before owner-approved
    // setup usable. Reject that manifest before downloading its archive.
    let incompatible = f.project.path().join("incompatible");
    fs::create_dir_all(incompatible.join(".well-known"))?;
    let mut legacy: Value =
        serde_json::from_slice(&fs::read(prior.join(".well-known/muselink.json"))?)?;
    legacy["capabilities"]
        .as_array_mut()
        .unwrap()
        .retain(|c| c != "owner_approved_setup");
    let raw = serde_json::to_vec(&legacy)?;
    let incompatible_digest = hex::encode(Sha256::digest(&raw));
    fs::write(
        incompatible.join(".well-known/muselink.json.sig"),
        SigningKey::from_bytes(&bytes).sign(&raw).to_bytes(),
    )?;
    fs::write(incompatible.join(".well-known/muselink.json"), raw)?;
    let installer = f.project.path().join("install.sh");
    fs::write(&installer, offline_installer()?)?;
    let tools = installer_path(f.project.path())?;
    let version = env!("CARGO_PKG_VERSION");

    for (arch, machine) in [("x86_64", 62u16), ("aarch64", 183)] {
        let home = f.home.join(arch);
        fs::create_dir(&home)?;
        let root = home.join(".local/lib/muselink");
        let bin = home.join(".local/bin/muselink");
        let update = home.join(".local/bin/muselink-update");
        let config = home.join(".config/muselink/config.toml");
        let run = |source: &Path, script: &Path, args: &[&str]| -> Result<Output> {
            Ok(Command::new("bash")
                .arg(script)
                .args(args)
                .env("HOME", &home)
                .env("TMPDIR", f.project.path())
                .env("PATH", &tools)
                .env("MUSELINK_LANG", "en")
                .env("RELEASE", source)
                .env("PIN", pin.trim())
                .env("ARCH", arch)
                .output()?)
        };
        let report = |out: Output| -> Result<Value> {
            ensure!(
                out.status.success(),
                "installer: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(serde_json::from_slice(&out.stdout)?)
        };
        let reject = |out: Output, reason: &str| -> Result<()> {
            ensure!(!out.status.success() && out.stdout.is_empty());
            ensure!(
                String::from_utf8_lossy(&out.stderr).contains(reason),
                "expected {reason}, got {}",
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(())
        };
        let check = ["--check"];
        for args in [
            &check[..],
            &["--preview"],
            &["--owner-approved", &incompatible_digest],
        ] {
            reject(
                run(&incompatible, &installer, args)?,
                "incompatible release",
            )?;
        }
        assert!(fs::read_dir(&home)?.next().is_none());
        let initial = report(run(&prior, &installer, &check)?)?;
        assert_eq!(
            initial,
            json!({"status":"untracked","installed":null,"available":"0.2.0"})
        );
        assert!(fs::read_dir(&home)?.next().is_none());
        let plan = report(run(&prior, &installer, &[])?)?;
        assert_plan(&plan, &prior.join(".well-known/muselink.json"))?;
        assert_eq!(plan["target"], format!("linux-{arch}"));
        assert_eq!(plan["websocket"], "wss://chat.example.org");
        let approved = [
            "--owner-approved",
            plan["manifest_sha256"].as_str().unwrap(),
        ];
        reject(run(&prior, &installer, &["--owner-approved"])?, "Usage")?;
        reject(run(&release, &installer, &approved)?, "Release changed")?;
        assert!(fs::read_dir(&home)?.next().is_none());
        let first = report(run(&prior, &installer, &approved)?)?;
        assert_eq!(
            first,
            json!({"status":"installed","installed":"0.2.0","available":"0.2.0"})
        );
        assert_eq!(fs::read_link(root.join("current"))?, Path::new("0.2.0"));
        let old_binary = fs::read(&bin)?;
        assert_eq!(old_binary[18..20], machine.to_le_bytes());
        let toml: toml::Value = toml::from_str(&fs::read_to_string(&config)?)?;
        assert_eq!(toml["server"].as_str(), Some("wss://chat.example.org"));
        assert_eq!(config.metadata()?.permissions().mode() & 0o777, 0o600);
        assert!(!home.join(".config/muselink/device.token").exists());
        let mcp: Value = serde_json::from_slice(&fs::read(root.join("current/mcp.local.json"))?)?;
        assert_eq!(
            mcp["mcpServers"]["muselink"]["command"],
            bin.to_str().unwrap()
        );
        let rendered = root.join("current/mcp.local.json");
        assert_eq!(
            mcp["mcpServers"]["muselink"]["env"],
            json!({"MUSELINK_CONFIG":"~/.config/muselink/config.toml"})
        );
        fs::remove_file(&rendered)?;
        let repair = report(run(&prior, &update, &["--preview"])?)?;
        assert!(!rendered.exists());
        assert_eq!(repair, plan);
        assert_eq!(
            report(run(&prior, &update, &approved)?)?["status"],
            "current"
        );
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(&rendered)?)?, mcp);

        let state = [
            (
                config,
                "server = 'wss://chat.example.org'\ntoken_file = '~/.config/muselink/device.token'\nsocket_path = '~/.local/share/muselink/custom socket.sock'\n",
            ),
            (home.join(".config/muselink/device.token"), "device"),
            (home.join(".config/muselink/device.token.enroll"), "binding"),
            (home.join(".local/share/muselink/inbox.sqlite3"), "queue"),
        ];
        for (path, data) in &state {
            fs::write(path, data)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        fs::write(&rendered, b"{}")?;
        assert_eq!(
            report(run(&prior, &installer, &approved)?)?["status"],
            "current"
        );
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(&rendered)?)?, mcp);
        assert_eq!(report(run(&prior, &update, &check)?)?["status"], "current");
        let sig = release.join(".well-known/muselink.json.sig");
        let valid = fs::read(&sig)?;
        fs::write(&sig, [0u8; 64])?;
        for args in [&check[..], &[]] {
            reject(run(&release, &update, args)?, "Invalid release signature")?;
        }
        fs::write(&sig, valid)?;
        let next = report(run(&release, &update, &check)?)?;
        assert_eq!(
            next,
            json!({"status":"update_available","installed":"0.2.0","available":version})
        );
        assert_eq!(fs::read(&bin)?, old_binary);
        assert!(!root.join(version).exists());

        let preview = report(run(&release, &update, &["--preview"])?)?;
        assert_plan(&preview, &release.join(".well-known/muselink.json"))?;
        assert_eq!(preview["version"], version);
        assert_eq!(preview["file_limits"]["resumable"], true);
        assert_eq!(fs::read(&bin)?, old_binary);
        assert!(!root.join(version).exists());
        reject(run(&release, &update, &approved)?, "Release changed")?;
        let approved = [
            "--owner-approved",
            preview["manifest_sha256"].as_str().unwrap(),
        ];
        // An unavailable updater destination must not activate a partial release.
        let saved = update.with_extension("saved");
        fs::rename(&update, &saved)?;
        fs::create_dir(&update)?;
        reject(
            run(&release, &installer, &approved)?,
            "Unexpected updater directory",
        )?;
        assert_eq!(fs::read_link(root.join("current"))?, Path::new("0.2.0"));
        assert_eq!(fs::read(&bin)?, old_binary);
        fs::remove_dir(&update)?;
        fs::rename(&saved, &update)?;
        let blocked = home.join("no-loader");
        fs::write(&blocked, [])?;
        let updater = fs::read(&update)?;
        reject(
            run(&release, &installer, &approved)?,
            "Cannot start MuseLink",
        )?;
        assert_eq!(fs::read_link(root.join("current"))?, Path::new("0.2.0"));
        assert_eq!(fs::read(&bin)?, old_binary);
        assert_eq!(fs::read(&update)?, updater);
        assert!(!root.join(version).exists());
        fs::remove_file(blocked)?;
        let upgraded = report(run(&release, &update, &approved)?)?;
        assert_eq!(
            upgraded,
            json!({"status":"upgraded","installed":version,"available":version})
        );
        assert_eq!(
            report(run(&release, &update, &check)?)?["status"],
            "current"
        );
        for args in [&check[..], &[]] {
            reject(run(&prior, &update, args)?, "Older release 0.2.0")?;
        }
        assert_eq!(fs::read_link(root.join("current"))?, Path::new(version));
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(&rendered)?)?, mcp);
        assert_eq!(fs::read(root.join("0.2.0/muselink"))?, old_binary);
        let new_binary = fs::read(&bin)?;
        assert_eq!(new_binary, old_binary[..old_binary.len() - 1]);
        for (path, data) in &state {
            assert_eq!(fs::read_to_string(path)?, *data);
            assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        }
    }
    Ok(())
}

#[test]
#[ignore = "simulates Muse hook runtime with Bash and jq"]
fn hook_silences_empty_batches_and_preserves_wake_receipt() -> Result<()> {
    let f = Fixture::create()?;
    let runtime = f.project.path().join("runtime");
    fs::write(
        &runtime,
        "silent() { echo silent; exit 0; }\nwake() { printf '%s\\n%s' \"$1\" \"$2\"; exit 0; }\n",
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
    let one = r#"{"messages":[{"msg_id":"event","kind":"system","text":"中文"}],"count":1,"receipt":"batch"}"#;
    let two = r#"{"messages":[{"msg_id":"a"},{"msg_id":"b"}],"count":2,"receipt":"pair"}"#;
    let update = json!({
        "msg_id":"release", "kind":"system", "scope":"personal",
        "subtype":"client_update", "version":"0.3.10",
        "manifest_url":"https://example.org/.well-known/muselink.json",
        "guide_url":"https://example.org/SKILL.md", "text":"A new client is available"
    });
    let notice = json!({"messages":[update],"count":1,"receipt":"update"}).to_string();
    let mut prior = update.clone();
    prior["msg_id"] = json!("prior");
    prior["version"] = json!("0.3.9");
    let mixed = json!({
        "messages":[{"msg_id":"chat","text":"你好"},update,prior], "count":3, "receipt":"mixed"
    })
    .to_string();
    let mut group = update.clone();
    group["scope"] = json!("group");
    let group = json!({"messages":[group],"count":1,"receipt":"group"}).to_string();
    let mut invalid = update;
    invalid["version"] = json!("1.0.0\nextra");
    let invalid = json!({"messages":[invalid],"count":1,"receipt":"other"}).to_string();
    for (locale, payload, title) in [
        ("en", r#"{"messages":[],"count":0}"#, None),
        ("zh-CN", r#"{"op":"error","code":"offline"}"#, None),
        ("en", r#"{"messages":[{}],"count":1}"#, None),
        ("en", one, Some("MuseLink · 1 new message")),
        ("fr", two, Some("MuseLink · 2 new messages")),
        ("zh_CN.UTF-8", one, Some("MuseLink 共有 1 条新消息")),
        ("zh-Hans", two, Some("MuseLink 共有 2 条新消息")),
        ("en", &notice, Some("MuseLink 0.3.10 is available")),
        ("zh-CN", &notice, Some("MuseLink 新版本 0.3.10 已发布")),
        ("en", &mixed, Some("MuseLink 0.3.10 is available")),
        ("zh-CN", &mixed, Some("MuseLink 新版本 0.3.10 已发布")),
        ("en", &group, Some("MuseLink · 1 new message")),
        ("zh", &invalid, Some("MuseLink 共有 1 条新消息")),
    ] {
        let cmd = Command::new("bash")
            .arg(f.project.path().join("bootstrap/templates/hook.sh"))
            .env("HATCH_HOOK_RUNTIME", &runtime)
            .env("MUSELINK_LANG", locale)
            .env("LC_ALL", "C")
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
            title
                .map(|text| format!("{text}\n{payload}"))
                .unwrap_or_else(|| "silent".into())
        );
    }
    Ok(())
}
