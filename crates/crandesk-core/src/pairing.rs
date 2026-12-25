//! Persistent node Ed25519 identity and trusted peer allowlist.

use crandesk_proto::{Identity, KEY_LEN, identity};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// One trusted peer stored on disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedPeer {
    pub name: String,
    pub pubkey_hex: String,
    pub last_addr: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct IdentityFile {
    secret_hex: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PeersFile {
    peers: BTreeMap<String, TrustedPeer>,
}

/// Default configuration directory (`~/.config/crandesk`).
pub fn default_config_dir() -> PathBuf {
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
    path: PathBuf,
    peers: BTreeMap<String, TrustedPeer>,
}

impl TrustStore {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("trusted_peers.json");
        let peers = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<PeersFile>(&s).ok())
            .map(|f| f.peers)
            .unwrap_or_default();
        Self { path, peers }
    }

    pub fn is_trusted(&self, pubkey: &[u8; KEY_LEN]) -> bool {
        self.peers.contains_key(&identity::to_hex(pubkey))
    }

    pub fn trust(&mut self, pubkey: &[u8; KEY_LEN], name: String, last_addr: Option<String>) {
        let hex = identity::to_hex(pubkey);
        self.peers.insert(
            hex.clone(),
            TrustedPeer {
                name,
                pubkey_hex: hex,
                last_addr,
            },
        );
        let _ = self.save();
    }

    pub fn peers(&self) -> impl Iterator<Item = &TrustedPeer> {
        self.peers.values()
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&PeersFile {
            peers: self.peers.clone(),
        })
        .map_err(std::io::Error::other)?;
        write_private_file(&self.path, json.as_bytes())
    }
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
