use std::collections::hash_map::DefaultHasher;
use std::net::IpAddr;
use std::{
    hash::Hasher,
    sync::{Arc, Mutex},
};

use crate::common::config::ProxyNetworkConfig;
use crate::common::stats_manager::StatsManager;
use crate::common::token_bucket::TokenBucketManager;
use crate::peers::acl_filter::AclFilter;
use crate::proto::acl::GroupIdentity;
use crate::proto::cli::PeerConnInfo;
use crate::proto::common::{PeerFeatureFlag, PortForwardConfigPb};
use crate::proto::peer_rpc::PeerGroupInfo;
use crossbeam::atomic::AtomicCell;
use std::sync::atomic::AtomicU64;
use dashmap::DashSet;

use super::{
    config::{ConfigLoader, Flags},
    netns::NetNS,
    network::IPCollector,
    stun::{StunInfoCollector, StunInfoCollectorTrait},
    PeerId,
};

pub type NetworkIdentity = crate::common::config::NetworkIdentity;

/// How often the core re-reads EXTRA_SECRETS_FILE. Short on purpose: the file
/// is rewritten a few seconds after a (re)start by the sync chain, so this
/// bounds the guest-identity blind window after a restart (the identity set is
/// only bumped when the file content actually changes).
pub const EXTRA_SECRETS_POLL_SECS: u64 = 2;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum GlobalCtxEvent {
    TunDeviceReady(String),
    TunDeviceError(String),

    PeerAdded(PeerId),
    PeerRemoved(PeerId),
    PeerConnAdded(PeerConnInfo),
    PeerConnRemoved(PeerConnInfo),

    ListenerAdded(url::Url),
    ListenerAddFailed(url::Url, String), // (url, error message)
    ListenerAcceptFailed(url::Url, String), // (url, error message)
    ConnectionAccepted(String, String),  // (local url, remote url)
    ConnectionError(String, String, String), // (local url, remote url, error message)

    Connecting(url::Url),
    ConnectError(String, String, String), // (dst, ip version, error message)

    VpnPortalStarted(String),                    // (portal)
    VpnPortalClientConnected(String, String),    // (portal, client ip)
    VpnPortalClientDisconnected(String, String), // (portal, client ip)

    DhcpIpv4Changed(Option<cidr::Ipv4Inet>, Option<cidr::Ipv4Inet>), // (old, new)
    DhcpIpv4Conflicted(Option<cidr::Ipv4Inet>),

    PortForwardAdded(PortForwardConfigPb),
}

pub type EventBus = tokio::sync::broadcast::Sender<GlobalCtxEvent>;
pub type EventBusSubscriber = tokio::sync::broadcast::Receiver<GlobalCtxEvent>;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhitelistEntry {
    pub ip: String,
    pub hostname: Option<String>,
}

pub struct GlobalCtx {
    pub inst_name: String,
    pub id: uuid::Uuid,
    pub config: Box<dyn ConfigLoader>,
    pub net_ns: NetNS,
    pub network: NetworkIdentity,

    event_bus: EventBus,

    cached_ipv4: AtomicCell<Option<cidr::Ipv4Inet>>,
    cached_ipv6: AtomicCell<Option<cidr::Ipv6Inet>>,
    cached_proxy_cidrs: AtomicCell<Option<Vec<ProxyNetworkConfig>>>,

    ip_collector: Mutex<Option<Arc<IPCollector>>>,

    hostname: Mutex<String>,

    stun_info_collection: Mutex<Arc<dyn StunInfoCollectorTrait>>,

    running_listeners: Mutex<Vec<url::Url>>,

    enable_exit_node: bool,
    proxy_forward_by_system: bool,
    no_tun: bool,

    feature_flags: AtomicCell<PeerFeatureFlag>,

    quic_proxy_port: AtomicCell<Option<u16>>,

    token_bucket_manager: TokenBucketManager,

    stats_manager: Arc<StatsManager>,

    acl_filter: Arc<AclFilter>,

    extra_network_identities: Mutex<Vec<NetworkIdentity>>,

    // Raw strings of the extra secrets, parallel to extra_network_identities.
    // Needed to derive per-guest encryption keys (the data-plane cipher is
    // keyed by hash(secret), so a node accepting guest identities must also
    // be able to encrypt/decrypt with each guest secret).
    extra_secret_strings: Mutex<Vec<String>>,

    // Bumped every time the extra secret set changes, so the multi-key
    // encryptor can rebuild its per-secret ciphers and drop stale per-peer
    // key cache entries.
    extra_secrets_version: AtomicU64,

    extra_secrets_file: Mutex<Option<String>>,

    ip_whitelist_file: Mutex<Option<String>>,

    // last whitelist content seen by load_ip_whitelist, used to detect
    // whitelist changes and invalidate stale whitelist-based blocks
    last_whitelist: Mutex<Option<Vec<WhitelistEntry>>>,
    ip_hostname_auto_file: Mutex<Option<String>>,
    blocked_peers_file: Mutex<Option<String>>,
    blocked_peers: DashSet<PeerId>,
}

impl std::fmt::Debug for GlobalCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobalCtx")
            .field("inst_name", &self.inst_name)
            .field("id", &self.id)
            .field("net_ns", &self.net_ns.name())
            .field("event_bus", &"EventBus")
            .field("ipv4", &self.cached_ipv4)
            .finish()
    }
}

pub type ArcGlobalCtx = std::sync::Arc<GlobalCtx>;

impl GlobalCtx {
    pub fn new(config_fs: impl ConfigLoader + 'static) -> Self {
        let id = config_fs.get_id();
        let network = config_fs.get_network_identity();
        let net_ns = NetNS::new(config_fs.get_netns());
        let hostname = config_fs.get_hostname();

        let (event_bus, _) = tokio::sync::broadcast::channel(8);

        let stun_info_collector = StunInfoCollector::new_with_default_servers();

        if let Some(stun_servers) = config_fs.get_stun_servers() {
            stun_info_collector.set_stun_servers(stun_servers);
        } else {
            stun_info_collector.set_stun_servers(StunInfoCollector::get_default_servers());
        }

        if let Some(stun_servers) = config_fs.get_stun_servers_v6() {
            stun_info_collector.set_stun_servers_v6(stun_servers);
        } else {
            stun_info_collector.set_stun_servers_v6(StunInfoCollector::get_default_servers_v6());
        }

        let stun_info_collector = Arc::new(stun_info_collector);

        let enable_exit_node = config_fs.get_flags().enable_exit_node || cfg!(target_env = "ohos");
        let proxy_forward_by_system = config_fs.get_flags().proxy_forward_by_system;
        let no_tun = config_fs.get_flags().no_tun;

        let feature_flags = PeerFeatureFlag {
            kcp_input: !config_fs.get_flags().disable_kcp_input,
            no_relay_kcp: config_fs.get_flags().disable_relay_kcp,
            ..Default::default()
        };

        GlobalCtx {
            inst_name: config_fs.get_inst_name(),
            id,
            config: Box::new(config_fs),
            net_ns: net_ns.clone(),
            network,

            event_bus,
            cached_ipv4: AtomicCell::new(None),
            cached_ipv6: AtomicCell::new(None),
            cached_proxy_cidrs: AtomicCell::new(None),

            ip_collector: Mutex::new(Some(Arc::new(IPCollector::new(
                net_ns,
                stun_info_collector.clone(),
            )))),

            hostname: Mutex::new(hostname),

            stun_info_collection: Mutex::new(stun_info_collector),

            running_listeners: Mutex::new(Vec::new()),

            enable_exit_node,
            proxy_forward_by_system,
            no_tun,

            feature_flags: AtomicCell::new(feature_flags),
            quic_proxy_port: AtomicCell::new(None),

            token_bucket_manager: TokenBucketManager::new(),

            stats_manager: Arc::new(StatsManager::new()),

            acl_filter: Arc::new(AclFilter::new()),

            extra_network_identities: Mutex::new(vec![]),
            extra_secret_strings: Mutex::new(vec![]),
            extra_secrets_version: AtomicU64::new(0),
            extra_secrets_file: Mutex::new(None),
            ip_whitelist_file: Mutex::new(None),
            last_whitelist: Mutex::new(None),
            ip_hostname_auto_file: Mutex::new(None),
            blocked_peers_file: Mutex::new(None),
            blocked_peers: DashSet::new(),
        }
    }

    pub fn subscribe(&self) -> EventBusSubscriber {
        self.event_bus.subscribe()
    }

    pub fn issue_event(&self, event: GlobalCtxEvent) {
        if let Err(e) = self.event_bus.send(event.clone()) {
            tracing::warn!(
                "Failed to send event: {:?}, error: {:?}, receiver count: {}",
                event,
                e,
                self.event_bus.receiver_count()
            );
        }
    }

    pub fn check_network_in_whitelist(&self, network_name: &str) -> Result<(), anyhow::Error> {
        if self
            .get_flags()
            .relay_network_whitelist
            .split(" ")
            .map(wildmatch::WildMatch::new)
            .any(|wl| wl.matches(network_name))
        {
            Ok(())
        } else {
            Err(anyhow::anyhow!("network {} not in whitelist", network_name))
        }
    }

    pub fn get_ipv4(&self) -> Option<cidr::Ipv4Inet> {
        if let Some(ret) = self.cached_ipv4.load() {
            return Some(ret);
        }
        let addr = self.config.get_ipv4();
        self.cached_ipv4.store(addr);
        addr
    }

    pub fn set_ipv4(&self, addr: Option<cidr::Ipv4Inet>) {
        self.config.set_ipv4(addr);
        self.cached_ipv4.store(None);
    }

    pub fn get_ipv6(&self) -> Option<cidr::Ipv6Inet> {
        if let Some(ret) = self.cached_ipv6.load() {
            return Some(ret);
        }
        let addr = self.config.get_ipv6();
        self.cached_ipv6.store(addr);
        addr
    }

    pub fn set_ipv6(&self, addr: Option<cidr::Ipv6Inet>) {
        self.config.set_ipv6(addr);
        self.cached_ipv6.store(None);
    }

    pub fn get_id(&self) -> uuid::Uuid {
        self.config.get_id()
    }

    pub fn is_ip_in_same_network(&self, ip: &IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => self.get_ipv4().map(|x| x.contains(v4)).unwrap_or(false),
            IpAddr::V6(v6) => self.get_ipv6().map(|x| x.contains(v6)).unwrap_or(false),
        }
    }

    pub fn get_network_identity(&self) -> NetworkIdentity {
        self.config.get_network_identity()
    }

    pub fn get_network_name(&self) -> String {
        self.get_network_identity().network_name
    }

    pub fn get_ip_collector(&self) -> Arc<IPCollector> {
        self.ip_collector.lock().unwrap().as_ref().unwrap().clone()
    }

    pub fn get_hostname(&self) -> String {
        return self.hostname.lock().unwrap().clone();
    }

    pub fn set_hostname(&self, hostname: String) {
        *self.hostname.lock().unwrap() = hostname;
    }

    pub fn get_stun_info_collector(&self) -> Arc<dyn StunInfoCollectorTrait> {
        self.stun_info_collection.lock().unwrap().clone()
    }

    pub fn replace_stun_info_collector(&self, collector: Box<dyn StunInfoCollectorTrait>) {
        let arc_collector: Arc<dyn StunInfoCollectorTrait> = Arc::new(collector);
        *self.stun_info_collection.lock().unwrap() = arc_collector.clone();

        // rebuild the ip collector
        *self.ip_collector.lock().unwrap() = Some(Arc::new(IPCollector::new(
            self.net_ns.clone(),
            arc_collector,
        )));
    }

    pub fn get_running_listeners(&self) -> Vec<url::Url> {
        self.running_listeners.lock().unwrap().clone()
    }

    pub fn add_running_listener(&self, url: url::Url) {
        let mut l = self.running_listeners.lock().unwrap();
        if !l.contains(&url) {
            l.push(url);
        }
    }

    pub fn get_vpn_portal_cidr(&self) -> Option<cidr::Ipv4Cidr> {
        self.config.get_vpn_portal_config().map(|x| x.client_cidr)
    }

    pub fn get_flags(&self) -> Flags {
        self.config.get_flags()
    }

    pub fn set_flags(&self, flags: Flags) {
        self.config.set_flags(flags);
    }

    pub fn get_128_key(&self) -> [u8; 16] {
        let secret = self
            .config
            .get_network_identity()
            .network_secret
            .unwrap_or_default();
        derive_128_key_from_secret(&secret)
    }

    pub fn get_256_key(&self) -> [u8; 32] {
        let secret = self
            .config
            .get_network_identity()
            .network_secret
            .unwrap_or_default();
        derive_256_key_from_secret(&secret)
    }

    pub fn enable_exit_node(&self) -> bool {
        self.enable_exit_node
    }

    pub fn proxy_forward_by_system(&self) -> bool {
        self.proxy_forward_by_system
    }

    pub fn no_tun(&self) -> bool {
        self.no_tun
    }

    pub fn get_feature_flags(&self) -> PeerFeatureFlag {
        self.feature_flags.load()
    }

    pub fn set_feature_flags(&self, flags: PeerFeatureFlag) {
        self.feature_flags.store(flags);
    }

    pub fn get_quic_proxy_port(&self) -> Option<u16> {
        self.quic_proxy_port.load()
    }

    pub fn set_quic_proxy_port(&self, port: Option<u16>) {
        self.acl_filter.set_quic_udp_port(port.unwrap_or(0));
        self.quic_proxy_port.store(port);
    }

    pub fn token_bucket_manager(&self) -> &TokenBucketManager {
        &self.token_bucket_manager
    }

    pub fn stats_manager(&self) -> &Arc<StatsManager> {
        &self.stats_manager
    }

    pub fn get_acl_filter(&self) -> &Arc<AclFilter> {
        &self.acl_filter
    }

    pub fn is_valid_network_identity(&self, peer_identity: &NetworkIdentity) -> bool {
        if &self.get_network_identity() == peer_identity {
            return true;
        }
        let extra = self.extra_network_identities.lock().unwrap();
        extra.contains(peer_identity)
    }

    /// Position of an identity in the extra identities list (guest secrets).
    /// None if it is not one of the extras.
    pub fn index_of_extra_identity(&self, peer_identity: &NetworkIdentity) -> Option<usize> {
        let extra = self.extra_network_identities.lock().unwrap();
        extra.iter().position(|x| x == peer_identity)
    }

    pub fn set_extra_network_identities(&self, identities: Vec<NetworkIdentity>) {
        self.set_extra_identities_and_secrets(identities, vec![]);
    }

    fn set_extra_identities_and_secrets(
        &self,
        identities: Vec<NetworkIdentity>,
        secrets: Vec<String>,
    ) {
        // Always overwrite, even with empty vectors: an empty set must clear
        // previously loaded guest identities, otherwise revoking the last
        // secret has no effect until restart. The version counter is only
        // bumped when the secret set actually changes - the file reloads
        // every 30s and an unconditional bump would wipe the peer->cipher
        // cache each cycle, breaking the encrypt direction for idle peers.
        let changed = {
            let mut ident = self.extra_network_identities.lock().unwrap();
            let mut sec = self.extra_secret_strings.lock().unwrap();
            let changed = *ident != identities || *sec != secrets;
            *ident = identities;
            *sec = secrets;
            changed
        };
        if changed {
            self.extra_secrets_version
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub fn get_extra_secrets_version(&self) -> u64 {
        self.extra_secrets_version
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Snapshot of the raw extra secret strings (guest secrets), used to
    /// build per-guest data-plane ciphers.
    pub fn get_extra_secret_strings(&self) -> Vec<String> {
        self.extra_secret_strings.lock().unwrap().clone()
    }

    pub fn set_extra_secrets_file(&self, path: String) {
        *self.extra_secrets_file.lock().unwrap() = Some(path);
    }

    pub fn load_extra_identities_from_json(&self) {
        let path = self.extra_secrets_file.lock().unwrap().clone();
        let path = match path {
            Some(p) => p,
            None => return,
        };
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => return,
        };
        let secrets: Vec<serde_json::Value> = match serde_json::from_str(&content) {
            Ok(s) => s,
            Err(_) => return,
        };
        let primary_name = self.get_network_identity().network_name.clone();
        let mut secret_strings: Vec<String> = Vec::with_capacity(secrets.len());
        let identities: Vec<NetworkIdentity> = secrets
            .iter()
            .filter_map(|s| {
                let secret = s.get("secret")?.as_str()?;
                if secret.is_empty() {
                    return None;
                }
                secret_strings.push(secret.to_string());
                Some(NetworkIdentity::new(primary_name.clone(), secret.to_string()))
            })
            .collect();
        self.set_extra_identities_and_secrets(identities, secret_strings);
    }

    pub fn set_ip_whitelist_file(&self, path: String) {
        *self.ip_whitelist_file.lock().unwrap() = Some(path);
    }

    pub fn set_ip_hostname_auto_file(&self, path: String) {
        *self.ip_hostname_auto_file.lock().unwrap() = Some(path);
    }

    pub fn set_blocked_peers_file(&self, path: String) {
        *self.blocked_peers_file.lock().unwrap() = Some(path);
    }

    fn save_blocked_peers(&self) {
        let path = self.blocked_peers_file.lock().unwrap().clone();
        let path = match path {
            Some(p) => p,
            None => return,
        };
        let peers: Vec<u32> = self.blocked_peers.iter().map(|p| *p).collect();
        if let Ok(content) = serde_json::to_string(&peers) {
            let _ = std::fs::write(&path, content);
        }
    }

    pub fn load_blocked_peers_from_file(&self) {
        let path = self.blocked_peers_file.lock().unwrap().clone();
        let path = match path {
            Some(p) => p,
            None => return,
        };
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => return,
        };
        let peers: Vec<u32> = match serde_json::from_str(&content) {
            Ok(p) => p,
            Err(_) => return,
        };
        for peer_id in peers {
            self.blocked_peers.insert(peer_id);
        }
    }

    pub fn bind_hostname(&self, ip: &str, hostname: &str) {
        if hostname.is_empty() {
            println!("[BIND_DEBUG] bind_hostname called with empty hostname for IP {}, skipping", ip);
            return;
        }
        let path = self.ip_hostname_auto_file.lock().unwrap().clone();
        let path = match path {
            Some(p) => p,
            None => return,
        };
        let mut bindings: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|c| serde_json::from_str(&c).ok())
            .unwrap_or_default();
        let exists = bindings.iter().any(|v| v.get("ip").and_then(|s| s.as_str()) == Some(ip));
        if !exists {
            bindings.push(serde_json::json!({ "ip": ip, "hostname": hostname }));
            if let Ok(content) = serde_json::to_string(&bindings) {
                let _ = std::fs::write(&path, content);
            }
        }
    }

    pub fn load_ip_whitelist(&self) -> Vec<WhitelistEntry> {
        let path = self.ip_whitelist_file.lock().unwrap().clone();
        let path = match path {
            Some(p) => p,
            None => return vec![],
        };
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            // A missing file is still an observable whitelist state: record it
            // as empty so the empty->populated transition when the file shows
            // up counts as a change and clears stale whitelist blocks. Without
            // this, peers that reconnect faster than the producer writes the
            // file (e.g. container replaced while other nodes stay online)
            // get blocked against an empty list and stay blocked: the first
            // successful load is treated as first-load-record-only.
            Err(_) => {
                self.note_whitelist_state(vec![]);
                return vec![];
            }
        };
        let entries: Vec<serde_json::Value> = match serde_json::from_str(&content) {
            Ok(e) => e,
            Err(_) => {
                self.note_whitelist_state(vec![]);
                return vec![];
            }
        };
        let mut entries: Vec<WhitelistEntry> = entries
            .iter()
            .filter_map(|e| {
                let ip = e.get("ip")?.as_str()?.to_string();
                let hostname = e.get("hostname").and_then(|v| v.as_str()).map(|s| s.to_string());
                Some(WhitelistEntry { ip, hostname })
            })
            .collect();
        entries.sort_by(|a, b| a.ip.cmp(&b.ip));
        self.note_whitelist_state(entries.clone());
        entries
    }

    fn note_whitelist_state(&self, entries: Vec<WhitelistEntry>) {
        // A changed whitelist invalidates previous whitelist-based blocks:
        // without this, a peer blocked while its IP was not yet whitelisted
        // can never reconnect (no route -> the scan loop never re-evaluates
        // it), so whitelisting its IP later has no effect until a core
        // restart. Clearing lets the peer reconnect and be re-evaluated;
        // still-invalid peers get re-blocked within one evaluation cycle.
        let mut last = self.last_whitelist.lock().unwrap();
        match last.as_ref() {
            // first load after startup: just record, do not touch the
            // blocked set (it may hold quota bans restored from disk)
            None => *last = Some(entries),
            Some(prev) if *prev != entries => {
                self.blocked_peers.clear();
                *last = Some(entries);
            }
            _ => {}
        }
    }

    // These two are used by the whitelist enforcement tasks only. Blocks are
    // deliberately in-memory: persisting them into BLOCKED_PEERS_FILE (the
    // quota-ban file) would resurrect stale whitelist blocks after restart
    // with no whitelist change to clear them, recreating the reconnect
    // deadlock. Quota bans own the file; the whitelist owns the runtime set.
    pub fn block_peer(&self, peer_id: PeerId) {
        self.blocked_peers.insert(peer_id);
    }

    pub fn unblock_peer(&self, peer_id: PeerId) {
        self.blocked_peers.remove(&peer_id);
    }

    pub fn is_peer_blocked(&self, peer_id: PeerId) -> bool {
        self.blocked_peers.contains(&peer_id)
    }

    pub fn clear_blocked_peers(&self) {
        self.blocked_peers.clear();
        self.save_blocked_peers();
    }

    pub fn get_acl_groups(&self, peer_id: PeerId) -> Vec<PeerGroupInfo> {
        use std::collections::HashSet;
        self.config
            .get_acl()
            .and_then(|acl| acl.acl_v1)
            .and_then(|acl_v1| acl_v1.group)
            .map_or_else(Vec::new, |group| {
                let memberships: HashSet<_> = group.members.iter().collect();
                group
                    .declares
                    .iter()
                    .filter(|g| memberships.contains(&g.group_name))
                    .map(|g| {
                        PeerGroupInfo::generate_with_proof(
                            g.group_name.clone(),
                            g.group_secret.clone(),
                            peer_id,
                        )
                    })
                    .collect()
            })
    }

    pub fn get_acl_group_declarations(&self) -> Vec<GroupIdentity> {
        self.config
            .get_acl()
            .and_then(|acl| acl.acl_v1)
            .and_then(|acl_v1| acl_v1.group)
            .map_or_else(Vec::new, |group| group.declares.to_vec())
    }
}

#[cfg(test)]
pub mod tests {
    use crate::{
        common::{config::TomlConfigLoader, new_peer_id, stun::MockStunInfoCollector},
        proto::common::NatType,
    };

    use super::*;

    #[tokio::test]
    async fn test_global_ctx() {
        let config = TomlConfigLoader::default();
        let global_ctx = GlobalCtx::new(config);

        let mut subscriber = global_ctx.subscribe();
        let peer_id = new_peer_id();
        global_ctx.issue_event(GlobalCtxEvent::PeerAdded(peer_id));
        global_ctx.issue_event(GlobalCtxEvent::PeerRemoved(peer_id));
        global_ctx.issue_event(GlobalCtxEvent::PeerConnAdded(PeerConnInfo::default()));
        global_ctx.issue_event(GlobalCtxEvent::PeerConnRemoved(PeerConnInfo::default()));

        assert_eq!(
            subscriber.recv().await.unwrap(),
            GlobalCtxEvent::PeerAdded(peer_id)
        );
        assert_eq!(
            subscriber.recv().await.unwrap(),
            GlobalCtxEvent::PeerRemoved(peer_id)
        );
        assert_eq!(
            subscriber.recv().await.unwrap(),
            GlobalCtxEvent::PeerConnAdded(PeerConnInfo::default())
        );
        assert_eq!(
            subscriber.recv().await.unwrap(),
            GlobalCtxEvent::PeerConnRemoved(PeerConnInfo::default())
        );
    }

    #[tokio::test]
    async fn test_whitelist_file_appearance_clears_blocks() {
        // Reproduces the admin-container-replacement race: peers reconnect
        // faster than the producer writes the whitelist file, get blocked
        // against the missing file, and must be released once the file with
        // their IP appears.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("whitelist.json");

        let global_ctx = GlobalCtx::new(TomlConfigLoader::default());
        global_ctx.set_ip_whitelist_file(file.to_str().unwrap().to_string());

        // file missing: whitelist reads empty
        assert!(global_ctx.load_ip_whitelist().is_empty());
        global_ctx.block_peer(42);
        assert!(global_ctx.is_peer_blocked(42));

        // file appears containing the blocked peer's IP
        std::fs::write(
            &file,
            r#"[{"ip":"10.99.1.42","hostname":null}]"#,
        )
        .unwrap();
        let wl = global_ctx.load_ip_whitelist();
        assert_eq!(wl.len(), 1);
        assert!(!global_ctx.is_peer_blocked(42));

        // unchanged content must not clear blocks (quota bans ride the same set)
        global_ctx.block_peer(43);
        let _ = global_ctx.load_ip_whitelist();
        assert!(global_ctx.is_peer_blocked(43));
    }

    #[tokio::test]
    async fn test_extra_identities_load_before_first_reload() {
        // Regression for the restart blind window: the startup path must load
        // the guest secret file synchronously (Instance::new calls this right
        // after set_extra_secrets_file), not wait for the 30s reload loop.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("extra_secrets.json");
        std::fs::write(
            &file,
            r#"[{"secret":"guest-a","expires_at":null},{"secret":"","expires_at":null}]"#,
        )
        .unwrap();

        let config = TomlConfigLoader::default();
        config.set_network_identity(NetworkIdentity::new(
            "test-net".to_string(),
            "main".to_string(),
        ));
        let global_ctx = GlobalCtx::new(config);
        global_ctx.set_extra_secrets_file(file.to_str().unwrap().to_string());

        let guest = NetworkIdentity::new("test-net".to_string(), "guest-a".to_string());
        let stranger = NetworkIdentity::new("test-net".to_string(), "guest-b".to_string());

        // not loaded yet: only the primary identity passes
        assert!(global_ctx.is_valid_network_identity(&global_ctx.get_network_identity()));
        assert!(!global_ctx.is_valid_network_identity(&guest));

        // the startup load: guest accepted, empty-secret row skipped, others rejected
        global_ctx.load_extra_identities_from_json();
        assert!(global_ctx.is_valid_network_identity(&guest));
        assert!(!global_ctx.is_valid_network_identity(&stranger));
        assert_eq!(
            global_ctx.get_extra_secret_strings(),
            vec!["guest-a".to_string()]
        );
        assert_eq!(global_ctx.index_of_extra_identity(&guest), Some(0));

        // the sync daemon writing an empty list (all revoked) must take effect
        std::fs::write(&file, "[]").unwrap();
        global_ctx.load_extra_identities_from_json();
        assert!(!global_ctx.is_valid_network_identity(&guest));
        assert!(global_ctx.get_extra_secret_strings().is_empty());

        // a missing or malformed file must not panic and must keep the last set
        std::fs::write(&file, "[{\"secret\":\"guest-c\"}]").unwrap();
        global_ctx.load_extra_identities_from_json();
        let guest_c = NetworkIdentity::new("test-net".to_string(), "guest-c".to_string());
        assert!(global_ctx.is_valid_network_identity(&guest_c));
        std::fs::write(&file, "not json").unwrap();
        global_ctx.load_extra_identities_from_json();
        assert!(global_ctx.is_valid_network_identity(&guest_c));
        std::fs::remove_file(&file).unwrap();
        global_ctx.load_extra_identities_from_json();
        assert!(global_ctx.is_valid_network_identity(&guest_c));
    }

    pub fn get_mock_global_ctx_with_network(
        network_identy: Option<NetworkIdentity>,
    ) -> ArcGlobalCtx {
        let config_fs = TomlConfigLoader::default();
        config_fs.set_inst_name(format!("test_{}", config_fs.get_id()));
        config_fs.set_network_identity(network_identy.unwrap_or_default());

        let ctx = Arc::new(GlobalCtx::new(config_fs));
        ctx.replace_stun_info_collector(Box::new(MockStunInfoCollector {
            udp_nat_type: NatType::Unknown,
        }));
        ctx
    }

    pub fn get_mock_global_ctx() -> ArcGlobalCtx {
        get_mock_global_ctx_with_network(None)
    }
}

/// Derive the 128-bit data-plane cipher key from a network secret. This must
/// stay byte-for-byte identical to the historical get_128_key() so that nodes
/// running different fork versions remain compatible.
pub fn derive_128_key_from_secret(secret: &str) -> [u8; 16] {
    let mut key = [0u8; 16];
    let mut hasher = DefaultHasher::new();
    hasher.write(secret.as_bytes());
    key[0..8].copy_from_slice(&hasher.finish().to_be_bytes());
    hasher.write(&key[0..8]);
    key[8..16].copy_from_slice(&hasher.finish().to_be_bytes());
    hasher.write(&key[0..16]);
    key
}

/// Derive the 256-bit data-plane cipher key from a network secret. Same
/// compatibility constraint as derive_128_key_from_secret.
pub fn derive_256_key_from_secret(secret: &str) -> [u8; 32] {
    let mut key = [0u8; 32];
    let mut hasher = DefaultHasher::new();
    hasher.write(secret.as_bytes());
    hasher.write(b"easytier-256bit-key"); // 添加固定盐值以区分128位和256位密钥

    // 生成32字节密钥
    for i in 0..4 {
        let chunk_start = i * 8;
        let chunk_end = chunk_start + 8;
        hasher.write(&key[0..chunk_start]);
        hasher.write(&[i as u8]); // 添加索引以确保每个8字节块都不同
        key[chunk_start..chunk_end].copy_from_slice(&hasher.finish().to_be_bytes());
    }
    key
}
