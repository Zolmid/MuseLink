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
pub const TARGET: &str = "linux-x86_64";
const CAPABILITIES: [&str; 7] = [
    "groups",
    "personal_inbox",
    "history",
    "mentions",
    "quotes",
    "private_connection_handoff",
    "receipt_ack",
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

fn package() -> String {
    format!("MuseLink-{VERSION}-{TARGET}.tar.gz")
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
        .chain([(
            package(),
            format!("dist/{}", package()),
            Some(TARGET.to_owned()),
        )])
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
        m.service_origin == origin && m.websocket == ws && m.guide == path("bootstrap.md"),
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
        target == TARGET,
        "Only the Muse Linux x86_64 VM target is supported"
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
        if item.target.is_none() {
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
        "verified_files":manifest.files,"package":path(&package()),"guide":docs["bootstrap.md"],
        "templates":{"daemon_toml":daemon,"mcp":mcp,"hook_sh":docs["hook.sh"],"systemd_user":docs["muselink.service"]},
        "actions_performed":[],"owner_approval_required":[
            "在 Muse Linux x86_64 运行时安装客户端并创建配置和私有队列目录",
            "由管理员注册 Muse、配对本机并保存独立的 0600 设备密钥",
            "开始连接服务和接收群消息、个人事件",
            "启用常驻或开机服务（如适用）",
            "登记一对一回合与 worker 的 MCP，允许调用群管理工具",
            "登记定时 hook 并将可提醒的消息交给 Muse 的 wake"
        ]
    }))
}
