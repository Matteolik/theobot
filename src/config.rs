use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub const CONFIRM_DEFAULT: &str = "adguard,nginx,tailscale";
pub const PROTECTED_DEFAULT: &str = "uptime-kuma,nas-bot,theo-bot,theobot,diun";
/// Accepted names of TheoBot's own container: the final name and, during the
/// migration, the name of the Python bot it replaces. Both stay protected.
pub const SELF_CONTAINERS: [&str; 2] = ["Theo-Bot", "nas-bot"];
/// Container/service/image identities that make a project untouchable
/// (compared case-insensitively).
pub const PROTECTED_IDENTITIES: [&str; 5] =
    ["theo-bot", "theobot", "nas-bot", "diun", "uptime-kuma"];

pub fn protected_identity(s: &str) -> bool {
    PROTECTED_IDENTITIES.contains(&s.to_ascii_lowercase().as_str())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Observe,
    Live,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Policy {
    Protected,
    Confirm,
    Manual,
}

#[derive(Clone)]
pub struct Policies {
    pub confirm: BTreeSet<String>,
    pub protected: BTreeSet<String>,
}

impl Policies {
    /// There is deliberately no automatic policy: every update starts from an
    /// explicit owner action in Telegram.
    pub fn from_lists(confirm: &str, protected: &str) -> Result<Self> {
        fn parse(s: &str) -> Result<BTreeSet<String>> {
            s.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    if valid_name(s) {
                        Ok(s.to_owned())
                    } else {
                        bail!("Invalid policy name")
                    }
                })
                .collect()
        }
        let mut protected = parse(protected)?;
        protected.extend(parse(PROTECTED_DEFAULT)?);
        // Mandatory critical projects cannot be downgraded by environment variables.
        let mut confirm = parse(confirm)?;
        confirm.extend(parse(CONFIRM_DEFAULT)?);
        Ok(Self { confirm, protected })
    }
    pub fn policy(&self, project: &str) -> Policy {
        if !valid_name(project) || self.protected.contains(project) {
            Policy::Protected
        } else if self.confirm.contains(project) {
            Policy::Confirm
        } else {
            Policy::Manual
        }
    }
}

pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-' | b'.')
        })
}
pub fn valid_service(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

#[derive(Clone)]
pub struct Config {
    pub mode: Mode,
    pub token: String,
    pub chat_id: i64,
    pub user_id: u64,
    pub webhook_hash: [u8; 32],
    pub listen: String,
    pub stack_dir: PathBuf,
    pub data_dir: PathBuf,
    pub docker_socket: String,
    pub self_id_hint: String,
    pub docker_config: Option<PathBuf>,
    pub kuma_url: String,
    /// Telegram Bot API base URL; only changed for end-to-end tests.
    pub telegram_api: Option<String>,
    pub kuma_slug: String,
    pub policies: Policies,
    pub group_window: Duration,
    pub confirm_ttl: Duration,
    /// Lifetime of the Aggiorna/Ignora buttons on Diun notices (hours, default 7 days).
    pub notice_ttl: Duration,
    pub verify_timeout: Duration,
    pub stable_period: Duration,
    pub min_free_bytes: u64,
    pub volumes: Vec<(String, PathBuf)>,
}

fn read_var(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_owned())
}
fn secret(key: &str) -> Result<String> {
    let v = env::var(key).ok();
    let f = env::var(format!("{key}_FILE")).ok();
    match (v, f) {
        (Some(v), None) => Ok(v),
        (None, Some(f)) => Ok(fs::read_to_string(f)
            .with_context(|| format!("Cannot read {key}_FILE"))?
            .trim()
            .to_owned()),
        _ => bail!("Set exactly one of {key} or {key}_FILE"),
    }
}
fn number(key: &str, default: &str, min: u64, max: u64) -> Result<u64> {
    let n: u64 = read_var(key, default)
        .parse()
        .with_context(|| format!("Invalid {key}"))?;
    if !(min..=max).contains(&n) {
        bail!("{key} is outside the permitted range")
    }
    Ok(n)
}
fn absolute(key: &str, default: &str) -> Result<PathBuf> {
    let p = PathBuf::from(read_var(key, default));
    if !p.is_absolute()
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("{key} must be an absolute path without parent traversal");
    }
    Ok(p)
}
fn canonical_directory(p: &Path) -> Result<PathBuf> {
    let q = p
        .canonicalize()
        .with_context(|| format!("Directory unavailable: {}", p.display()))?;
    if !q.is_dir() {
        bail!("Expected directory: {}", q.display())
    }
    Ok(q)
}

impl Config {
    pub fn from_env() -> Result<Self> {
        // The Python bot read AUTO. TheoBot never updates on its own: refuse to
        // start rather than silently ignore a list the owner may rely on.
        if env::var("AUTO").is_ok_and(|v| !v.trim().is_empty()) {
            bail!("AUTO is not supported: TheoBot never updates automatically; remove the AUTO variable")
        }
        let mode = match read_var("THEOBOT_MODE", "observe").as_str() {
            "observe" => Mode::Observe,
            "live" => Mode::Live,
            _ => bail!("THEOBOT_MODE must be observe or live"),
        };
        let token = secret("TELEGRAM_TOKEN")?;
        if token.len() < 15 || token.contains(char::is_whitespace) {
            bail!("Invalid Telegram token")
        }
        let chat_id: i64 = env::var("TELEGRAM_CHAT_ID")
            .context("Missing TELEGRAM_CHAT_ID")?
            .parse()?;
        // A private chat is intentionally required. Shared group control is not supported.
        if chat_id <= 0 {
            bail!("A positive private Telegram chat ID is required")
        }
        let user_id: u64 = read_var("TELEGRAM_USER_ID", &chat_id.to_string()).parse()?;
        if user_id != chat_id as u64 {
            bail!("Telegram user and private chat must match")
        }
        let webhook = secret("DIUN_WEBHOOK_SECRET")?;
        if !(32..=256).contains(&webhook.len()) || webhook.contains(char::is_whitespace) {
            bail!("DIUN_WEBHOOK_SECRET must be 32–256 non-whitespace characters");
        }
        let stack_dir = canonical_directory(&absolute("STACK_DIR", "/volume3/docker")?)?;
        let data_dir_raw = absolute("DATA_DIR", "/volume3/docker/theo-bot/data")?;
        fs::create_dir_all(&data_dir_raw).context("Create data directory")?;
        let data_dir = canonical_directory(&data_dir_raw)?;
        if !data_dir.starts_with(&stack_dir) || data_dir == stack_dir {
            bail!("DATA_DIR must be a dedicated subdirectory of STACK_DIR");
        }
        let verify_timeout = Duration::from_secs(number("VERIFY_TIMEOUT_SECONDS", "180", 30, 180)?);
        let stable_period = Duration::from_secs(number("STABLE_SECONDS", "30", 5, 120)?);
        if stable_period >= verify_timeout {
            bail!("Stability interval must be shorter than verification timeout")
        }
        let docker_socket = read_var("DOCKER_SOCK", "/var/run/docker.sock");
        // The kernel's mount table names the running container; the hostname is
        // only a fallback because it can be stale (see `container_id`).
        let self_id_hint = match fs::read_to_string("/proc/self/mountinfo")
            .ok()
            .and_then(|table| container_id(&table))
        {
            Some(id) => id,
            None => fs::read_to_string("/etc/hostname")
                .context("Read container hostname")?
                .trim()
                .to_owned(),
        };
        if !Path::new(&docker_socket).is_absolute() {
            bail!("DOCKER_SOCK must be an absolute Unix socket path")
        }
        let kuma_url = read_var("KUMA_URL", "http://uptime-kuma:3001")
            .trim_end_matches('/')
            .to_owned();
        let parsed = reqwest::Url::parse(&kuma_url).context("Invalid KUMA_URL")?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            bail!("KUMA_URL must be an HTTP(S) URL without credentials, query, or fragment")
        }
        let telegram_api = match env::var("TELEGRAM_API_URL") {
            Ok(url) => {
                let parsed = reqwest::Url::parse(&url).context("Invalid TELEGRAM_API_URL")?;
                if !matches!(parsed.scheme(), "http" | "https") {
                    bail!("TELEGRAM_API_URL must be an HTTP(S) URL")
                }
                Some(url)
            }
            Err(_) => None,
        };
        let kuma_slug = read_var("KUMA_SLUG", "nas");
        if !valid_name(&kuma_slug) {
            bail!("Invalid KUMA_SLUG")
        }
        Ok(Self {
            mode,
            token,
            chat_id,
            user_id,
            webhook_hash: Sha256::digest(webhook.as_bytes()).into(),
            listen: "0.0.0.0:8080".into(),
            stack_dir,
            data_dir,
            docker_socket,
            self_id_hint,
            docker_config: env::var_os("DOCKER_CONFIG").map(PathBuf::from),
            kuma_url,
            telegram_api,
            kuma_slug,
            policies: Policies::from_lists(
                &read_var("CONFERMA", CONFIRM_DEFAULT),
                &read_var("PROTECTED", PROTECTED_DEFAULT),
            )?,
            group_window: Duration::from_secs(number("DIUN_GROUP_SECONDS", "120", 5, 900)?),
            confirm_ttl: Duration::from_secs(number("CONFIRM_TTL_SECONDS", "600", 30, 3600)?),
            notice_ttl: Duration::from_secs(number("NOTICE_TTL_HOURS", "168", 1, 720)? * 3600),
            verify_timeout,
            stable_period,
            // 0 disables the free-space gate (for example when Docker storage is
            // not on one of the three NAS volumes mounted in TheoBot).
            min_free_bytes: number("MIN_FREE_GIB", "5", 0, 1024)? * 1024 * 1024 * 1024,
            volumes: vec![
                ("Archivio (Vol 1)".into(), "/vol1".into()),
                ("Download (Vol 2)".into(), "/vol2".into()),
                ("SSD app (Vol 3)".into(), "/vol3".into()),
            ],
        })
    }

    pub fn mutations_enabled(&self) -> bool {
        self.mode == Mode::Live
    }
}

/// Full ID of the container this process runs in, from `/proc/self/mountinfo`.
/// Docker bind-mounts `<root>/containers/<id>/{hostname,hosts,resolv.conf}`
/// into every container. The hostname itself is not reliable: a manager that
/// recreates a container from its old configuration (as UGOS does) keeps the
/// hostname, i.e. the short ID of the container that no longer exists.
/// Returns None if no ID is found or the entries disagree.
pub fn container_id(mountinfo: &str) -> Option<String> {
    let mut found: Option<&str> = None;
    for line in mountinfo.lines() {
        let mut fields = line.split(' ');
        let (Some(root), Some(target)) = (fields.nth(3), fields.next()) else {
            continue;
        };
        if !matches!(target, "/etc/hostname" | "/etc/hosts" | "/etc/resolv.conf") {
            continue;
        }
        let mut parts = root.rsplit('/').skip(1);
        let (Some(id), Some("containers")) = (parts.next(), parts.next()) else {
            continue;
        };
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if found.is_some_and(|known| known != id) {
            return None;
        }
        found = Some(id);
    }
    found.map(str::to_owned)
}
