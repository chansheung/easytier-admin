use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use pnet::packet::ipv4::MutableIpv4Packet;

use crate::{
    common::{
        config::{ConfigLoader, TomlConfigLoader},
        error::Error,
        global_ctx::{
            tests::{get_mock_global_ctx, get_mock_global_ctx_with_network},
            GlobalCtx, NetworkIdentity,
        },
        stun::MockStunInfoCollector,
        PeerId,
    },
    peers::decrypt_fail::DecryptFailPolicy,
    proto::common::NatType,
    tunnel::ring::create_ring_tunnel_pair,
};

use super::{
    create_packet_recv_chan,
    peer_manager::{PeerManager, RouteAlgoType},
};

pub async fn create_mock_peer_manager() -> Arc<PeerManager> {
    let (s, _r) = create_packet_recv_chan();
    let peer_mgr = Arc::new(PeerManager::new(
        RouteAlgoType::Ospf,
        get_mock_global_ctx(),
        s,
    ));
    peer_mgr.run().await.unwrap();
    peer_mgr
}

pub async fn create_mock_peer_manager_with_name(network_name: String) -> Arc<PeerManager> {
    let (s, _r) = create_packet_recv_chan();
    let g =
        get_mock_global_ctx_with_network(Some(NetworkIdentity::new(network_name, "".to_string())));
    let peer_mgr = Arc::new(PeerManager::new(RouteAlgoType::Ospf, g, s));
    peer_mgr.run().await.unwrap();
    peer_mgr
}

/// Load guest identities the production way: write the extra-secrets JSON
/// file and run the loader, so both the accepted identities AND the
/// data-plane cipher secrets are registered. (`set_extra_network_identities`
/// alone leaves the cipher list empty and the peer cannot decrypt guest
/// traffic at all.)
pub fn load_extra_guest_secrets(
    g: &crate::common::global_ctx::ArcGlobalCtx,
    extras: &[NetworkIdentity],
) {
    let rows: Vec<serde_json::Value> = extras
        .iter()
        .map(|i| {
            serde_json::json!({
                "secret": i.network_secret.clone().unwrap_or_default(),
                "expires_at": null,
            })
        })
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("extra_secrets.json");
    std::fs::write(&file, serde_json::to_string(&rows).unwrap()).unwrap();
    g.set_extra_secrets_file(file.to_str().unwrap().to_string());
    g.load_extra_identities_from_json();
}

/// Peer manager with an explicit network identity (main or guest secret),
/// guest-extras and an optional decrypt-fail policy, for the decrypt-failure
/// integration tests. Mirrors `create_mock_peer_manager_with_ipv4` (traffic
/// accounting recorder force-enabled so its snapshot can be asserted).
pub async fn create_mock_peer_manager_with_identity(
    ipv4: &str,
    identity: NetworkIdentity,
    extras: Vec<NetworkIdentity>,
    policy: Option<DecryptFailPolicy>,
) -> Arc<PeerManager> {
    let (s, _r) = create_packet_recv_chan();
    let config = TomlConfigLoader::default();
    config.set_inst_name(format!("test_{}", config.get_id()));
    config.set_network_identity(identity);
    config.set_ipv4(Some(ipv4.parse().unwrap()));
    let g = Arc::new(GlobalCtx::new(config));
    g.replace_stun_info_collector(Box::new(MockStunInfoCollector {
        udp_nat_type: NatType::Unknown,
    }));
    load_extra_guest_secrets(&g, &extras);
    let mut peer_mgr = PeerManager::new(RouteAlgoType::Ospf, g, s);
    assert!(peer_mgr.enable_ip_usage_recorder_for_test());
    if let Some(policy) = policy {
        peer_mgr.set_decrypt_fail_policy_for_test(policy);
    }
    let peer_mgr = Arc::new(peer_mgr);
    peer_mgr.run().await.unwrap();
    peer_mgr
}

pub async fn connect_peer_manager(client: Arc<PeerManager>, server: Arc<PeerManager>) {
    let (a_ring, b_ring) = create_ring_tunnel_pair();
    let a_mgr_copy = client.clone();
    tokio::spawn(async move {
        a_mgr_copy.add_client_tunnel(a_ring, false).await.unwrap();
    });
    let b_mgr_copy = server.clone();
    tokio::spawn(async move {
        b_mgr_copy.add_tunnel_as_server(b_ring, true).await.unwrap();
    });
}

pub async fn wait_route_appear_with_cost(
    peer_mgr: Arc<PeerManager>,
    node_id: PeerId,
    cost: Option<i32>,
) -> Result<(), Error> {
    let now = std::time::Instant::now();
    while now.elapsed().as_secs() < 5 {
        let route = peer_mgr.list_routes().await;
        if route
            .iter()
            .any(|r| r.peer_id == node_id && (cost.is_none() || r.cost == cost.unwrap()))
        {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Err(Error::NotFound)
}

pub async fn wait_route_appear(
    peer_mgr: Arc<PeerManager>,
    target_peer: Arc<PeerManager>,
) -> Result<(), Error> {
    wait_route_appear_with_cost(peer_mgr.clone(), target_peer.my_peer_id(), None).await?;
    wait_route_appear_with_cost(target_peer, peer_mgr.my_peer_id(), None).await
}

/// In-process (no netns / no root) three-node topology for traffic
/// accounting tests: `a` and `b` are directly connected, `c` reaches `a`
/// through `b` acting as relay, mirroring the netns three_node topology.
mod ip_usage_tests {
    use super::*;

    async fn create_mock_peer_manager_with_ipv4(
        ipv4: Option<&str>,
        proxy_cidr: Option<&str>,
        enable_usage: bool,
    ) -> Arc<PeerManager> {
        let (s, _r) = create_packet_recv_chan();
        let config = TomlConfigLoader::default();
        config.set_inst_name(format!("test_{}", config.get_id()));
        if let Some(ipv4) = ipv4 {
            config.set_ipv4(Some(ipv4.parse().unwrap()));
        }
        if let Some(proxy_cidr) = proxy_cidr {
            config
                .add_proxy_cidr(proxy_cidr.parse().unwrap(), None)
                .unwrap();
        }
        let g = Arc::new(GlobalCtx::new(config));
        g.replace_stun_info_collector(Box::new(MockStunInfoCollector {
            udp_nat_type: NatType::Unknown,
        }));
        let mut peer_mgr = PeerManager::new(RouteAlgoType::Ospf, g, s);
        if enable_usage {
            assert!(
                peer_mgr.enable_ip_usage_recorder_for_test(),
                "recorder must be created when ipv4 exists"
            );
        }
        let peer_mgr = Arc::new(peer_mgr);
        peer_mgr.run().await.unwrap();
        peer_mgr
    }

    /// Builds an inner IPv4 packet shaped like a ping: 20-byte IP header, an
    /// 8-byte transport header (ICMP-echo-like stand-in) plus `payload` data
    /// bytes; the accounted size is therefore 20 + 8 + payload bytes (D1).
    fn make_ipv4_packet(src: Ipv4Addr, dst: Ipv4Addr, payload: usize) -> crate::tunnel::packet_def::ZCPacket {
        let mut buf = vec![0u8; 20 + 8 + payload];
        let mut pkt = MutableIpv4Packet::new(&mut buf).unwrap();
        pkt.set_version(4);
        pkt.set_header_length(5);
        pkt.set_total_length((20 + 8 + payload) as u16);
        pkt.set_next_level_protocol(pnet::packet::ip::IpNextHeaderProtocols::Icmp);
        pkt.set_source(src);
        pkt.set_destination(dst);
        crate::tunnel::packet_def::ZCPacket::new_with_payload(&buf)
    }

    fn make_ipv6_like_packet(payload_len: usize) -> crate::tunnel::packet_def::ZCPacket {
        // version nibble 6: rejected by the ipv4 accounting filter
        let mut buf = vec![0u8; 40 + payload_len];
        buf[0] = 0x60;
        crate::tunnel::packet_def::ZCPacket::new_with_payload(&buf)
    }

    async fn wait_usage<F: Fn(&Vec<crate::peers::ip_usage::UsageEntry>) -> bool + Send>(
        pm: &Arc<PeerManager>,
        timeout: Duration,
        cond: F,
    ) -> Vec<crate::peers::ip_usage::UsageEntry> {
        let recorder = pm.get_ip_usage_recorder().unwrap();
        let now = std::time::Instant::now();
        loop {
            let snapshot = recorder.take_snapshot();
            if cond(&snapshot) {
                return snapshot;
            }
            assert!(
                now.elapsed() < timeout,
                "usage condition not met in {:?}, snapshot: {:?}",
                timeout,
                snapshot
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn test_ip_usage_tx_dropped_without_route_not_counted() {
        // TX accounting must happen only after a destination peer is
        // confirmed: an agent with accounting enabled but no route for the
        // destination drops the packet, and a dropped packet must not
        // produce a down entry.
        let agent = create_mock_peer_manager_with_ipv4(Some("10.144.144.3"), None, true).await;
        let me: Ipv4Addr = "10.144.144.3".parse().unwrap();
        let user: Ipv4Addr = "10.144.144.1".parse().unwrap();
        for _ in 0..3 {
            agent
                .send_msg_by_ip(
                    make_ipv4_packet(me, user, 40),
                    std::net::IpAddr::V4(user),
                )
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let snapshot = agent.get_ip_usage_recorder().unwrap().take_snapshot();
        assert!(
            snapshot.is_empty(),
            "dropped packets must not be accounted: {:?}",
            snapshot
        );

        // sanity: once a route exists, the same send path is accounted
        // (down only: the relay peer has no recorder)
        let peer = create_mock_peer_manager_with_ipv4(Some("10.144.144.2"), None, false).await;
        connect_peer_manager(agent.clone(), peer.clone()).await;
        wait_route_appear(agent.clone(), peer.clone()).await.unwrap();
        let peer_ip: Ipv4Addr = "10.144.144.2".parse().unwrap();
        for _ in 0..2 {
            agent
                .send_msg_by_ip(
                    make_ipv4_packet(me, peer_ip, 40),
                    std::net::IpAddr::V4(peer_ip),
                )
                .await
                .unwrap();
        }
        let snapshot = wait_usage(&agent, Duration::from_secs(5), |s| {
            s.len() == 1 && s[0].ip == peer_ip && s[0].down == 2 * (20 + 8 + 40) as u64
        })
        .await;
        assert_eq!(snapshot.len(), 1);
    }

    #[tokio::test]
    async fn test_ip_usage_relay_scenario() {
        // inst1 (.1) <-> inst2 (.2) direct; inst3 (.3) behind inst2 (relay).
        // inst3 is the accounting "agent"; inst2 also has accounting enabled
        // and must stay empty: a relay never decrypts forwarded packets and
        // never originates them through send_msg_by_ip.
        let inst1 = create_mock_peer_manager_with_ipv4(Some("10.144.144.1"), None, false).await;
        let inst2 = create_mock_peer_manager_with_ipv4(Some("10.144.144.2"), None, true).await;
        let inst3 = create_mock_peer_manager_with_ipv4(Some("10.144.144.3"), None, true).await;

        connect_peer_manager(inst1.clone(), inst2.clone()).await;
        connect_peer_manager(inst3.clone(), inst2.clone()).await;

        wait_route_appear(inst1.clone(), inst2.clone()).await.unwrap();
        wait_route_appear(inst2.clone(), inst3.clone()).await.unwrap();
        wait_route_appear(inst1.clone(), inst3.clone()).await.unwrap();

        // user -> agent request: N packets of 20+8+S inner bytes each
        const N: u64 = 5;
        const S: usize = 100;
        const BYTES_PER_PACKET: u64 = (20 + 8 + S) as u64;
        let user: Ipv4Addr = "10.144.144.1".parse().unwrap();
        let agent: Ipv4Addr = "10.144.144.3".parse().unwrap();
        for _ in 0..N {
            inst1
                .send_msg_by_ip(
                    make_ipv4_packet(user, agent, S),
                    std::net::IpAddr::V4(agent),
                )
                .await
                .unwrap();
        }
        // agent -> user replies
        for _ in 0..N {
            inst3
                .send_msg_by_ip(
                    make_ipv4_packet(agent, user, S),
                    std::net::IpAddr::V4(user),
                )
                .await
                .unwrap();
        }

        // inst3 must show exactly one entry: user .1 with up == down == N * (28 + S)
        let snapshot = wait_usage(&inst3, Duration::from_secs(5), |s| {
            s.len() == 1
                && s[0].ip == user
                && s[0].up == N * BYTES_PER_PACKET
                && s[0].down == N * BYTES_PER_PACKET
        })
        .await;
        assert_eq!(snapshot[0].up, N * BYTES_PER_PACKET);
        assert_eq!(snapshot[0].down, N * BYTES_PER_PACKET);

        // the relay (inst2) must not count anything
        let relay_snapshot = inst2.get_ip_usage_recorder().unwrap().take_snapshot();
        assert_eq!(relay_snapshot.len(), 0, "relay must not account traffic");

        // exclusions via the same relay path: broadcast dst, "proxy" dst and
        // ipv6-looking payloads are delivered to inst3 but must not count
        let before = inst3.get_ip_usage_recorder().unwrap().take_snapshot();
        let (up_before, down_before) = before
            .iter()
            .fold((0u64, 0u64), |(u, d), e| (u + e.up, d + e.down));
        inst1
            .send_msg_by_ip(
                make_ipv4_packet(user, "10.144.144.255".parse().unwrap(), S),
                std::net::IpAddr::V4(agent),
            )
            .await
            .unwrap();
        inst1
            .send_msg_by_ip(
                make_ipv4_packet(user, "10.1.2.4".parse().unwrap(), S),
                std::net::IpAddr::V4(agent),
            )
            .await
            .unwrap();
        inst1
            .send_msg_by_ip(make_ipv6_like_packet(S), std::net::IpAddr::V4(agent))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = inst3.get_ip_usage_recorder().unwrap().take_snapshot();
        let (up_after, down_after) = after
            .iter()
            .fold((0u64, 0u64), |(u, d), e| (u + e.up, d + e.down));
        assert_eq!((up_before, down_before), (up_after, down_after), "excluded packets must not change accounting, snapshot: {:?}", after);
        assert_eq!(
            inst2.get_ip_usage_recorder().unwrap().take_snapshot().len(),
            0
        );
    }

    #[tokio::test]
    async fn test_ip_usage_p2p_scenario_and_switch_off() {
        // direct p2p: user inst1 (.1) -> agent inst2 (.2)
        let inst1 = create_mock_peer_manager_with_ipv4(Some("10.144.144.1"), None, false).await;
        let inst2 = create_mock_peer_manager_with_ipv4(Some("10.144.144.2"), None, true).await;
        connect_peer_manager(inst1.clone(), inst2.clone()).await;
        wait_route_appear(inst1.clone(), inst2.clone()).await.unwrap();

        let user: Ipv4Addr = "10.144.144.1".parse().unwrap();
        let agent: Ipv4Addr = "10.144.144.2".parse().unwrap();
        const N: u64 = 3;
        const S: usize = 56;
        const BYTES_PER_PACKET: u64 = (20 + 8 + S) as u64;
        for _ in 0..N {
            inst1
                .send_msg_by_ip(
                    make_ipv4_packet(user, agent, S),
                    std::net::IpAddr::V4(agent),
                )
                .await
                .unwrap();
        }
        for _ in 0..N {
            inst2
                .send_msg_by_ip(
                    make_ipv4_packet(agent, user, S),
                    std::net::IpAddr::V4(user),
                )
                .await
                .unwrap();
        }

        let snapshot = wait_usage(&inst2, Duration::from_secs(5), |s| {
            s.len() == 1
                && s[0].ip == user
                && s[0].up == N * BYTES_PER_PACKET
                && s[0].down == N * BYTES_PER_PACKET
        })
        .await;
        assert_eq!(snapshot.len(), 1);

        // switch off: a fresh node with a virtual ipv4 but accounting
        // disabled (TRAFFIC_ACCOUNTING unset in the test env) never gets a
        // recorder; exchanging packets with it counts nothing anywhere.
        let inst1_recorder = inst1.get_ip_usage_recorder();
        assert!(inst1_recorder.is_none());
        let inst5 = create_mock_peer_manager_with_ipv4(Some("10.144.144.5"), None, false).await;
        connect_peer_manager(inst1.clone(), inst5.clone()).await;
        wait_route_appear(inst1.clone(), inst5.clone()).await.unwrap();
        let peer5: Ipv4Addr = "10.144.144.5".parse().unwrap();
        for _ in 0..N {
            inst1
                .send_msg_by_ip(
                    make_ipv4_packet(user, peer5, S),
                    std::net::IpAddr::V4(peer5),
                )
                .await
                .unwrap();
            inst5
                .send_msg_by_ip(
                    make_ipv4_packet(peer5, user, S),
                    std::net::IpAddr::V4(user),
                )
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            inst5.get_ip_usage_recorder().is_none(),
            "accounting must stay off without TRAFFIC_ACCOUNTING=1"
        );
        // inst2 is unaffected: only its own user traffic (.1) is in the table
        let snapshot = inst2.get_ip_usage_recorder().unwrap().take_snapshot();
        assert_eq!(snapshot.len(), 1, "{:?}", snapshot);
        assert_eq!(snapshot[0].ip, user);
    }

    #[tokio::test]
    async fn test_ip_usage_proxy_route_scenario() {
        // inst3 announces proxy network 10.1.2.0/24; packets from inst1
        // addressed to 10.1.2.4 are routed to inst3 (via inst2 relay) but
        // must not be accounted: neither end of the inner packet is the
        // agent ip <-> user pair defined by D3.
        let inst1 = create_mock_peer_manager_with_ipv4(Some("10.144.144.1"), None, false).await;
        let inst2 = create_mock_peer_manager_with_ipv4(Some("10.144.144.2"), None, true).await;
        let inst3 =
            create_mock_peer_manager_with_ipv4(Some("10.144.144.3"), Some("10.1.2.0/24"), true)
                .await;

        connect_peer_manager(inst1.clone(), inst2.clone()).await;
        connect_peer_manager(inst3.clone(), inst2.clone()).await;
        wait_route_appear(inst1.clone(), inst2.clone()).await.unwrap();
        wait_route_appear(inst2.clone(), inst3.clone()).await.unwrap();
        wait_route_appear(inst1.clone(), inst3.clone()).await.unwrap();

        // wait until inst1 learned the proxy route to inst3
        let now = std::time::Instant::now();
        loop {
            let routes = inst1.list_routes().await;
            if routes
                .iter()
                .any(|r| r.proxy_cidrs.contains(&"10.1.2.0/24".to_owned()))
            {
                break;
            }
            assert!(now.elapsed() < Duration::from_secs(5), "proxy route not learned: {:?}", routes);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let user: Ipv4Addr = "10.144.144.1".parse().unwrap();
        let lan_host: Ipv4Addr = "10.1.2.4".parse().unwrap();
        for _ in 0..4 {
            inst1
                .send_msg_by_ip(
                    make_ipv4_packet(user, lan_host, 64),
                    std::net::IpAddr::V4(lan_host),
                )
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;

        // nothing accounted anywhere: proxy network hosts are not user ips
        assert_eq!(inst3.get_ip_usage_recorder().unwrap().take_snapshot().len(), 0);
        assert_eq!(inst2.get_ip_usage_recorder().unwrap().take_snapshot().len(), 0);
    }
}

/// In-process integration tests for the sustained decrypt-failure handling
/// (blueprint ①). Topology mirrors the production guest setup: `a` only
/// accepts the main secret, `b` (the agent) accepts the main secret plus a
/// guest identity, `c` is a guest using only its own secret and dials `b`
/// as a CLIENT, exactly like a production guest dialing an agent. `c`'s
/// data-plane packets are end-to-end encrypted with the guest key: the
/// relay `b` forwards them without decrypting, so the decrypt failures (and
/// the marks) happen on `a` only.
mod decrypt_fail_tests {
    use super::*;
    use crate::tunnel::common::tests::wait_for_condition;

    /// Tightened policy: disconnect after 5 failures spanning >= 1s
    /// (production: 20 failures / 10s).
    fn tight_policy() -> DecryptFailPolicy {
        DecryptFailPolicy {
            min_count: 5,
            min_span: Duration::from_secs(1),
            readmit_after: Duration::from_secs(300),
            episode_quiet: Duration::from_secs(600),
        }
    }

    fn make_ipv4_packet(
        src: Ipv4Addr,
        dst: Ipv4Addr,
        payload: usize,
    ) -> crate::tunnel::packet_def::ZCPacket {
        let mut buf = vec![0u8; 20 + 8 + payload];
        let mut pkt = MutableIpv4Packet::new(&mut buf).unwrap();
        pkt.set_version(4);
        pkt.set_header_length(5);
        pkt.set_total_length((20 + 8 + payload) as u16);
        pkt.set_next_level_protocol(pnet::packet::ip::IpNextHeaderProtocols::Icmp);
        pkt.set_source(src);
        pkt.set_destination(dst);
        crate::tunnel::packet_def::ZCPacket::new_with_payload(&buf)
    }

    /// `c` keeps sending inner IPv4 packets to `a`'s virtual IP until the
    /// task is aborted. Returns the join handle.
    fn spawn_packet_sender(
        c: Arc<PeerManager>,
        src: Ipv4Addr,
        dst: Ipv4Addr,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let _ = c
                    .send_msg_by_ip(make_ipv4_packet(src, dst, 64), std::net::IpAddr::V4(dst))
                    .await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
    }

    /// Builds the relay topology a(.1, main only) - b(.2, main+guest extra)
    /// - c(.3, guest only, dials b as client) with `a` using the tight
    /// decrypt-fail policy.
    async fn relay_topology(
        net: &str,
    ) -> (Arc<PeerManager>, Arc<PeerManager>, Arc<PeerManager>) {
        let main = || NetworkIdentity::new(net.to_string(), "main".to_string());
        let guest = || NetworkIdentity::new(net.to_string(), "guest".to_string());

        let a = create_mock_peer_manager_with_identity("10.144.145.1", main(), vec![], Some(tight_policy()))
            .await;
        let b = create_mock_peer_manager_with_identity("10.144.145.2", main(), vec![guest()], None)
            .await;
        let c = create_mock_peer_manager_with_identity("10.144.145.3", guest(), vec![], None)
            .await;

        connect_peer_manager(a.clone(), b.clone()).await;
        // c dials b as a client: the server-side handshake echoes the
        // guest's digest only because b accepts the guest identity, which
        // is what lets a guest with its own secret connect at all.
        connect_peer_manager(c.clone(), b.clone()).await;

        wait_route_appear(a.clone(), b.clone()).await.unwrap();
        wait_route_appear(b.clone(), c.clone()).await.unwrap();
        wait_route_appear(a.clone(), c.clone()).await.unwrap();

        (a, b, c)
    }

    #[tokio::test]
    async fn test_relayed_guest_decrypt_fail_marks_and_drops() {
        let (a, b, c) = relay_topology("df-relay").await;
        let c_id = c.my_peer_id();
        let a_ip: Ipv4Addr = "10.144.145.1".parse().unwrap();
        let c_ip: Ipv4Addr = "10.144.145.3".parse().unwrap();

        let sender = spawn_packet_sender(c.clone(), c_ip, a_ip);

        // a marks the guest as disconnected: >= 5 failures spanning >= 1s
        wait_for_condition(
            || async {
                a.decrypt_fail_tracker()
                    .get(c_id)
                    .map(|e| e.disconnected_at.is_some())
                    .unwrap_or(false)
            },
            Duration::from_secs(10),
        )
        .await;

        // The mark lives in the tracker only, never in the whitelist-owned
        // blocked set (that set is cleared by whitelist changes and the 30s
        // whitelist loop would unblock it).
        assert!(!a.get_global_ctx().is_peer_blocked(c_id));

        // Whitelist activity must not clear the mark: the 30s whitelist
        // loop's unblock_peer, and a whitelist file change + reload (which
        // clears GlobalCtx::blocked_peers) both leave the tracker intact.
        let dir = tempfile::tempdir().unwrap();
        let wl = dir.path().join("whitelist.json");
        a.get_global_ctx()
            .set_ip_whitelist_file(wl.to_str().unwrap().to_string());
        std::fs::write(&wl, r#"[{"ip":"10.144.145.1","hostname":null}]"#).unwrap();
        let _ = a.get_global_ctx().load_ip_whitelist();
        a.get_global_ctx().unblock_peer(c_id);
        std::fs::write(
            &wl,
            r#"[{"ip":"10.144.145.1","hostname":null},{"ip":"10.144.145.2","hostname":null}]"#,
        )
        .unwrap();
        let _ = a.get_global_ctx().load_ip_whitelist();
        assert!(!a.get_global_ctx().is_peer_blocked(c_id));
        assert!(
            a.decrypt_fail_tracker()
                .get(c_id)
                .map(|e| e.disconnected_at.is_some())
                .unwrap_or(false),
            "decrypt-fail mark must survive unblock_peer and whitelist reload"
        );

        // The authorized agent path is unaffected: b still has the guest
        // connection and the route to it (the recheck predicate is the
        // route table, not the peer map, so the mark on a is not pruned).
        wait_for_condition(
            || async { b.get_peer_map().list_peers_with_conn().await.contains(&c_id) },
            Duration::from_secs(3),
        )
        .await;
        wait_route_appear(b.clone(), c.clone()).await.unwrap();

        // a never decrypted c's packets: nothing is accounted on a.
        let snapshot = a.get_ip_usage_recorder().unwrap().take_snapshot();
        assert!(
            snapshot.is_empty(),
            "undecryptable traffic must not be accounted: {:?}",
            snapshot
        );

        sender.abort();
    }

    #[tokio::test]
    async fn test_decrypt_fail_clears_when_scope_widens() {
        let (a, _b, c) = relay_topology("df-widen").await;
        let c_id = c.my_peer_id();
        let a_ip: Ipv4Addr = "10.144.145.1".parse().unwrap();
        let c_ip: Ipv4Addr = "10.144.145.3".parse().unwrap();

        let sender = spawn_packet_sender(c.clone(), c_ip, a_ip);
        wait_for_condition(
            || async {
                a.decrypt_fail_tracker()
                    .get(c_id)
                    .map(|e| e.disconnected_at.is_some())
                    .unwrap_or(false)
            },
            Duration::from_secs(10),
        )
        .await;

        // Widen the scope: a now accepts the guest identity (and its
        // data-plane key, loaded the production way from the secrets
        // file). The secret-set version changes, which clears the whole
        // tracker table (blueprint pitfall 4) - the guest recovers on its
        // next packet, not after the 30s recheck.
        let guest = NetworkIdentity::new("df-widen".to_string(), "guest".to_string());
        load_extra_guest_secrets(&a.get_global_ctx(), &[guest]);

        // within 5s the entry is gone ...
        wait_for_condition(
            || async { a.decrypt_fail_tracker().get(c_id).is_none() },
            Duration::from_secs(5),
        )
        .await;
        // ... and while c keeps sending, it is not re-marked: a decrypts the
        // guest-keyed packets successfully now.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            a.decrypt_fail_tracker().get(c_id).is_none(),
            "successfully decrypting traffic must not re-mark the peer"
        );

        sender.abort();
    }

    #[tokio::test]
    async fn test_direct_guest_conn_closed_on_sustained_decrypt_fail() {
        let main = || NetworkIdentity::new("df-direct".to_string(), "main".to_string());
        let guest = || NetworkIdentity::new("df-direct".to_string(), "guest".to_string());

        // a accepts the guest secret at first, c dials it directly.
        let a = create_mock_peer_manager_with_identity(
            "10.144.145.1",
            main(),
            vec![guest()],
            Some(tight_policy()),
        )
        .await;
        let c =
            create_mock_peer_manager_with_identity("10.144.145.3", guest(), vec![], None).await;
        connect_peer_manager(c.clone(), a.clone()).await;
        wait_route_appear(a.clone(), c.clone()).await.unwrap();

        // Revoke the guest secret: the live connection keeps running but
        // its data-plane packets can no longer be decrypted.
        a.get_global_ctx().set_extra_network_identities(vec![]);

        let c_id = c.my_peer_id();
        let a_ip: Ipv4Addr = "10.144.145.1".parse().unwrap();
        let c_ip: Ipv4Addr = "10.144.145.3".parse().unwrap();
        let sender = spawn_packet_sender(c.clone(), c_ip, a_ip);

        // The decrypt-fail path closes the direct connection well before
        // the 30s identity revalidation could.
        wait_for_condition(
            || async { !a.get_peer_map().list_peers().await.contains(&c_id) },
            Duration::from_secs(5),
        )
        .await;
        assert!(
            a.decrypt_fail_tracker()
                .get(c_id)
                .map(|e| e.disconnected_at.is_some())
                .unwrap_or(false),
            "the connection must have been closed by the decrypt-fail tracker"
        );

        sender.abort();
    }
}

#[tokio::test]
async fn foreign_mgr_stress_test() {
    const FOREIGN_NETWORK_COUNT: i32 = 20;
    const PEER_PER_NETWORK: i32 = 3;
    const PUBLIC_PEER_COUNT: i32 = 3;

    let mut public_peers = Vec::new();
    for _ in 0..PUBLIC_PEER_COUNT {
        public_peers.push(create_mock_peer_manager().await);
    }
    connect_peer_manager(public_peers[0].clone(), public_peers[1].clone()).await;
    connect_peer_manager(public_peers[0].clone(), public_peers[2].clone()).await;
    connect_peer_manager(public_peers[1].clone(), public_peers[2].clone()).await;

    let mut foreigns = Vec::new();

    for i in 0..FOREIGN_NETWORK_COUNT {
        let mut peers = Vec::new();

        let name = format!("foreign-network-test-{}", i);

        for _ in 0..PEER_PER_NETWORK {
            let mgr = create_mock_peer_manager_with_name(name.clone()).await;
            let public_peer_idx = rand::random::<usize>() % public_peers.len();
            connect_peer_manager(mgr.clone(), public_peers[public_peer_idx].clone()).await;
            peers.push(mgr);
        }

        foreigns.push(peers);
    }

    for _ in 0..5 {
        for i in 0..PUBLIC_PEER_COUNT {
            let p = public_peers[i as usize].clone();
            println!(
                "public peer {} routes: {:?}, global_foreign_network: {:?}, peers: {:?}",
                i,
                p.list_routes().await,
                p.list_global_foreign_network().await.foreign_networks.len(),
                p.get_peer_map().list_peers().await
            );
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;

        let new_peer = create_mock_peer_manager().await;
        connect_peer_manager(new_peer.clone(), public_peers[0].clone()).await;
        while let Err(e) = wait_route_appear(public_peers[1].clone(), new_peer.clone()).await {
            println!("wait route ret: {:?}", e);
        }
    }
}
