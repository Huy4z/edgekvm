//! 确定性内存发现替身测试：多网卡过滤、防火墙自检、关闭发现开关与可信寻回。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use kvm_proto::OsKind;
use kvm_transport::{DiscoveryConfig, DiscoveryInterface, InMemoryDiscoveryHub, LanDiscovery};

fn nic(name: &str, ip: &str, mask: &str) -> DiscoveryInterface {
    DiscoveryInterface::ipv4(name, ip.parse().unwrap(), mask.parse().unwrap())
}

fn config(
    id: kvm_proto::DeviceId,
    name: &str,
    tcp_port: u16,
    trust: &kvm_transport::SharedTrustStore,
) -> DiscoveryConfig {
    DiscoveryConfig::new(id, name, OsKind::Linux, tcp_port, trust.clone())
}

fn laptop_nics(host: u8) -> Vec<DiscoveryInterface> {
    vec![
        nic("eth0", &format!("192.168.1.{host}"), "255.255.255.0"),
        nic("wlan0", &format!("10.0.0.{host}"), "255.255.255.0"),
        nic("docker0", "172.17.0.1", "255.255.0.0"),
        nic("vEthernet (WSL)", "172.20.0.1", "255.255.240.0"),
        nic("tailscale0", "100.64.0.9", "255.192.0.0"),
        DiscoveryInterface { is_up: false, ..nic("eno1", &format!("192.168.2.{host}"), "255.255.255.0") },
    ]
}

#[tokio::test]
async fn multi_nic_filtering_and_firewall_self_check() {
    let hub = InMemoryDiscoveryHub::new();
    let identity_a = kvm_transport::Identity::generate().unwrap();
    let identity_b = kvm_transport::Identity::generate().unwrap();
    let identity_c = kvm_transport::Identity::generate().unwrap();
    let trust_a = support::trust_store("disc-a");
    let trust_b = support::trust_store("disc-b");
    let trust_c = support::trust_store("disc-c");

    let a = hub.register(config(support::device_id(&identity_a), "laptop-a", 24800, &trust_a), laptop_nics(10));
    let b = hub.register(config(support::device_id(&identity_b), "laptop-b", 24800, &trust_b), laptop_nics(20));
    let c = hub.register(
        config(support::device_id(&identity_c), "docker-only", 24800, &trust_c),
        vec![nic("docker0", "172.17.0.1", "255.255.0.0"), nic("vEthernet (WSL)", "172.20.0.1", "255.255.240.0")],
    );

    let report = a.scan(Duration::from_millis(20)).await.unwrap();
    assert_eq!(report.probed_interfaces, 2, "only eth0 and wlan0 are physical and up");
    assert!(!report.firewall_warning);
    assert_eq!(report.peers.len(), 1, "docker-only peer has no valid probe interface");
    let peer = &report.peers[0];
    assert_eq!(peer.device_id, support::device_id(&identity_b));
    assert_eq!(peer.display_name, "laptop-b");
    assert_eq!(peer.tcp_port, 24800);
    assert_eq!(peer.addr, "192.168.1.20:24800".parse::<SocketAddr>().unwrap());
    assert!(!peer.is_trusted);
    assert_ne!(peer.addr.ip(), IpAddr::V4("172.17.0.1".parse().unwrap()));

    // 仅虚拟网卡的设备无法完成广播，直接给出防火墙/网络自检信号。
    let docker_report = c.scan(Duration::from_millis(20)).await.unwrap();
    assert_eq!(docker_report.probed_interfaces, 0);
    assert!(docker_report.firewall_warning);
    assert!(docker_report.peers.is_empty());

    // 防火墙阻塞本机收发时，扫描零响应并触发提示。
    a.set_firewall_blocked(true);
    let blocked = a.scan(Duration::from_millis(20)).await.unwrap();
    assert!(blocked.firewall_warning);
    assert!(blocked.peers.is_empty());
    assert_eq!(blocked.probed_interfaces, 2);
    a.set_firewall_blocked(false);

    let _ = (b, trust_a, trust_b, trust_c);
}

#[tokio::test]
async fn switch_off_blocks_strangers_but_allows_trusted_ip_recovery() {
    let hub = InMemoryDiscoveryHub::new();
    let identity_a = kvm_transport::Identity::generate().unwrap();
    let identity_b = kvm_transport::Identity::generate().unwrap();
    let identity_c = kvm_transport::Identity::generate().unwrap();
    let trust_a = support::trust_store("switch-a");
    let trust_b = support::trust_store("switch-b");
    let trust_c = support::trust_store("switch-c");
    let id_a = support::device_id(&identity_a);
    let id_b = support::device_id(&identity_b);
    let id_c = support::device_id(&identity_c);

    let a = hub.register(config(id_a, "a", 24800, &trust_a), laptop_nics(10));
    let b = hub.register(config(id_b, "b", 24800, &trust_b), laptop_nics(20));
    let c = hub.register(config(id_c, "stranger", 24800, &trust_c), laptop_nics(30));

    // 默认都开着发现：互相可见。
    let report = a.scan(Duration::from_millis(20)).await.unwrap();
    let seen: Vec<_> = report.peers.iter().map(|p| p.device_id).collect();
    assert!(seen.contains(&id_b) && seen.contains(&id_c));

    // B 关闭发现与配对：忽略陌生探测，也不再被陌生设备看到。
    b.set_allow(false);
    let b_responses_before = b.responses_sent();
    let report = a.scan(Duration::from_millis(20)).await.unwrap();
    assert!(!report.peers.iter().any(|p| p.device_id == id_b));
    assert_eq!(b.responses_sent(), b_responses_before);
    let report_c = c.scan(Duration::from_millis(20)).await.unwrap();
    assert!(!report_c.peers.iter().any(|p| p.device_id == id_b));

    // A 也关闭：对未信任设备完全隐身；B 也不会回复 A 的可信寻回探测，因为还没配对。
    a.set_allow(false);
    let report = a.scan(Duration::from_millis(20)).await.unwrap();
    assert!(report.peers.is_empty());
    let report = b.scan(Duration::from_millis(20)).await.unwrap();
    assert!(report.peers.is_empty());

    // 两机已经互相配对（信任名单有对方），关闭开关后仍可互相寻回，且陌生人看不到它们。
    support::seed_trusted(&trust_a, id_b, "b", vec![]);
    support::seed_trusted(&trust_b, id_a, "a", vec![]);
    let report = a.scan(Duration::from_millis(20)).await.unwrap();
    assert_eq!(report.peers.len(), 1, "only trusted peer is surfaced when switch is off");
    let peer = &report.peers[0];
    assert_eq!(peer.device_id, id_b);
    assert!(peer.is_trusted);
    assert_eq!(peer.addr, "192.168.1.20:24800".parse::<SocketAddr>().unwrap());

    let report_b = b.scan(Duration::from_millis(20)).await.unwrap();
    assert_eq!(report_b.peers.len(), 1);
    assert_eq!(report_b.peers[0].device_id, id_a);
    assert!(report_b.peers[0].is_trusted);

    let report_c = c.scan(Duration::from_millis(20)).await.unwrap();
    assert!(report_c.peers.iter().all(|p| p.device_id == id_c), "stranger still cannot see hidden devices");
    let _ = (identity_a, identity_b, identity_c);
}

#[tokio::test]
async fn manual_resolution_supports_ip_ip_port_and_localhost() {
    let trust = support::trust_store("resolve");
    let identity = kvm_transport::Identity::generate().unwrap();
    let cfg = config(support::device_id(&identity), "resolver", 24800, &trust);
    let hub = InMemoryDiscoveryHub::new();
    let discovery = hub.register(cfg, vec![nic("eth0", "192.168.1.10", "255.255.255.0")]);

    let addrs = discovery.resolve_manual("192.168.1.50", 24800).await.unwrap();
    assert_eq!(addrs, vec!["192.168.1.50:24800".parse::<SocketAddr>().unwrap()]);

    let addrs = discovery.resolve_manual("192.168.1.50:30000", 24800).await.unwrap();
    assert_eq!(addrs, vec!["192.168.1.50:30000".parse::<SocketAddr>().unwrap()]);

    let addrs = discovery.resolve_manual("127.0.0.1", 12345).await.unwrap();
    assert_eq!(addrs, vec!["127.0.0.1:12345".parse::<SocketAddr>().unwrap()]);

    let addrs = discovery.resolve_manual("localhost", 24800).await.unwrap();
    assert!(addrs.iter().any(|addr| addr.ip().is_loopback() && addr.port() == 24800));

    assert!(discovery.resolve_manual("", 24800).await.is_err());
}
