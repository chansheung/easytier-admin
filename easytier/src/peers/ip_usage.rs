//! Per-IP traffic usage accounting (traffic accounting blueprint, D1–D5).
//!
//! Counts plaintext inner IPv4 packet bytes exchanged between normal user IPs
//! and this node's own virtual IPv4 address. `up` is user→agent, `down` is
//! agent→user; both are per-period increments reported to the admin panel.
//!
//! The counting table is a fixed-capacity lock-free open-addressing hash table
//! keyed by the IPv4 address: the record path takes no locks and performs no
//! allocation. A relay node never decrypts forwarded packets, so it cannot
//! double count.
//!
//! Attribution rule (D3): a packet is accounted only when one end equals this
//! node's own virtual IPv4 and the other end is a unicast IPv4 inside the
//! virtual network range, different from this node itself, and outside every
//! configured proxy network. Broadcast/multicast, the network address, IPv6,
//! exit-node destinations, proxy-network hosts and packets shorter than a
//! bare IPv4 header are never accounted.
//!
//! Control-plane traffic between this node and the admin panel (the 30s
//! whitelist pull / usage report sent to the host of `ADMIN_API_URL`) also
//! flows through the virtual network, but the admin address is not a normal
//! user: it is passed into the recorder as an explicit exclusion and never
//! produces a usage row (see [`ADMIN_API_URL_ENV`]).

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use cidr::{Ipv4Cidr, Ipv4Inet};
use pnet::packet::ipv4::Ipv4Packet;

use crate::common::global_ctx::ArcGlobalCtx;

/// Environment variable that explicitly enables traffic accounting (D7).
/// Anything other than exactly `1` keeps the historic behavior.
pub const TRAFFIC_ACCOUNTING_ENV: &str = "TRAFFIC_ACCOUNTING";

/// Environment variable holding the admin panel base URL the agent reports
/// to, e.g. `http://10.0.10.1:11211`. Its host address is excluded from
/// traffic accounting so control-plane traffic never pollutes user usage.
/// The same variable is read by the report loop in `instance.rs`.
pub const ADMIN_API_URL_ENV: &str = "ADMIN_API_URL";

/// Returns `true` when traffic accounting is enabled via the environment.
pub fn traffic_accounting_enabled() -> bool {
    std::env::var(TRAFFIC_ACCOUNTING_ENV).ok().as_deref() == Some("1")
}

/// Extracts the IPv4 host of an `ADMIN_API_URL`-style URL, e.g.
/// `http://10.0.10.1:11211` -> `10.0.10.1`. Only IPv4 literals are
/// supported: a DNS hostname that resolves inside the virtual network
/// cannot be resolved synchronously here (the virtual DNS may not be up
/// when the recorder is built), so deployments wanting the exclusion must
/// use the literal address.
pub fn admin_api_url_ipv4(url: &str) -> Option<Ipv4Addr> {
    let url = url::Url::parse(url.trim()).ok()?;
    url.host_str()?.parse::<Ipv4Addr>().ok()
}

/// One usage entry: per-period byte increments for a user IP.
/// `up` = user→agent, `down` = agent→user (D6: up is the user perspective).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageEntry {
    pub ip: Ipv4Addr,
    pub up: u64,
    pub down: u64,
}

/// Tag bit distinguishing an occupied slot key from an empty slot. With this
/// bit every possible IPv4 (including 0.0.0.0) maps to a non-zero key.
const KEY_TAG: u64 = 1 << 63;

/// Table size upper bound: 2^18 slots (~6 MiB) gives 4x oversubscription for
/// a /16 virtual network. Larger virtual networks are capped; keys beyond the
/// cap overflow into the unassigned bucket.
const MAX_SLOTS: usize = 1 << 18;

/// Table size lower bound, so tiny networks still get a sane table.
const MIN_SLOTS: usize = 16;

struct Slot {
    /// `0` = empty, otherwise `(ip.to_bits() as u64) | KEY_TAG`. Once written,
    /// a key never changes (slots are never freed), so concurrent probes
    /// converge on a single slot per key through one CAS.
    key: AtomicU64,
    up: AtomicU64,
    down: AtomicU64,
}

/// Fixed-capacity lock-free open-addressing table: IPv4 → (up, down) counters.
pub struct IpUsageTable {
    slots: Box<[Slot]>,
    /// `slots.len() - 1`; `slots.len()` is a power of two.
    mask: usize,
    /// Right-shift applied to the multiplicative hash before masking.
    shift: u32,
    unassigned_up: AtomicU64,
    unassigned_down: AtomicU64,
    overflow_logged: AtomicBool,
}

impl IpUsageTable {
    /// Creates a table sized for at least `min_slots` keys (rounded up to a
    /// power of two, clamped to `[MIN_SLOTS, MAX_SLOTS]`). The clamp runs
    /// before `next_power_of_two` so an extreme `min_slots` cannot overflow
    /// the rounding step.
    pub fn new(min_slots: usize) -> Self {
        let slots = MIN_SLOTS
            .max(min_slots)
            .min(MAX_SLOTS)
            .next_power_of_two();
        Self {
            slots: (0..slots)
                .map(|_| Slot {
                    key: AtomicU64::new(0),
                    up: AtomicU64::new(0),
                    down: AtomicU64::new(0),
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            mask: slots - 1,
            shift: 64 - slots.trailing_zeros(),
            unassigned_up: AtomicU64::new(0),
            unassigned_down: AtomicU64::new(0),
            overflow_logged: AtomicBool::new(false),
        }
    }

    #[inline]
    fn start_index(&self, ip: Ipv4Addr) -> usize {
        // Knuth multiplicative hash of the 32-bit address; the high bits are
        // the well-mixed ones, so shift them down before masking.
        let h = (ip.to_bits() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        ((h >> self.shift) as usize) & self.mask
    }

    /// Finds the slot for `ip`, inserting the key if the table has room.
    /// Lock-free; allocates nothing.
    #[inline]
    fn slot_for(&self, ip: Ipv4Addr) -> Option<&Slot> {
        let key = (ip.to_bits() as u64) | KEY_TAG;
        let mut idx = self.start_index(ip);
        // The chain wraps around, so after slots.len() probes every slot was
        // visited: the table is full.
        for _ in 0..self.slots.len() {
            let slot = &self.slots[idx];
            let cur = slot.key.load(Ordering::Relaxed);
            if cur == key {
                return Some(slot);
            }
            if cur != 0 {
                idx = (idx + 1) & self.mask;
                continue;
            }
            // Empty slot: try to claim it for this key. The loser re-reads the
            // key: either it is ours (the winner installed it) or a different
            // key, in which case probing continues past it.
            match slot.key.compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Some(slot),
                Err(actual) => {
                    if actual == key {
                        return Some(slot);
                    }
                    idx = (idx + 1) & self.mask;
                }
            }
        }
        None
    }

    /// Finds an existing slot for `ip` without inserting.
    #[inline]
    fn find(&self, ip: Ipv4Addr) -> Option<&Slot> {
        let key = (ip.to_bits() as u64) | KEY_TAG;
        let mut idx = self.start_index(ip);
        for _ in 0..self.slots.len() {
            let slot = &self.slots[idx];
            let cur = slot.key.load(Ordering::Relaxed);
            if cur == key {
                return Some(slot);
            }
            if cur == 0 {
                // Keys are never removed, so an empty slot terminates the
                // chain.
                return None;
            }
            idx = (idx + 1) & self.mask;
        }
        None
    }

    #[inline]
    fn record(&self, ip: Ipv4Addr, up: u64, down: u64) {
        match self.slot_for(ip) {
            Some(slot) => {
                if up != 0 {
                    slot.up.fetch_add(up, Ordering::Relaxed);
                }
                if down != 0 {
                    slot.down.fetch_add(down, Ordering::Relaxed);
                }
            }
            None => {
                self.unassigned_up.fetch_add(up, Ordering::Relaxed);
                self.unassigned_down.fetch_add(down, Ordering::Relaxed);
                if !self.overflow_logged.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        capacity = self.slots.len(),
                        "ip usage table is full; further ips are counted as unassigned"
                    );
                }
            }
        }
    }

    /// Records `up` (user→agent) bytes for `ip`.
    #[inline]
    pub fn record_rx(&self, ip: Ipv4Addr, bytes: u64) {
        self.record(ip, bytes, 0);
    }

    /// Records `down` (agent→user) bytes for `ip`.
    #[inline]
    pub fn record_tx(&self, ip: Ipv4Addr, bytes: u64) {
        self.record(ip, 0, bytes);
    }

    /// Snapshot of all entries with non-zero counters. Entries whose counters
    /// returned to zero after a `commit` are omitted, so an idle table yields
    /// an empty snapshot.
    pub fn take_snapshot(&self) -> Vec<UsageEntry> {
        let mut ret = Vec::new();
        for slot in self.slots.iter() {
            let key = slot.key.load(Ordering::Relaxed);
            if key == 0 {
                continue;
            }
            let up = slot.up.load(Ordering::Relaxed);
            let down = slot.down.load(Ordering::Relaxed);
            if up == 0 && down == 0 {
                continue;
            }
            ret.push(UsageEntry {
                ip: Ipv4Addr::from(key as u32),
                up,
                down,
            });
        }
        ret
    }

    /// Subtracts a successfully reported snapshot (D5: `fetch_sub` of the
    /// reported amounts). Bytes recorded between `take_snapshot` and `commit`
    /// stay in the table. Every snapshot must be committed at most once.
    pub fn commit(&self, snapshot: &[UsageEntry]) {
        for entry in snapshot {
            let Some(slot) = self.find(entry.ip) else {
                continue;
            };
            if entry.up != 0 {
                slot.up.fetch_sub(entry.up, Ordering::Relaxed);
            }
            if entry.down != 0 {
                slot.down.fetch_sub(entry.down, Ordering::Relaxed);
            }
        }
    }

    /// `(up, down)` bytes that could not be attributed because the table is
    /// full.
    pub fn unassigned(&self) -> (u64, u64) {
        (
            self.unassigned_up.load(Ordering::Relaxed),
            self.unassigned_down.load(Ordering::Relaxed),
        )
    }

    /// Number of occupied slots (diagnostics/tests).
    pub fn occupied(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.key.load(Ordering::Relaxed) != 0)
            .count()
    }
}

/// Attribution rule (D3) plus plaintext inner-IPv4 parsing on top of
/// [`IpUsageTable`]. Owned by the [`crate::peers::peer_manager::PeerManager`].
pub struct IpUsageRecorder {
    table: IpUsageTable,
    my_ipv4: Ipv4Addr,
    my_inet: Ipv4Inet,
    proxy_cidrs: Vec<Ipv4Cidr>,
    /// Individually excluded addresses, currently only the admin report
    /// target (control-plane traffic, not a user). Exact-match only, so
    /// every other IP is unaffected.
    excluded_ips: Vec<Ipv4Addr>,
}

impl IpUsageRecorder {
    /// Builds a recorder for `my_inet` with the given proxy networks and
    /// individually excluded addresses. The table capacity is `4 x` the
    /// number of addresses in the virtual network (D4), clamped to the
    /// global bounds.
    pub fn new(
        my_inet: Ipv4Inet,
        proxy_cidrs: Vec<Ipv4Cidr>,
        excluded_ips: Vec<Ipv4Addr>,
    ) -> Self {
        let network_length = my_inet.network_length() as u32;
        // 4x addresses of the virtual network, i.e. 1 << (34 - len) for
        // len <= 32. For very short prefixes (len <= 2) the shift amount
        // reaches 32+, which overflows the usize shift range on 32-bit
        // targets (and the result is far beyond MAX_SLOTS anyway), so cap
        // directly instead of shifting.
        let slots = if network_length <= 2 {
            MAX_SLOTS
        } else {
            (1usize << (34 - network_length)).min(MAX_SLOTS)
        };
        Self {
            table: IpUsageTable::new(slots),
            my_ipv4: my_inet.address(),
            my_inet,
            proxy_cidrs,
            excluded_ips,
        }
    }

    /// Builds a recorder from the global context, or `None` when this node
    /// has no virtual IPv4 (e.g. DHCP has not assigned one yet). The proxy
    /// network list is snapshotted once here so the record path never locks;
    /// proxy networks are startup-time configuration. The host of
    /// `ADMIN_API_URL` (the whitelist pull / usage report target) is added
    /// to the exclusion list: its control-plane traffic with this node must
    /// never show up as user usage.
    pub fn from_global_ctx(global_ctx: &ArcGlobalCtx) -> Option<Self> {
        let my_inet = global_ctx.get_ipv4()?;
        let proxy_cidrs = global_ctx
            .config
            .get_proxy_cidrs()
            .into_iter()
            .map(|p| p.cidr)
            .collect();
        let mut excluded_ips = Vec::new();
        if let Ok(admin_url) = std::env::var(ADMIN_API_URL_ENV) {
            match admin_api_url_ipv4(&admin_url) {
                Some(admin_ip) => {
                    tracing::info!(
                        admin_ip = %admin_ip,
                        "excluding admin report target from traffic accounting"
                    );
                    excluded_ips.push(admin_ip);
                }
                None => {
                    // A host outside the virtual network is never
                    // accountable anyway; only a virtual-network host can
                    // pollute the usage table, and only IPv4 literals can be
                    // excluded.
                    tracing::warn!(
                        url = %admin_url,
                        "ADMIN_API_URL host is not an IPv4 literal; its traffic cannot be excluded from traffic accounting"
                    );
                }
            }
        }
        Some(Self::new(my_inet, proxy_cidrs, excluded_ips))
    }

    /// The node's own virtual IPv4.
    pub fn my_ipv4(&self) -> Ipv4Addr {
        self.my_ipv4
    }

    /// True when `ip` was passed in as an individually excluded address
    /// (the admin report target).
    pub fn is_excluded(&self, ip: Ipv4Addr) -> bool {
        self.excluded_ips.contains(&ip)
    }

    /// True when `agent_side` is this node's own virtual IPv4 and `user` is
    /// an accountable normal-user IP (D3).
    #[inline]
    fn is_accountable(&self, agent_side: Ipv4Addr, user: Ipv4Addr) -> bool {
        agent_side == self.my_ipv4
            && user != self.my_ipv4
            && self.my_inet.contains(&user)
            && !user.is_broadcast()
            && !user.is_multicast()
            && user != self.my_inet.first_address()
            && user != self.my_inet.last_address()
            && !self.proxy_cidrs.iter().any(|c| c.contains(&user))
            && !self.excluded_ips.contains(&user)
    }

    /// Accounts a decrypted plaintext inner IPv4 packet received from a peer
    /// (user→agent, `up`). Byte metric is the inner IP packet length (D1).
    /// No-op for non-accountable packets.
    #[inline]
    pub fn record_rx_packet(&self, payload: &[u8]) {
        let Some(pkt) = Ipv4Packet::new(payload) else {
            return; // shorter than a bare IPv4 header
        };
        if pkt.get_version() != 4 {
            return; // e.g. inner IPv6
        }
        let user = pkt.get_source();
        let agent_side = pkt.get_destination();
        if self.is_accountable(agent_side, user) {
            self.table.record_rx(user, payload.len() as u64);
        }
    }

    /// Accounts a plaintext inner IPv4 packet about to be sent to a peer
    /// (agent→user, `down`). No-op for non-accountable packets.
    #[inline]
    pub fn record_tx_packet(&self, payload: &[u8]) {
        let Some(pkt) = Ipv4Packet::new(payload) else {
            return;
        };
        if pkt.get_version() != 4 {
            return;
        }
        let agent_side = pkt.get_source();
        let user = pkt.get_destination();
        if self.is_accountable(agent_side, user) {
            self.table.record_tx(user, payload.len() as u64);
        }
    }

    /// See [`IpUsageTable::take_snapshot`].
    pub fn take_snapshot(&self) -> Vec<UsageEntry> {
        self.table.take_snapshot()
    }

    /// See [`IpUsageTable::commit`].
    pub fn commit(&self, snapshot: &[UsageEntry]) {
        self.table.commit(snapshot)
    }

    /// See [`IpUsageTable::unassigned`].
    pub fn unassigned(&self) -> (u64, u64) {
        self.table.unassigned()
    }
}

/// Shared recorder handle owned by the peer manager.
pub type ArcIpUsageRecorder = Arc<IpUsageRecorder>;

#[cfg(test)]
mod tests {
    use super::*;
    use pnet::packet::ipv4::MutableIpv4Packet;
    use std::sync::Barrier;

    /// Control variables for the child-process probes below: set by the
    /// parent tests, absent in a normal full-suite run.
    const ENV_PROBE_EXPECT: &str = "IP_USAGE_PROBE_EXPECT";
    const ENV_PROBE_ADMIN_URL: &str = "IP_USAGE_PROBE_ADMIN_URL";

    fn make_ipv4_packet(src: Ipv4Addr, dst: Ipv4Addr, payload_len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; 20 + payload_len];
        let mut pkt = MutableIpv4Packet::new(&mut buf).unwrap();
        pkt.set_version(4);
        pkt.set_header_length(5);
        pkt.set_total_length((20 + payload_len) as u16);
        pkt.set_source(src);
        pkt.set_destination(dst);
        buf
    }

    fn recorder(my_ip: &str) -> IpUsageRecorder {
        IpUsageRecorder::new(my_ip.parse().unwrap(), vec![], vec![])
    }

    fn recorder_with_proxy(my_ip: &str, proxy: &str) -> IpUsageRecorder {
        IpUsageRecorder::new(my_ip.parse().unwrap(), vec![proxy.parse().unwrap()], vec![])
    }

    fn recorder_with_excluded(my_ip: &str, excluded: &str) -> IpUsageRecorder {
        IpUsageRecorder::new(my_ip.parse().unwrap(), vec![], vec![excluded.parse().unwrap()])
    }

    fn sum_entries(entries: &[UsageEntry]) -> (u64, u64) {
        entries.iter().fold((0, 0), |(u, d), e| (u + e.up, d + e.down))
    }

    #[test]
    fn test_ip_usage_single_thread_accumulate() {
        let table = IpUsageTable::new(64);
        let a: Ipv4Addr = "10.0.0.1".parse().unwrap();
        let b: Ipv4Addr = "10.0.0.2".parse().unwrap();
        for i in 0..100u64 {
            table.record_rx(a, i);
            table.record_tx(a, i * 2);
            table.record_tx(b, i);
        }
        let snapshot = table.take_snapshot();
        assert_eq!(snapshot.len(), 2);
        let entry_a = snapshot.iter().find(|e| e.ip == a).unwrap();
        assert_eq!(entry_a.up, 4950);
        assert_eq!(entry_a.down, 9900);
        let entry_b = snapshot.iter().find(|e| e.ip == b).unwrap();
        assert_eq!(entry_b.up, 0);
        assert_eq!(entry_b.down, 4950);
        assert_eq!(table.unassigned(), (0, 0));
    }

    #[test]
    fn test_ip_usage_concurrent_records_sum_exactly() {
        const THREADS: usize = 8;
        const PER_THREAD: u64 = 20_000;
        let table = IpUsageTable::new(256);
        let barrier = Barrier::new(THREADS);
        let ips: Vec<Ipv4Addr> = (1..=32u32)
            .map(|i| Ipv4Addr::from(10 << 24 | i))
            .collect();
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for t in 0..THREADS {
                let table_ptr = &table;
                let ips = &ips;
                let barrier = &barrier;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    for i in 0..PER_THREAD {
                        // every thread touches every ip, up on even threads,
                        // down on odd ones, byte amounts derived per thread
                        let ip = ips[(i as usize) % ips.len()];
                        let bytes = 1 + (t as u64);
                        if t % 2 == 0 {
                            table_ptr.record_rx(ip, bytes);
                        } else {
                            table_ptr.record_tx(ip, bytes);
                        }
                    }
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
        });
        let snapshot = table.take_snapshot();
        assert_eq!(snapshot.len(), ips.len());
        let (up, down) = sum_entries(&snapshot);
        // up recorded by even threads, down by odd threads: thread t adds
        // bytes (1 + t) on each of its PER_THREAD records.
        let expected_up: u64 = [0u64, 2, 4, 6].iter().map(|t| PER_THREAD * (1 + t)).sum();
        let expected_down: u64 = [1u64, 3, 5, 7].iter().map(|t| PER_THREAD * (1 + t)).sum();
        assert_eq!(up, expected_up);
        assert_eq!(down, expected_down);
        assert_eq!(table.unassigned(), (0, 0));
        // each direction's per-ip counts must also be exact: every ip was
        // hit the same number of times
        for e in &snapshot {
            let hits = PER_THREAD / ips.len() as u64;
            let t_sum_up: u64 = [0u64, 2, 4, 6].iter().map(|t| hits * (1 + t)).sum();
            let t_sum_down: u64 = [1u64, 3, 5, 7].iter().map(|t| hits * (1 + t)).sum();
            assert_eq!(e.up, t_sum_up, "ip {} up mismatch", e.ip);
            assert_eq!(e.down, t_sum_down, "ip {} down mismatch", e.ip);
        }
    }

    #[test]
    fn test_ip_usage_snapshot_record_commit_keeps_later_bytes() {
        let table = IpUsageTable::new(64);
        let a: Ipv4Addr = "10.0.0.1".parse().unwrap();
        table.record_rx(a, 100);
        table.record_tx(a, 60);

        let snapshot = table.take_snapshot();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].up, 100);
        assert_eq!(snapshot[0].down, 60);

        // bytes recorded after the snapshot must survive the commit
        table.record_rx(a, 30);
        table.record_tx(a, 45);

        table.commit(&snapshot);

        let after = table.take_snapshot();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].up, 30);
        assert_eq!(after[0].down, 45);

        // committing the zeroed entry reports nothing afterwards
        table.commit(&after);
        assert_eq!(table.take_snapshot().len(), 0);
        // and recording continues from zero
        table.record_rx(a, 7);
        let s = table.take_snapshot();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].up, 7);
    }

    #[test]
    fn test_ip_usage_table_full_no_panic() {
        // minimum table has MIN_SLOTS (16) slots; overflow 64 distinct ips
        let table = IpUsageTable::new(1);
        let mut accounted = 0;
        let mut unaccounted = 0;
        for i in 0..64u32 {
            let ip = Ipv4Addr::from(10 << 24 | i);
            let ok = table.slot_for(ip).is_some();
            table.record_rx(ip, 10);
            table.record_tx(ip, 5);
            if ok {
                accounted += 1;
            } else {
                unaccounted += 1;
            }
        }
        let occupied = table.occupied();
        assert!(occupied <= 16);
        assert_eq!(accounted, occupied);
        assert_eq!(unaccounted, 64 - occupied);
        let (up, down) = table.unassigned();
        assert_eq!(up, unaccounted as u64 * 10);
        assert_eq!(down, unaccounted as u64 * 5);
        // occupied entries are still exactly counted
        let snapshot = table.take_snapshot();
        assert_eq!(snapshot.len(), occupied);
        for e in &snapshot {
            assert_eq!(e.up, 10);
            assert_eq!(e.down, 5);
        }
    }

    #[test]
    fn test_ip_usage_key_collision_converges() {
        // many ips that share hash buckets must each get exact counters
        let table = IpUsageTable::new(16);
        // 10.0.0.i and 10.0.1.i only differ in low hash input bits; use a
        // spread of addresses to force probing
        for i in 1..=12u32 {
            let ip = Ipv4Addr::from(0x0A00_0000 | (i.wrapping_mul(2654435761) % 256));
            for _ in 0..100 {
                table.record_rx(ip, 3);
            }
        }
        let snapshot = table.take_snapshot();
        assert_eq!(snapshot.len(), 12);
        for e in &snapshot {
            assert_eq!(e.up, 300, "ip {}", e.ip);
            assert_eq!(e.down, 0);
        }
    }

    #[test]
    fn test_ip_usage_rx_tx_packet_attribution() {
        let r = recorder("10.144.144.3/24");
        let user: Ipv4Addr = "10.144.144.1".parse().unwrap();
        let me: Ipv4Addr = "10.144.144.3".parse().unwrap();

        // eligible: user -> agent (up)
        let pkt = make_ipv4_packet(user, me, 64);
        r.record_rx_packet(&pkt);
        // eligible: agent -> user (down)
        let pkt = make_ipv4_packet(me, user, 64);
        r.record_tx_packet(&pkt);

        let s = r.take_snapshot();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].ip, user);
        assert_eq!(s[0].up, 84);
        assert_eq!(s[0].down, 84);
    }

    #[test]
    fn test_ip_usage_packet_exclusions() {
        let r = recorder("10.144.144.3/24");
        let user: Ipv4Addr = "10.144.144.1".parse().unwrap();
        let me: Ipv4Addr = "10.144.144.3".parse().unwrap();
        let other_user: Ipv4Addr = "10.144.144.2".parse().unwrap();

        // user -> another user: neither end is the agent ip
        r.record_rx_packet(&make_ipv4_packet(user, other_user, 32));
        // agent -> agent (self)
        r.record_rx_packet(&make_ipv4_packet(me, me, 32));
        // user -> broadcast
        r.record_rx_packet(&make_ipv4_packet(user, "10.144.144.255".parse().unwrap(), 32));
        // user -> global broadcast
        r.record_rx_packet(&make_ipv4_packet(user, "255.255.255.255".parse().unwrap(), 32));
        // multicast dst
        r.record_rx_packet(&make_ipv4_packet(user, "224.0.0.1".parse().unwrap(), 32));
        // outside virtual network (proxy/exit-node style destination)
        r.record_rx_packet(&make_ipv4_packet(user, "10.1.2.4".parse().unwrap(), 32));
        // ipv6 packet (version 6): pnet ipv4 parser still reads it, version
        // check must reject
        let mut v6 = vec![0u8; 40];
        v6[0] = 0x60;
        r.record_rx_packet(&v6);
        // truncated packet (< 20 bytes)
        r.record_rx_packet(&[0x45, 0, 0, 0, 1, 2, 3]);
        // tx side with src from lan behind agent (proxy reply shape)
        r.record_tx_packet(&make_ipv4_packet("10.1.2.4".parse().unwrap(), user, 32));

        assert_eq!(r.take_snapshot().len(), 0);
        assert_eq!(r.unassigned(), (0, 0));
    }

    #[test]
    fn test_ip_usage_proxy_cidr_excluded() {
        // proxy network overlapping the virtual network must be excluded
        let r = recorder_with_proxy("10.144.144.3/24", "10.144.144.128/25");
        let me: Ipv4Addr = "10.144.144.3".parse().unwrap();
        let normal_user: Ipv4Addr = "10.144.144.1".parse().unwrap();
        let proxy_user: Ipv4Addr = "10.144.144.200".parse().unwrap();

        r.record_rx_packet(&make_ipv4_packet(normal_user, me, 16));
        r.record_rx_packet(&make_ipv4_packet(proxy_user, me, 16));

        let s = r.take_snapshot();
        assert_eq!(s.len(), 1, "{:?}", s);
        assert_eq!(s[0].ip, normal_user);
        assert_eq!(s[0].up, 36);
    }

    #[test]
    fn test_ip_usage_capacity_from_network_length() {
        // /24 -> 4 * 256 = 1024 slots
        let r = recorder("10.0.0.1/24");
        assert_eq!(r.table.slots.len(), 1024);
        // /16 -> 4 * 65536 = 262144
        let r16 = IpUsageRecorder::new("10.0.0.1/16".parse().unwrap(), vec![], vec![]);
        assert_eq!(r16.table.slots.len(), 262144);
        // /8 is capped
        let r8 = IpUsageRecorder::new("10.0.0.1/8".parse().unwrap(), vec![], vec![]);
        assert_eq!(r8.table.slots.len(), MAX_SLOTS);
    }

    #[test]
    fn test_ip_usage_short_prefix_no_shift_overflow() {
        // prefixes shorter than /3 must not overflow the capacity shift
        // (1 << (34 - len) leaves the usize shift range on 32-bit targets
        // for len <= 2); they are capped to MAX_SLOTS instead.
        for prefix in ["/31", "/24", "/4", "/3", "/2", "/1", "/0"] {
            let inet: Ipv4Inet = format!("10.0.0.1{}", prefix).parse().unwrap();
            let r = IpUsageRecorder::new(inet, vec![], vec![]);
            assert!(r.table.slots.len() <= MAX_SLOTS);
        }
        let r0 = IpUsageRecorder::new("10.0.0.1/0".parse().unwrap(), vec![], vec![]);
        assert_eq!(r0.table.slots.len(), MAX_SLOTS);
        let r1 = IpUsageRecorder::new("10.0.0.1/1".parse().unwrap(), vec![], vec![]);
        assert_eq!(r1.table.slots.len(), MAX_SLOTS);
        let r2 = IpUsageRecorder::new("10.0.0.1/2".parse().unwrap(), vec![], vec![]);
        assert_eq!(r2.table.slots.len(), MAX_SLOTS);
    }

    #[test]
    fn test_ip_usage_table_new_clamps_extreme_capacity() {
        // a huge min_slots must clamp instead of overflowing
        // next_power_of_two (which would wrap to 0 slots in release and
        // underflow the mask computation).
        let t = IpUsageTable::new(usize::MAX);
        assert_eq!(t.slots.len(), MAX_SLOTS);
        assert_eq!(t.occupied(), 0);
    }

    #[test]
    fn test_ip_usage_network_address_excluded() {
        // x.x.x.0 (the network address) must not be accounted as a user
        let r = recorder("10.144.144.3/24");
        let me: Ipv4Addr = "10.144.144.3".parse().unwrap();
        let network_addr: Ipv4Addr = "10.144.144.0".parse().unwrap();
        r.record_rx_packet(&make_ipv4_packet(network_addr, me, 32));
        r.record_tx_packet(&make_ipv4_packet(me, network_addr, 32));
        assert_eq!(r.take_snapshot().len(), 0);
        assert_eq!(r.unassigned(), (0, 0));
    }

    #[test]
    fn test_admin_api_url_ipv4_parsing() {
        let a: Ipv4Addr = "10.0.10.1".parse().unwrap();
        // host with port and path
        assert_eq!(admin_api_url_ipv4("http://10.0.10.1:11211"), Some(a));
        assert_eq!(
            admin_api_url_ipv4("http://10.0.10.1:11211/api/v1/admin/peers/report"),
            Some(a)
        );
        // default port, trailing slash, https
        assert_eq!(admin_api_url_ipv4("http://10.0.10.1/"), Some(a));
        assert_eq!(admin_api_url_ipv4("https://10.0.10.1"), Some(a));
        // surrounding whitespace is tolerated
        assert_eq!(admin_api_url_ipv4("  http://10.0.10.1:11211  "), Some(a));
        // hostnames / malformed urls yield no exclusion
        assert_eq!(admin_api_url_ipv4("http://admin.example.com:11211"), None);
        assert_eq!(admin_api_url_ipv4("http://[::1]:11211"), None);
        assert_eq!(admin_api_url_ipv4("10.0.10.1:11211"), None);
        assert_eq!(admin_api_url_ipv4("not a url"), None);
        assert_eq!(admin_api_url_ipv4(""), None);
    }

    #[test]
    fn test_ip_usage_admin_target_excluded() {
        // the admin virtual ip (report/whitelist target) is excluded in both
        // directions and never produces a usage row; other user ips are
        // unaffected (the exclusion is an exact match, not a cidr).
        let r = recorder_with_excluded("10.0.10.2/24", "10.0.10.1");
        let me: Ipv4Addr = "10.0.10.2".parse().unwrap();
        let admin: Ipv4Addr = "10.0.10.1".parse().unwrap();
        let user: Ipv4Addr = "10.0.10.5".parse().unwrap();
        assert!(r.is_excluded(admin));
        assert!(!r.is_excluded(user));

        // report request agent -> admin and response admin -> agent:
        // control-plane traffic, must not be accounted
        r.record_tx_packet(&make_ipv4_packet(me, admin, 100));
        r.record_rx_packet(&make_ipv4_packet(admin, me, 200));
        assert_eq!(r.take_snapshot().len(), 0);
        assert_eq!(r.unassigned(), (0, 0));

        // normal user next to the excluded admin is still counted exactly
        r.record_rx_packet(&make_ipv4_packet(user, me, 16));
        r.record_tx_packet(&make_ipv4_packet(me, user, 32));
        let s = r.take_snapshot();
        assert_eq!(s.len(), 1, "{:?}", s);
        assert_eq!(s[0].ip, user);
        assert_eq!(s[0].up, 20 + 16);
        assert_eq!(s[0].down, 20 + 32);
    }

    #[test]
    fn test_ip_usage_traffic_accounting_env_flag() {
        // Mutating the process env here would race with tests running in
        // parallel that read it in PeerManager::new (a transient "1" flips
        // their accounting on and breaks e.g. the switch-off assertions in
        // peers::tests). serial_test::serial only serializes other
        // serial tests, so this runs every case in a child test process
        // instead: the parent process env is never touched.
        let exe = std::env::current_exe().unwrap();
        for (value, expected) in [
            (Some("1"), true),
            (Some("true"), false),
            (Some(""), false),
            (None, false),
        ] {
            let mut cmd = std::process::Command::new(&exe);
            cmd.arg("--exact")
                .arg("peers::ip_usage::tests::test_ip_usage_env_flag_probe");
            match value {
                Some(v) => {
                    cmd.env(TRAFFIC_ACCOUNTING_ENV, v);
                }
                None => {
                    cmd.env_remove(TRAFFIC_ACCOUNTING_ENV);
                }
            }
            cmd.env(ENV_PROBE_EXPECT, if expected { "1" } else { "0" });
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "env case {:?} failed, stdout: {}, stderr: {}",
                value,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }
    }

    /// Child-side probe for [`test_ip_usage_traffic_accounting_env_flag`]:
    /// asserts in the child process env (set by the parent). A normal
    /// full-suite run has no `ENV_PROBE_EXPECT` and the probe is a no-op.
    #[test]
    fn test_ip_usage_env_flag_probe() {
        let Ok(expect) = std::env::var(ENV_PROBE_EXPECT) else {
            return;
        };
        assert_eq!(traffic_accounting_enabled(), expect == "1");
    }

    #[test]
    fn test_ip_usage_admin_url_exclusion_from_env() {
        // The recorder built from the global ctx must pick up the
        // ADMIN_API_URL host as an exclusion. ADMIN_API_URL is env state,
        // so the assertion itself runs in a child test process.
        let exe = std::env::current_exe().unwrap();
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--exact")
            .arg("peers::ip_usage::tests::test_ip_usage_admin_url_wiring_probe")
            .env(ADMIN_API_URL_ENV, "http://10.0.10.1:11211")
            .env(ENV_PROBE_ADMIN_URL, "1")
            .env_remove(TRAFFIC_ACCOUNTING_ENV);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "admin url wiring probe failed, stdout: {}, stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    /// Child-side probe for [`test_ip_usage_admin_url_exclusion_from_env`]:
    /// the parent sets `ADMIN_API_URL` in the child env before spawning
    /// this test, so the mutation never leaks into parallel tests.
    /// `tokio::test` because building a `GlobalCtx` spawns runtime tasks.
    #[tokio::test]
    async fn test_ip_usage_admin_url_wiring_probe() {
        use crate::common::config::{ConfigLoader, TomlConfigLoader};
        use crate::common::global_ctx::GlobalCtx;

        if std::env::var(ENV_PROBE_ADMIN_URL).is_err() {
            return; // not spawned by the parent test
        }
        let config = TomlConfigLoader::default();
        config.set_ipv4(Some("10.0.10.2".parse().unwrap()));
        let g = Arc::new(GlobalCtx::new(config));
        let r = IpUsageRecorder::from_global_ctx(&g).expect("recorder with virtual ipv4");

        let me: Ipv4Addr = "10.0.10.2".parse().unwrap();
        let admin: Ipv4Addr = "10.0.10.1".parse().unwrap();
        let user: Ipv4Addr = "10.0.10.5".parse().unwrap();
        assert!(r.is_excluded(admin), "admin url host must be excluded");

        // admin traffic in both directions produces no usage rows
        r.record_rx_packet(&make_ipv4_packet(admin, me, 100));
        r.record_tx_packet(&make_ipv4_packet(me, admin, 100));
        let s = r.take_snapshot();
        assert!(s.iter().all(|e| e.ip != admin), "admin ip in usage: {:?}", s);

        // a normal user next to the admin is still counted
        r.record_rx_packet(&make_ipv4_packet(user, me, 16));
        let s = r.take_snapshot();
        assert_eq!(s.len(), 1, "{:?}", s);
        assert_eq!(s[0].ip, user);
        assert_eq!(s[0].up, 20 + 16);
    }
}
