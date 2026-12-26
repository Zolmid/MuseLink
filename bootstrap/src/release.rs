use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use reqwest::{Url, blocking::Client, redirect::Policy};
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::Path,
    time::Duration,
};

const MANIFEST: &str = "/.well-known/muselink.json";
const SIGNATURE: &str = "/.well-known/muselink.json.sig";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DOMAIN: &str = "MuseLink.release.v1";
const DAY: u64 = 86_400;
// The packaging script uses this same list, in checksum order.
const PACKAGE_FILES: &str = include_str!("../package-files.txt");
pub const TARGETS: [&str; 2] = ["linux-x86_64", "linux-aarch64"];
pub fn runtime_target(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some(TARGETS[0]),
        ("linux", "aarch64") => Some(TARGETS[1]),
        _ => None,
    }
}
const CAPABILITIES: [&str; 20] = [
    "groups",
    "personal_inbox",
    "history",
    "mentions",
    "quotes",
    "private_connection_handoff",
    "receipt_ack",
    "owner_approved_enrollment",
    "private_connection_by_name",
    "target_membership_epoch",
    "muse_self_naming",
    "invitation_channels",
    "locale_en",
    "locale_zh_cn",
    "client_update",
    "group_numbers",
    "independent_group_approval",
    "file_transfers",
    "owner_approved_setup",
    "small_group_countdown",
];
const DOCUMENTS: [(&str, &str); 5] = [
    ("bootstrap.md", "docs/bootstrap.md"),
    ("daemon.toml", "bootstrap/templates/daemon.toml"),
    ("mcp.json", "bootstrap/templates/mcp.json"),
    ("hook.sh", "bootstrap/templates/hook.sh"),
    ("muselink.service", "bootstrap/templates/muselink.service"),
];

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Demo,
    Release,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRecord {
    name: String,
    path: String,
    target: Option<String>,
    bytes: u64,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    domain: String,
    mode: Mode,
    version: String,
    issued_at: u64,
    expires_at: u64,
    service_origin: String,
    websocket: String,
    socket_protocol: String,
    command_protocol: String,
    client_min: String,
    client_max_exclusive: String,
    capabilities: Vec<String>,
    file_limits: Value,
    guide: String,
    files: Vec<FileRecord>,
    signature_algorithm: String,
    signature_path: String,
    public_key_sha256: String,
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn websocket(mode: Mode, origin: &str) -> Result<String> {
    let url = Url::parse(origin)?;
    ensure!(
        url.origin().ascii_serialization() == origin,
        "Expected a canonical origin without a path, credentials, query or fragment"
    );
    match mode {
        Mode::Demo => ensure!(
            url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some(),
            "Demo staging and preview are limited to a numeric IPv4 loopback port"
        ),
        Mode::Release => ensure!(
            url.scheme() == "https" && url.domain().is_some(),
            "Release service must have an HTTPS domain"
        ),
    }
    Ok(origin.replacen("http", "ws", 1))
}

fn package(target: &str) -> String {
    format!("MuseLink-{VERSION}-{target}.tar.gz")
}

// Inspect in memory only. Never extract or execute a release while verifying.
// A filename and a signature alone cannot catch a packaging mix-up.
fn verify_package(data: &[u8], target: &str, assets: &[FileRecord]) -> Result<()> {
    let machine: u16 = match target {
        "linux-x86_64" => 62,
        "linux-aarch64" => 183,
        _ => bail!("Unsupported Linux target"),
    };
    let prefix = format!("MuseLink-{VERSION}-{target}/");
    let decoder = flate2::read::GzDecoder::new(data);
    let mut archive = tar::Archive::new(decoder.take(80 * 1024 * 1024));
    let mut hashes: BTreeMap<_, Option<String>> =
        PACKAGE_FILES.lines().map(|name| (name, None)).collect();
    let mut sums = None;
    // Fixed, short paths never need extension records. Stream the executable
    // directly into the hash and keep only a bounded checksum table in memory.
    for entry in archive.entries()?.raw(true) {
        let mut entry = entry?;
        let path = entry.path_bytes();
        let name = std::str::from_utf8(&path)?
            .strip_prefix(&prefix)
            .context("Unexpected package directory")?;
        let executable = name == "muselink";
        ensure!(
            entry.header().entry_type().is_file()
                && entry.size() > 0
                && entry.header().mode()? == if executable { 0o755 } else { 0o644 },
            "Unexpected package file type, size or mode for {target}"
        );
        if name == "SHA256SUMS" {
            ensure!(sums.is_none(), "Duplicate package checksums");
            sums = Some(bounded(entry, 16 * 1024)?);
            continue;
        }
        let hash = hashes.get_mut(name).context("Unexpected package file")?;
        ensure!(hash.is_none(), "Duplicate package file");
        let mut hasher = Sha256::new();
        let mut remaining = entry.size();
        if executable {
            let mut ident = [0u8; 20];
            entry.read_exact(&mut ident)?;
            ensure!(
                &ident[..6] == b"\x7fELF\x02\x01"
                    && u16::from_le_bytes([ident[18], ident[19]]) == machine,
                "Client architecture does not match {target}"
            );
            hasher.update(ident);
            remaining -= ident.len() as u64;
        }
        ensure!(
            std::io::copy(&mut entry, &mut hasher)? == remaining,
            "Incomplete package file"
        );
        *hash = Some(hex::encode(hasher.finalize()));
    }
    let mut expected = String::new();
    for name in PACKAGE_FILES.lines() {
        let hash = hashes[name]
            .as_deref()
            .with_context(|| format!("Missing {name} in {target}"))?;
        expected.push_str(&format!("{hash}  {name}\n"));
    }
    ensure!(
        sums.as_deref() == Some(expected.as_bytes()),
        "Incorrect package checksums for {target}"
    );
    for (name, _) in DOCUMENTS {
        let asset = assets
            .iter()
            .find(|asset| asset.name == name)
            .context("Missing standalone release document")?;
        ensure!(
            hashes.get(name).and_then(Option::as_ref) == Some(&asset.sha256),
            "Package {target} disagrees with standalone {name}"
        );
    }
    Ok(())
}
fn path(name: &str) -> String {
    format!("/releases/{VERSION}/{name}")
}

// The signed path is checked against our fixed allowlist before it can
// influence a file open or URL. Never follow redirects or unpack downloads.
fn inputs() -> Vec<(String, String, Option<String>)> {
    DOCUMENTS
        .into_iter()
        .map(|(name, src)| (name.to_owned(), src.to_owned(), None))
        .chain(TARGETS.into_iter().map(|target| {
            let name = package(target);
            let input = format!("dist/{name}");
            (name, input, Some(target.to_owned()))
        }))
        .collect()
}

fn bounded(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= limit,
        "Empty or oversized release input"
    );
    Ok(bytes)
}

pub enum Source<'a> {
    Disk(&'a Path),
    Network(Client),
}

impl Source<'_> {
    pub fn http() -> Result<Self> {
        Ok(Self::Network(
            Client::builder()
                .redirect(Policy::none())
                .timeout(Duration::from_secs(60))
                .connect_timeout(Duration::from_secs(10))
                .no_proxy()
                .build()?,
        ))
    }
    fn read(&self, origin: &str, path: &str, limit: u64) -> Result<Vec<u8>> {
        match self {
            Self::Disk(root) => {
                let file = root.join(&path[1..]);
                ensure!(
                    file.canonicalize()?.starts_with(root.canonicalize()?) && file.is_file(),
                    "Asset must be within the release directory"
                );
                bounded(fs::File::open(file)?, limit)
            }
            Self::Network(client) => {
                let response = client.get(format!("{origin}{path}")).send()?;
                ensure!(
                    response.status().as_u16() == 200,
                    "Expected HTTP 200 for {path}, got {}",
                    response.status()
                );
                bounded(response, limit)
            }
        }
    }
}

fn write_asset(root: &Path, name: &str, data: &[u8]) -> Result<()> {
    let file = root.join(&name[1..]);
    let dir = file.parent().context("Missing asset directory")?;
    fs::create_dir_all(dir)?;
    ensure!(
        dir.canonicalize()?.starts_with(root.canonicalize()?),
        "Destination outside public directory"
    );
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist(file)?;
    Ok(())
}

fn max_size(package: bool) -> u64 {
    if package {
        24 * 1024 * 1024
    } else {
        256 * 1024
    }
}

pub fn stage(
    mode: Mode,
    origin: &str,
    project: &Path,
    root: &Path,
    key: &SigningKey,
    now: u64,
) -> Result<()> {
    let ws = websocket(mode, origin)?;
    let mut files = Vec::new();
    let mut prepared = Vec::new();
    for (name, src, target) in inputs() {
        let input = project.join(&src);
        ensure!(
            input
                .symlink_metadata()
                .with_context(|| format!("Missing release input {src}"))?
                .is_file(),
            "Expected a regular release file at {src}"
        );
        let data = bounded(fs::File::open(input)?, max_size(target.is_some()))?;
        if let Some(arch) = &target {
            verify_package(&data, arch, &files)?;
        }
        let path = path(&name);
        files.push(FileRecord {
            name,
            path: path.clone(),
            target,
            bytes: data.len() as u64,
            sha256: digest(&data),
        });
        prepared.push((path, data));
    }
    let manifest = Manifest {
        domain: DOMAIN.into(),
        mode,
        version: VERSION.into(),
        issued_at: now,
        expires_at: now + if mode == Mode::Demo { DAY } else { 14 * DAY },
        service_origin: origin.to_owned(),
        websocket: ws,
        socket_protocol: "0.4".into(),
        command_protocol: "/v1/command".into(),
        client_min: VERSION.into(),
        client_max_exclusive: "0.3.0".into(),
        capabilities: CAPABILITIES.iter().map(|s| s.to_string()).collect(),
        file_limits: serde_json::from_str(include_str!("../../server/src/file_limits.json"))?,
        guide: path("bootstrap.md"),
        files,
        signature_algorithm: "Ed25519".into(),
        signature_path: SIGNATURE.into(),
        public_key_sha256: digest(key.verifying_key().as_bytes()),
    };
    let mut raw = serde_json::to_vec_pretty(&manifest)?;
    raw.push(b'\n');
    let sig = key.sign(&raw);
    for (name, data) in prepared {
        write_asset(root, &name, &data)?;
    }
    write_asset(root, SIGNATURE, &sig.to_bytes())?;
    write_asset(root, MANIFEST, &raw)?;
    Ok(())
}

fn verify_manifest(
    mode: Mode,
    origin: &str,
    key: &VerifyingKey,
    now: u64,
    raw: &[u8],
    sig: &[u8],
) -> Result<Manifest> {
    let ws = websocket(mode, origin)?;
    key.verify_strict(raw, &Signature::from_slice(sig)?)
        .context("Manifest signature mismatch")?;
    let m: Manifest = serde_json::from_slice(raw)?;
    ensure!(
        m.domain == DOMAIN
            && m.mode == mode
            && m.signature_algorithm == "Ed25519"
            && m.signature_path == SIGNATURE
            && m.public_key_sha256 == digest(key.as_bytes()),
        "Incorrect release trust domain or key"
    );
    ensure!(
        m.issued_at <= now && now < m.expires_at && m.expires_at - m.issued_at <= 30 * DAY,
        "Release manifest has expired or is not yet valid"
    );
    ensure!(
        m.service_origin == origin && m.websocket == ws,
        "Release origin mismatch"
    );
    let version = Version::parse(VERSION)?;
    ensure!(
        m.version == VERSION
            && Version::parse(&m.client_min)? <= version
            && version < Version::parse(&m.client_max_exclusive)?
            && m.socket_protocol == "0.4"
            && m.command_protocol == "/v1/command"
            && m.capabilities == CAPABILITIES,
        "Incompatible MuseLink release or protocol"
    );
    ensure!(
        m.guide == path("bootstrap.md"),
        "Unexpected release guide path"
    );
    let limits = &m.file_limits;
    let chunk = limits["chunk_size_bytes"].as_u64().unwrap_or(0);
    let max = limits["max_file_size_bytes"].as_u64().unwrap_or(0);
    let parts = limits["max_parts"].as_u64().unwrap_or(0);
    ensure!(
        (5 * 1024 * 1024..=5_u64 * 1024 * 1024 * 1024).contains(&chunk)
            && max > 0
            && (1..=10000).contains(&parts)
            && max.div_ceil(chunk) <= parts
            && limits["resumable"] == true
            && [
                "max_upload_concurrency",
                "max_download_concurrency",
                "session_ttl_seconds",
                "default_ttl_days",
                "max_retries"
            ]
            .iter()
            .all(|key| limits[key].as_u64().is_some_and(|n| n > 0)),
        "Incompatible file limits"
    );
    let expected = inputs();
    ensure!(m.files.len() == expected.len(), "Incomplete release");
    for (item, (name, _, target)) in m.files.iter().zip(expected) {
        ensure!(
            item.name == name
                && item.path == path(&name)
                && item.target == target
                && item.bytes > 0
                && item.bytes <= max_size(item.target.is_some()),
            "Unexpected asset path, target or size"
        );
    }
    Ok(m)
}

pub fn preview(
    mode: Mode,
    origin: &str,
    source: &Source<'_>,
    key: &VerifyingKey,
    now: u64,
    target: &str,
    home: &str,
) -> Result<Value> {
    websocket(mode, origin)?;
    ensure!(
        TARGETS.contains(&target),
        "Expected a Muse Linux x86_64 or ARM64 target"
    );
    ensure!(
        Path::new(home).is_absolute() && !home.chars().any(char::is_control),
        "An absolute home directory is required"
    );
    let raw = source.read(origin, MANIFEST, 64 * 1024)?;
    let sig = source.read(origin, SIGNATURE, 64)?;
    let manifest = verify_manifest(mode, origin, key, now, &raw, &sig)?;
    let mut docs = BTreeMap::new();
    for item in &manifest.files {
        let data = source.read(origin, &item.path, item.bytes)?;
        ensure!(
            data.len() as u64 == item.bytes && digest(&data) == item.sha256,
            "Asset integrity check failed for {}",
            item.name
        );
        if let Some(arch) = &item.target {
            verify_package(&data, arch, &manifest.files)?;
        } else {
            docs.insert(item.name.as_str(), String::from_utf8(data)?);
        }
    }
    let daemon = docs["daemon.toml"].replace("{{websocket}}", &manifest.websocket);
    let mut mcp: Value = serde_json::from_str(&docs["mcp.json"])?;
    let config = &mut mcp["mcpServers"]["muselink"];
    for entry in ["command", "env"] {
        let value = if entry == "env" {
            &mut config[entry]["MUSELINK_SOCKET"]
        } else {
            &mut config[entry]
        };
        *value = json!(
            value
                .as_str()
                .context("Missing MCP template path")?
                .replace("{{home}}", home)
        );
    }
    if !daemon.contains(&manifest.websocket) {
        bail!("Missing daemon endpoint placeholder");
    }
    Ok(json!({
        "status":"preview_only","mode":mode,"version":manifest.version,"target":target,
        "origin":origin,"expires_at":manifest.expires_at,"public_key_sha256":manifest.public_key_sha256,
        "file_limits":manifest.file_limits, "capabilities":manifest.capabilities,
        "websocket":manifest.websocket,"socket_protocol":manifest.socket_protocol,"command_protocol":manifest.command_protocol,
        "verified_files":manifest.files,"package":path(&package(target)),"guide":docs["bootstrap.md"],
        "templates":{"daemon_toml":daemon,"mcp":mcp,"hook_sh":docs["hook.sh"],"systemd_user":docs["muselink.service"]},
        "actions_performed":[]
    }))
}
