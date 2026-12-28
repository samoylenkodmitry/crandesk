//! Persistent node Ed25519 identity and trusted peer allowlist.

use crandesk_proto::{Identity, KEY_LEN, identity, message::PathKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use std::time::{SystemTime, UNIX_EPOCH};

fn default_true() -> bool {
    true
}

/// One trusted peer stored on disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedPeer {
    pub name: String,
    pub pubkey_hex: String,
    pub last_addr: Option<String>,
    /// Whether this peer may inject mouse/keyboard/scroll input on this PC (one-way control).
    #[serde(default = "default_true")]
    pub allow_control: bool,
}

/// Decision recorded by the user for a first-time incoming connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalDecision {
    AllowControl,
    ViewOnly,
    Deny,
}

/// Pending first-time connection awaiting user approval (cross-process via `<config>/approvals`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApprovalRecord {
    pub id: String,
    pub name: String,
    pub peer_addr: String,
    pub pubkey_hex: String,
    pub code: u32,
    pub created_unix_s: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct IdentityFile {
    secret_hex: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PeersFile {
    peers: BTreeMap<String, TrustedPeer>,
}

/// One previously discovered or connected remote CranDesk host, caching its verified LAN and
/// Tailscale endpoints so mobile devices can directly probe all known peers even across subnets
/// or away from home over Tailscale without any hardcoded addresses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownPeer {
    pub fingerprint_hex: String,
    pub name: String,
    pub endpoints: Vec<String>,
    pub last_seen_unix_s: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct KnownPeersFile {
    peers: BTreeMap<String, KnownPeer>,
}

/// Persistent cache of verified remote CranDesk peer endpoints (`<config>/known_peers.json`).
#[derive(Clone, Debug, Default)]
pub struct KnownPeersStore {
    path: PathBuf,
    peers: BTreeMap<String, KnownPeer>,
}

impl KnownPeersStore {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("known_peers.json");
        let peers = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<KnownPeersFile>(&s).ok())
            .map(|f| f.peers)
            .unwrap_or_default();
        Self { path, peers }
    }

    /// Records or refreshes a discovered/connected peer's verified non-loopback endpoints.
    /// Keeps up to 8 unique endpoints per peer (prioritizing LAN over Tailscale) and 32 peers.
    pub fn record(&mut self, fingerprint_hex: &str, name: &str, new_endpoints: &[SocketAddr]) {
        if fingerprint_hex.is_empty() {
            return;
        }
        // Put freshly verified endpoints first so a peer that roams to a new DHCP IP on the same
        // LAN immediately supersedes its stale old IP under the stable PathKind priority sort.
        let mut merged: Vec<SocketAddr> = Vec::new();
        for &ep in new_endpoints {
            if ep.ip().is_loopback() || ep.ip().is_unspecified() {
                continue;
            }
            if !merged.contains(&ep) {
                merged.push(ep);
            }
        }
        if let Some(prev) = self.peers.get(fingerprint_hex) {
            for ep in prev
                .endpoints
                .iter()
                .filter_map(|s| s.parse::<SocketAddr>().ok())
            {
                if ep.ip().is_loopback() || ep.ip().is_unspecified() {
                    continue;
                }
                if !merged.contains(&ep) {
                    merged.push(ep);
                }
            }
        }
        if merged.is_empty() {
            return;
        }
        merged.sort_by_key(|a| (PathKind::classify_ip(a.ip()), !a.ip().is_ipv4()));
        merged.truncate(8);
        let endpoints: Vec<String> = merged.into_iter().map(|a| a.to_string()).collect();
        let entry = KnownPeer {
            fingerprint_hex: fingerprint_hex.to_owned(),
            name: name.to_owned(),
            endpoints,
            last_seen_unix_s: now_unix_s(),
        };
        let unchanged = self.peers.get(fingerprint_hex).is_some_and(|prev| {
            prev.name == entry.name && prev.endpoints == entry.endpoints
        });
        self.peers.insert(fingerprint_hex.to_owned(), entry);
        // Cap total stored peers by evicting oldest entries if > 32.
        while self.peers.len() > 32 {
            if let Some(oldest_key) = self
                .peers
                .iter()
                .min_by_key(|(_, p)| p.last_seen_unix_s)
                .map(|(k, _)| k.clone())
            {
                self.peers.remove(&oldest_key);
            } else {
                break;
            }
        }
        if !unchanged {
            let _ = self.save();
        }
    }

    /// Returns all known peers (with their most recently observed endpoints).
    pub fn peers(&self) -> impl Iterator<Item = &KnownPeer> {
        self.peers.values()
    }

    /// Returns all deduplicated saved endpoints across known peers for direct unicast probing.
    pub fn candidate_endpoints(&self) -> Vec<SocketAddr> {
        let mut out = Vec::new();
        for peer in self.peers.values() {
            for ep in &peer.endpoints {
                if let Ok(sa) = ep.parse::<SocketAddr>()
                    && !sa.ip().is_loopback()
                    && !sa.ip().is_unspecified()
                    && !out.contains(&sa)
                {
                    out.push(sa);
                }
            }
        }
        out.sort_by_key(|a| (PathKind::classify_ip(a.ip()), !a.ip().is_ipv4()));
        out
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&KnownPeersFile {
            peers: self.peers.clone(),
        })
        .map_err(std::io::Error::other)?;
        write_private_file(&self.path, json.as_bytes())
    }
}

/// Default configuration directory (`~/.config/crandesk`, `Library/Application Support/crandesk`
/// on iOS, or `/data/data/<package>/files/crandesk` on Android).
pub fn default_config_dir() -> PathBuf {
    #[cfg(target_os = "android")]
    if let Ok(cmdline) = fs::read_to_string("/proc/self/cmdline") {
        let pkg = cmdline.split('\0').next().unwrap_or("").trim();
        if !pkg.is_empty() && pkg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_') {
            return PathBuf::from("/data/data").join(pkg).join("files").join("crandesk");
        }
    }
    #[cfg(target_os = "ios")]
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("crandesk");
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("crandesk");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".config").join("crandesk");
    }
    PathBuf::from(".crandesk")
}

/// Loads or creates the persistent Ed25519 identity in `dir`.
pub fn load_or_create_identity(dir: &Path) -> std::io::Result<Identity> {
    fs::create_dir_all(dir)?;
    let path = dir.join("identity.json");
    if let Ok(raw) = fs::read_to_string(&path)
        && let Ok(parsed) = serde_json::from_str::<IdentityFile>(&raw)
        && let Some(bytes) = identity::from_hex(&parsed.secret_hex)
    {
        return Ok(Identity::from_seed(bytes));
    }
    let id = Identity::generate()?;
    let json = serde_json::to_string_pretty(&IdentityFile {
        secret_hex: identity::to_hex(&id.seed()),
    })
    .map_err(std::io::Error::other)?;
    write_private_file(&path, json.as_bytes())?;
    Ok(id)
}

/// Trusted peer registry stored alongside `identity.json`.
#[derive(Clone, Debug, Default)]
pub struct TrustStore {
    dir: PathBuf,
    path: PathBuf,
    peers: BTreeMap<String, TrustedPeer>,
    last_mtime: Option<SystemTime>,
}

impl TrustStore {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("trusted_peers.json");
        let last_mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
        let peers = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<PeersFile>(&s).ok())
            .map(|f| f.peers)
            .unwrap_or_default();
        Self {
            dir: dir.to_path_buf(),
            path,
            peers,
            last_mtime,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Reloads `trusted_peers.json` from disk if another process (e.g. GUI app) updated it.
    pub fn reload_if_changed(&mut self) {
        let cur = fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        if cur != self.last_mtime {
            self.last_mtime = cur;
            self.peers = fs::read_to_string(&self.path)
                .ok()
                .and_then(|s| serde_json::from_str::<PeersFile>(&s).ok())
                .map(|f| f.peers)
                .unwrap_or_default();
        }
    }

    pub fn is_trusted(&self, pubkey: &[u8; KEY_LEN]) -> bool {
        self.peers.contains_key(&identity::to_hex(pubkey))
    }

    pub fn is_control_allowed(&self, pubkey: &[u8; KEY_LEN]) -> bool {
        self.peers
            .get(&identity::to_hex(pubkey))
            .is_some_and(|p| p.allow_control)
    }

    pub fn trust(&mut self, pubkey: &[u8; KEY_LEN], name: String, last_addr: Option<String>) {
        self.trust_with_control(pubkey, name, last_addr, true);
    }

    pub fn trust_with_control(
        &mut self,
        pubkey: &[u8; KEY_LEN],
        name: String,
        last_addr: Option<String>,
        allow_control: bool,
    ) {
        self.reload_if_changed();
        let hex = identity::to_hex(pubkey);
        self.peers.insert(
            hex.clone(),
            TrustedPeer {
                name,
                pubkey_hex: hex,
                last_addr,
                allow_control,
            },
        );
        let _ = self.save();
    }

    pub fn set_allow_control(&mut self, pubkey_hex: &str, allow: bool) -> bool {
        self.reload_if_changed();
        if let Some(p) = self.peers.get_mut(pubkey_hex) {
            p.allow_control = allow;
            let _ = self.save();
            return true;
        }
        false
    }

    pub fn revoke(&mut self, pubkey_hex: &str) -> bool {
        self.reload_if_changed();
        if self.peers.remove(pubkey_hex).is_some() {
            let _ = self.save();
            return true;
        }
        false
    }

    pub fn peers(&self) -> impl Iterator<Item = &TrustedPeer> {
        self.peers.values()
    }

    pub fn save(&mut self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&PeersFile {
            peers: self.peers.clone(),
        })
        .map_err(std::io::Error::other)?;
        write_private_file(&self.path, json.as_bytes())?;
        self.last_mtime = fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        Ok(())
    }
}

fn approvals_dir(dir: &Path) -> PathBuf {
    dir.join("approvals")
}

fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Writes a pending first-time approval request visible to the local CranDesk GUI,
/// replacing any stale pending request from the same peer so retries never stack duplicates.
pub fn write_pending_approval(dir: &Path, rec: &PendingApprovalRecord) -> std::io::Result<()> {
    let adir = approvals_dir(dir);
    fs::create_dir_all(&adir)?;
    if let Ok(entries) = fs::read_dir(&adir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !fname.ends_with(".pending.json") {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path)
                && let Ok(old) = serde_json::from_str::<PendingApprovalRecord>(&raw)
                && old.pubkey_hex == rec.pubkey_hex
            {
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(adir.join(format!("{}.decision.json", old.id)));
            }
        }
    }
    let path = adir.join(format!("{}.pending.json", rec.id));
    let json = serde_json::to_string_pretty(rec).map_err(std::io::Error::other)?;
    write_private_file(&path, json.as_bytes())
}

/// Lists fresh (<90s old) pending incoming connections awaiting user decision.
pub fn read_pending_approvals(dir: &Path) -> Vec<PendingApprovalRecord> {
    let adir = approvals_dir(dir);
    let Ok(entries) = fs::read_dir(&adir) else {
        return Vec::new();
    };
    let now = now_unix_s();
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !fname.ends_with(".pending.json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(rec) = serde_json::from_str::<PendingApprovalRecord>(&raw) else {
            continue;
        };
        if now.saturating_sub(rec.created_unix_s) > 90 {
            let _ = fs::remove_file(&path);
            continue;
        }
        let decision_path = adir.join(format!("{}.decision.json", rec.id));
        if decision_path.exists() {
            continue;
        }
        out.push(rec);
    }
    out.sort_by_key(|r| r.created_unix_s);
    out
}

/// Records the user's decision for a pending incoming connection.
pub fn write_approval_decision(
    dir: &Path,
    id: &str,
    decision: ApprovalDecision,
) -> std::io::Result<()> {
    let adir = approvals_dir(dir);
    fs::create_dir_all(&adir)?;
    let path = adir.join(format!("{id}.decision.json"));
    let json = serde_json::to_string(&decision).map_err(std::io::Error::other)?;
    write_private_file(&path, json.as_bytes())
}

/// Checks whether the user has answered a pending approval request.
pub fn poll_approval_decision(dir: &Path, id: &str) -> Option<ApprovalDecision> {
    let path = approvals_dir(dir).join(format!("{id}.decision.json"));
    let raw = fs::read_to_string(&path).ok()?;
    serde_json::from_str::<ApprovalDecision>(&raw).ok()
}

/// Removes pending request and decision files once handled or timed out.
pub fn clear_pending_approval(dir: &Path, id: &str) {
    let adir = approvals_dir(dir);
    let _ = fs::remove_file(adir.join(format!("{id}.pending.json")));
    let _ = fs::remove_file(adir.join(format!("{id}.decision.json")));
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn known_peers_store_merges_prioritizes_lan_filters_loopback_and_persists() {
        let dir = std::env::temp_dir().join(format!(
            "crandesk-known-peers-test-{}",
            crandesk_proto::now_ns()
        ));
        let mut store = KnownPeersStore::load(&dir);
        let ts = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 1, 10)), 9970);
        let lan = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5)), 9970);
        let lo = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9970);

        store.record("0f8c392887bb9a11", "host-a", &[lo, ts]);
        store.record("0f8c392887bb9a11", "host-a", &[lan, ts]);

        let reloaded = KnownPeersStore::load(&dir);
        let cands = reloaded.candidate_endpoints();
        // Loopback excluded; LAN prioritized before Tailscale.
        assert_eq!(cands, vec![lan, ts]);

        // When the peer roams to a new DHCP LAN IP, the fresh IP moves ahead of the old LAN IP.
        let lan_new = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99)), 9970);
        store.record("0f8c392887bb9a11", "host-a", &[lan_new]);
        let reloaded2 = KnownPeersStore::load(&dir);
        assert_eq!(reloaded2.candidate_endpoints(), vec![lan_new, lan, ts]);
        let _ = fs::remove_dir_all(&dir);
    }
}
