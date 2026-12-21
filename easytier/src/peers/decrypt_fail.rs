//! Sustained decrypt-failure tracking for the data plane (blueprint ①).
//!
//! Production problem: peers whose guest secret is not accepted here (or
//! enc/non-enc mismatches) keep sending packets this node cannot decrypt;
//! the pre-change behavior logged one ERROR line per packet. This module
//! keeps per-peer failure state so the peer manager can
//! (a) WARN exactly once per episode,
//! (b) disconnect (and drop data-plane packets from) a peer whose failures
//!     are sustained, and
//! (c) re-admit the peer later without re-warning.
//!
//! Design notes (blueprint pitfalls that MUST hold):
//! * The disconnect mark deliberately does NOT go into
//!   `GlobalCtx::blocked_peers`: that set is owned by the IP-whitelist /
//!   quota-ban machinery (30s unblock loop, whitelist-change clears, file
//!   persistence) and would be undone behind our back.
//! * All timestamps are caller-provided `Instant`s; there is no hidden
//!   clock read, so the whole state machine is unit-testable.

use std::{
    collections::HashSet,
    sync::{
        RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use dashmap::DashMap;

use crate::common::PeerId;

/// Thresholds for marking a peer as a sustained decrypt failure. All fields
/// are injectable so tests can tighten them.
#[derive(Clone, Debug)]
pub struct DecryptFailPolicy {
    /// Failures required before disconnecting. >= 20: a container-restart
    /// burst of ~17 failures in <1s must never trip the gate (pitfall ③).
    pub min_count: u64,
    /// The counted failures must span at least this long (dual condition
    /// with `min_count`; the restart burst spans < 1s).
    pub min_span: Duration,
    /// After being disconnected this long, the peer is re-admitted into a
    /// fresh probation episode without a repeated first-WARN.
    pub readmit_after: Duration,
    /// A failure following at least this much quiet starts a new episode
    /// (which warns again).
    pub episode_quiet: Duration,
}

impl Default for DecryptFailPolicy {
    fn default() -> Self {
        Self {
            min_count: 20,
            min_span: Duration::from_secs(10),
            readmit_after: Duration::from_secs(300),
            episode_quiet: Duration::from_secs(600),
        }
    }
}

/// What the peer manager should do about one decrypt failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// First failure of an episode: emit exactly one WARN (with peer_id and
    /// route IPv4) and keep counting.
    FirstWarn,
    /// Failure budget exhausted: emit one WARN, close the peer's direct
    /// connections and drop further packets from it (before decrypt).
    Disconnect,
    /// Everything else: debug-level only.
    Silent,
}

/// Per-peer failure state (snapshot for tests / diagnostics).
#[derive(Clone, Debug)]
pub struct Entry {
    pub first_fail: Instant,
    pub last_fail: Instant,
    pub count: u64,
    /// A WARN was already emitted for the current episode. Kept across
    /// re-admission so a re-admitted peer does not warn again.
    pub warned: bool,
    /// When the peer was disconnected (drop gate active), if it was.
    pub disconnected_at: Option<Instant>,
    /// Packets dropped by the gate since the mark.
    pub dropped: u64,
}

impl Entry {
    /// A fresh episode starting with one failure at `now`.
    fn new_episode(now: Instant) -> Self {
        Self {
            first_fail: now,
            last_fail: now,
            count: 1,
            warned: true,
            disconnected_at: None,
            dropped: 0,
        }
    }
}

/// Per-peer decrypt-failure tracker owned by the `PeerManager`.
///
/// Thread-safe (DashMap + atomics), lock-free on the packet hot path except
/// for the per-peer shard lock while updating one entry.
pub struct DecryptFailTracker {
    policy: RwLock<DecryptFailPolicy>,
    map: DashMap<PeerId, Entry>,
    /// Last observed extra-secrets version; a change clears the whole table
    /// (pitfall ④: widening the guest-secret scope re-admits guests
    /// immediately, without waiting for the recheck).
    last_version: AtomicU64,
}

impl DecryptFailTracker {
    pub fn new(policy: DecryptFailPolicy) -> Self {
        Self {
            policy: RwLock::new(policy),
            map: DashMap::new(),
            last_version: AtomicU64::new(0),
        }
    }

    /// Swap the policy (test hook). Also clears accumulated state: entries
    /// collected under the old thresholds are meaningless under the new
    /// ones.
    pub fn set_policy(&self, policy: DecryptFailPolicy) {
        *self.policy.write().unwrap() = policy;
        self.map.clear();
    }

    fn policy(&self) -> DecryptFailPolicy {
        self.policy.read().unwrap().clone()
    }

    /// Observe the current guest-secret set version. A change clears the
    /// whole table immediately (so a gated peer recovers as soon as its
    /// next packet arrives, pitfall ④). Returns whether the table was
    /// cleared. Called from the packet hot path and from the recheck
    /// routine.
    pub fn note_secrets_version(&self, version: u64) -> bool {
        self.check_version(version)
    }

    fn check_version(&self, version: u64) -> bool {
        let last = self.last_version.load(Ordering::Relaxed);
        if last == version {
            return false;
        }
        // Store first, then clear: a concurrent on_failure either still sees
        // the old version (and clears an already-cleared table, harmless) or
        // the new one. Both orderings leave a consistent post-state.
        self.last_version.store(version, Ordering::Relaxed);
        self.map.clear();
        true
    }

    /// Record one decrypt failure for `peer_id` at `now` (caller-supplied
    /// time) under secrets-set `version`.
    ///
    /// Episode logic: the first failure of an episode returns
    /// [`Decision::FirstWarn`]; failures continue silently until
    /// `count >= min_count` AND `first_fail..now >= min_span` (dual
    /// condition, pitfall ③), which returns [`Decision::Disconnect`] exactly
    /// once; a failure after `episode_quiet` of silence starts a new
    /// episode. A version change clears the table first (pitfall ④).
    pub fn on_failure(&self, peer_id: PeerId, now: Instant, secrets_version: u64) -> Decision {
        self.check_version(secrets_version);
        let policy = self.policy();

        // The entry guard locks one shard for the whole match arm; keep the
        // arms free of other map calls to avoid shard deadlocks.
        match self.map.entry(peer_id) {
            dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                let e = occ.get_mut();
                if now.duration_since(e.last_fail) >= policy.episode_quiet {
                    // Long quiet gap: new episode with a fresh WARN.
                    *e = Entry::new_episode(now);
                    return Decision::FirstWarn;
                }
                if e.disconnected_at.is_some() {
                    // Normally unreachable in the wiring (the gate drops
                    // these packets before decrypt), but stays silent and
                    // keeps counting if a packet slips through.
                    e.last_fail = now;
                    e.count += 1;
                    return Decision::Silent;
                }
                e.last_fail = now;
                e.count += 1;
                if e.count >= policy.min_count
                    && now.duration_since(e.first_fail) >= policy.min_span
                {
                    e.disconnected_at = Some(now);
                    Decision::Disconnect
                } else {
                    Decision::Silent
                }
            }
            dashmap::mapref::entry::Entry::Vacant(vac) => {
                vac.insert(Entry::new_episode(now));
                Decision::FirstWarn
            }
        }
    }

    /// A packet from `peer_id` decrypted fine: clear its entry (the peer is
    /// healthy again). Cheap no-op when the table is empty.
    pub fn on_success(&self, peer_id: PeerId) {
        if self.map.is_empty() {
            return;
        }
        self.map.remove(&peer_id);
    }

    /// Drop gate: whether packets from `peer_id` should be dropped before
    /// attempting decryption. While gated, each call also refreshes
    /// `last_fail` and counts `dropped` (the peer is still misbehaving, so
    /// the episode must not look "quiet").
    pub fn is_disconnected(&self, peer_id: PeerId, now: Instant) -> bool {
        if let Some(mut e) = self.map.get_mut(&peer_id) {
            if e.disconnected_at.is_some() {
                e.last_fail = now;
                e.dropped += 1;
                true
            } else {
                false
            }
        } else {
            false
        }
    }

    /// 30s recheck pass. `known` MUST be the set of peers present in the
    /// route table (NOT the local peer map: relayed guests are not in the
    /// peer map, pitfall ②):
    /// * peers absent from `known` are pruned (they left the network);
    /// * peers disconnected for >= `readmit_after` are re-admitted: the
    ///   episode counters reset but `warned` is kept, so the next failure
    ///   neither re-warns nor instantly re-disconnects.
    /// Returns the number of entries still tracked.
    pub fn recheck(&self, now: Instant, known: &HashSet<PeerId>) -> usize {
        let policy = self.policy();
        self.map.retain(|peer_id, e| {
            if !known.contains(peer_id) {
                return false;
            }
            if let Some(disconnected_at) = e.disconnected_at {
                if now
                    .checked_duration_since(disconnected_at)
                    .unwrap_or_default()
                    >= policy.readmit_after
                {
                    // Re-admit: fresh episode window, keep `warned` and the
                    // drop statistics.
                    *e = Entry {
                        first_fail: now,
                        last_fail: now,
                        count: 0,
                        warned: e.warned,
                        disconnected_at: None,
                        dropped: e.dropped,
                    };
                }
            }
            true
        });
        self.map.len()
    }

    /// Snapshot of one peer's entry (test/diagnostic accessor).
    pub fn get(&self, peer_id: PeerId) -> Option<Entry> {
        self.map.get(&peer_id).map(|e| e.clone())
    }

    /// Number of tracked peers.
    pub fn tracked_len(&self) -> usize {
        self.map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn first_failure_warns() {
        let t = DecryptFailTracker::new(DecryptFailPolicy::default());
        let t0 = t0();
        assert_eq!(t.on_failure(7, t0, 1), Decision::FirstWarn);
        let e = t.get(7).unwrap();
        assert_eq!(e.count, 1);
        assert!(e.warned);
        assert!(e.disconnected_at.is_none());
        // unknown peer is never gated
        assert!(!t.is_disconnected(8, t0));
        assert!(t.get(8).is_none());
    }

    #[test]
    fn startup_burst_below_span_never_disconnects() {
        // The container-restart burst shape (pitfall ③): plenty of failures
        // but all within ~1s. The dual condition (>= min_count AND >=
        // min_span) must keep the gate closed.
        let t = DecryptFailTracker::new(DecryptFailPolicy::default());
        let t0 = t0();
        for i in 0..30u64 {
            let now = t0 + Duration::from_millis(i * 33); // ~1s total span
            let d = t.on_failure(7, now, 1);
            assert_ne!(d, Decision::Disconnect, "burst must never disconnect");
            if i == 0 {
                assert_eq!(d, Decision::FirstWarn);
            } else {
                assert_eq!(d, Decision::Silent);
            }
        }
        assert!(t.get(7).unwrap().disconnected_at.is_none());
        assert!(!t.is_disconnected(7, t0 + Duration::from_secs(2)));
    }

    #[test]
    fn sustained_failures_disconnect_once_then_silent() {
        let t = DecryptFailTracker::new(DecryptFailPolicy::default());
        let t0 = t0();
        let mut disconnects = 0;
        // 500ms apart, 25s total: thresholds met at the 21st failure
        for i in 0..50u64 {
            let now = t0 + Duration::from_millis(i * 500);
            match t.on_failure(7, now, 1) {
                Decision::FirstWarn => assert_eq!(i, 0),
                Decision::Disconnect => disconnects += 1,
                Decision::Silent => {}
            }
        }
        assert_eq!(disconnects, 1, "disconnect must fire exactly once per episode");
        assert!(t.is_disconnected(7, t0 + Duration::from_secs(30)));
        assert!(t.get(7).unwrap().disconnected_at.is_some());
    }

    #[test]
    fn is_disconnected_gate() {
        let t = DecryptFailTracker::new(DecryptFailPolicy::default());
        let t0 = t0();
        // unknown peer: gate closed and no entry is created by the check
        assert!(!t.is_disconnected(7, t0));
        assert!(t.get(7).is_none());
        // 19 failures over 10.8s: count below min_count, still not gated
        for i in 0..19u64 {
            t.on_failure(7, t0 + Duration::from_millis(i * 600), 1);
        }
        assert!(!t.is_disconnected(7, t0 + Duration::from_secs(12)));
        assert!(!t.is_disconnected(8, t0 + Duration::from_secs(12)), "other peers are never gated");
        assert!(t.get(8).is_none());
        // the 20th failure (span 12s) disconnects; the gate then counts
        // dropped packets and refreshes last_fail
        t.on_failure(7, t0 + Duration::from_secs(12), 1);
        let before = t.get(7).unwrap();
        assert!(before.disconnected_at.is_some());
        let gated_at = t0 + Duration::from_secs(13);
        assert!(t.is_disconnected(7, gated_at));
        let after = t.get(7).unwrap();
        assert_eq!(after.dropped, before.dropped + 1);
        assert!(after.last_fail >= gated_at);
    }

    #[test]
    fn recheck_readmits_after_readmit_after_without_rewarn() {
        let t = DecryptFailTracker::new(DecryptFailPolicy::default());
        let t0 = t0();
        for i in 0..21u64 {
            t.on_failure(7, t0 + Duration::from_millis(i * 500), 1);
        }
        // disconnected_at == t0 + 10s
        assert!(t.is_disconnected(7, t0 + Duration::from_secs(11)));
        let known = HashSet::from([7u32]);
        // one second short of readmit_after: still gated
        t.recheck(t0 + Duration::from_secs(309), &known);
        assert!(t.is_disconnected(7, t0 + Duration::from_secs(310)));
        // readmit_after elapsed: re-admitted, gate opens
        t.recheck(t0 + Duration::from_secs(311), &known);
        assert!(!t.is_disconnected(7, t0 + Duration::from_secs(312)));
        // the next failure does NOT warn again (episode reset, warned kept)
        assert_eq!(t.on_failure(7, t0 + Duration::from_secs(313), 1), Decision::Silent);
        // but a re-admitted peer that keeps failing is disconnected again
        // (after a fresh full episode window)
        for i in 1..20u64 {
            t.on_failure(7, t0 + Duration::from_secs(313) + Duration::from_millis(i * 600), 1);
        }
        assert!(t.is_disconnected(7, t0 + Duration::from_secs(330)));
    }

    #[test]
    fn new_episode_after_quiet_rewarns() {
        let t = DecryptFailTracker::new(DecryptFailPolicy::default());
        let t0 = t0();
        assert_eq!(t.on_failure(7, t0, 1), Decision::FirstWarn);
        // quiet below episode_quiet: same episode, silent
        assert_eq!(t.on_failure(7, t0 + Duration::from_secs(599), 1), Decision::Silent);
        // quiet >= episode_quiet: new episode, fresh WARN
        assert_eq!(t.on_failure(7, t0 + Duration::from_secs(1200), 1), Decision::FirstWarn);
        let e = t.get(7).unwrap();
        assert_eq!(e.count, 1);
        assert_eq!(e.first_fail, t0 + Duration::from_secs(1200));
        assert!(e.disconnected_at.is_none());
    }

    #[test]
    fn secrets_version_change_clears() {
        let t = DecryptFailTracker::new(DecryptFailPolicy::default());
        let t0 = t0();
        t.on_failure(7, t0, 10);
        t.on_failure(8, t0, 10);
        t.on_failure(7, t0 + Duration::from_secs(1), 10);
        assert!(t.get(7).is_some());
        assert!(t.get(8).is_some());
        // version bump (guest-secret scope widened/changed): the whole
        // table is cleared first, so this failure starts a fresh episode
        // with a fresh WARN (pitfall ④)
        assert_eq!(t.on_failure(7, t0 + Duration::from_secs(2), 11), Decision::FirstWarn);
        assert!(t.get(8).is_none(), "other peers' entries must be cleared too");
        assert_eq!(t.get(7).unwrap().count, 1);
        // same version again: no clear
        assert_eq!(t.on_failure(9, t0 + Duration::from_secs(3), 11), Decision::FirstWarn);
        assert!(t.get(7).is_some());
        // the gate-path variant (note_secrets_version) clears as well
        t.on_failure(9, t0 + Duration::from_secs(4), 11);
        assert!(t.note_secrets_version(12));
        assert!(t.get(7).is_none());
        assert!(t.get(9).is_none());
        assert!(!t.note_secrets_version(12), "same version must not clear again");
    }

    #[test]
    fn recheck_prunes_unknown_peers() {
        let t = DecryptFailTracker::new(DecryptFailPolicy::default());
        let t0 = t0();
        t.on_failure(7, t0, 1);
        t.on_failure(8, t0, 1);
        t.on_failure(9, t0, 1);
        // `known` models the ROUTE TABLE (pitfall ②): 9 left the network
        let known = HashSet::from([7u32, 8u32]);
        let remaining = t.recheck(t0 + Duration::from_secs(1), &known);
        assert_eq!(remaining, 2);
        assert!(t.get(7).is_some());
        assert!(t.get(8).is_some());
        assert!(t.get(9).is_none(), "peer gone from the route table must be pruned");
    }

    #[test]
    fn success_clears_entry() {
        let t = DecryptFailTracker::new(DecryptFailPolicy::default());
        let t0 = t0();
        t.on_failure(7, t0, 1);
        t.on_failure(7, t0 + Duration::from_secs(1), 1);
        t.on_failure(8, t0 + Duration::from_secs(1), 1);
        assert!(t.get(7).is_some());
        // a successful decrypt clears exactly the succeeding peer
        t.on_success(7);
        assert!(t.get(7).is_none());
        assert!(t.get(8).is_some());
        assert!(!t.is_disconnected(7, t0 + Duration::from_secs(2)));
        // repeated calls are cheap no-ops
        t.on_success(8);
        t.on_success(8);
        assert!(t.get(8).is_none());
        assert_eq!(t.tracked_len(), 0);
    }
}
