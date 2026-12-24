//! 局域网发现通道的公共契约、配置与纯逻辑过滤规则（报文编解码见 `discovery_packet`）。
//!
//! 真实实现（逐网卡 UDP 广播）与确定性内存替身都实现 [`LanDiscovery`]，
//! 上层只需面对扫描、手动地址解析和 [`DiscoveryReport`]。

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kvm_proto::{DeviceId, OsKind};

use crate::TransportError;
use crate::trust::SharedTrustStore;

/// 局域网发现 UDP 端口。独立于 mDNS 5353，避免与系统服务争抢端口。
pub const DEFAULT_DISCOVERY_PORT: u16 = 42421;
/// 单次扫描里同一来源 IP 最多贡献的响应包数。
pub const MAX_PER_SOURCE: usize = 16;
/// 单次扫描最多展示的设备数。
pub const MAX_PEERS: usize = 1024;
pub use crate::discovery_packet::{
    DISCOVERY_MAGIC, DISCOVERY_PROTOCOL_VERSION, DiscoveryPacket, DiscoveryPacketKind, MAX_DISCOVERY_PACKET_LEN,
    MAX_HOSTNAME_LEN,
};
/// Windows 上 UDP 收到超过缓冲区的数据报时返回的错误码，需要被容忍。
pub const WINDOWS_MSG_SIZE_ERROR: i32 = 10040;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 一台设备的发现配置：身份、业务端口、开关与信任名单视图。
#[derive(Clone)]
pub struct DiscoveryConfig {
    pub device_id: DeviceId,
    pub display_name: String,
    pub os_kind: OsKind,
    pub tcp_port: u16,
    pub udp_port: u16,
    pub allow_discovery_and_pairing: Arc<AtomicBool>,
    pub trust: SharedTrustStore,
}

impl DiscoveryConfig {
    pub fn new(
        device_id: DeviceId,
        display_name: impl Into<String>,
        os_kind: OsKind,
        tcp_port: u16,
        trust: SharedTrustStore,
    ) -> Self {
        Self {
            device_id,
            display_name: display_name.into(),
            os_kind,
            tcp_port,
            udp_port: DEFAULT_DISCOVERY_PORT,
            allow_discovery_and_pairing: Arc::new(AtomicBool::new(true)),
            trust,
        }
    }

    pub fn with_udp_port(mut self, udp_port: u16) -> Self {
        self.udp_port = udp_port;
        self
    }

    pub fn with_allow_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.allow_discovery_and_pairing = flag;
        self
    }

    pub fn allow_discovery(&self) -> bool {
        self.allow_discovery_and_pairing.load(Ordering::SeqCst)
    }

    pub fn is_trusted(&self, device_id: DeviceId) -> bool {
        self.trust.read().map(|store| store.is_trusted(device_id)).unwrap_or(false)
    }
}

/// 网络接口的描述（纯数据，便于脱离真实网卡做单元测试）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryInterface {
    pub name: String,
    pub ip: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub broadcast: Ipv4Addr,
    pub is_up: bool,
    pub is_loopback: bool,
}

impl DiscoveryInterface {
    pub fn ipv4(name: impl Into<String>, ip: Ipv4Addr, netmask: Ipv4Addr) -> Self {
        Self {
            name: name.into(),
            ip,
            netmask,
            broadcast: broadcast_for(ip, netmask),
            is_up: true,
            is_loopback: ip.is_loopback(),
        }
    }

    pub fn contains_ip(&self, ip: Ipv4Addr) -> bool {
        let mask = u32::from(self.netmask);
        (u32::from(ip) & mask) == (u32::from(self.ip) & mask)
    }
}

pub fn broadcast_for(ip: Ipv4Addr, netmask: Ipv4Addr) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(ip) | !u32::from(netmask))
}

/// 识别常见的虚拟网卡名（Docker/WSL/Hyper-V/VPN/容器网桥等）。
pub fn is_virtual_nic_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower == "lo" || lower.starts_with("loopback") {
        return true;
    }
    const VIRTUAL_PREFIXES: &[&str] = &[
        "docker",
        "br-",
        "bridge",
        "veth",
        "virbr",
        "vboxnet",
        "vmnet",
        "vethernet",
        "hyper-v",
        "tailscale",
        "utun",
        "zt",
        "wg",
        "tun",
        "tap",
        "ppp",
        "dummy",
        "podman",
        "cni",
        "flannel",
        "kube",
        "calico",
        "clash",
        "mihomo",
        "bluetooth",
        "anpi",
        "awdl",
        "llw",
    ];
    VIRTUAL_PREFIXES.iter().any(|prefix| lower.starts_with(prefix))
}

/// 过滤掉未启用、回环和虚拟接口，只留下可用于局域网广播的真实 IPv4 网卡。
pub fn select_physical_interfaces(ifaces: &[DiscoveryInterface]) -> Vec<DiscoveryInterface> {
    ifaces
        .iter()
        .filter(|iface| {
            iface.is_up
                && !iface.is_loopback
                && !iface.ip.is_loopback()
                && !iface.ip.is_unspecified()
                && !is_virtual_nic_name(&iface.name)
        })
        .cloned()
        .collect()
}

/// 验证发现报文的来源 IPv4 是否属于可接受的局域网范围。
pub fn is_valid_lan_source(ip: IpAddr, local: &[DiscoveryInterface]) -> bool {
    let IpAddr::V4(v4) = ip else {
        return false;
    };
    if v4.is_loopback() || v4.is_link_local() || v4.is_private() {
        return true;
    }
    let octets = v4.octets();
    // CGNAT 100.64.0.0/10
    if octets[0] == 100 && (octets[1] & 0xC0) == 64 {
        return true;
    }
    if v4.is_unspecified() || v4.is_broadcast() || v4.is_multicast() {
        return false;
    }
    local.iter().any(|iface| iface.contains_ip(v4))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub device_id: DeviceId,
    pub display_name: String,
    pub os_kind: OsKind,
    pub tcp_port: u16,
    /// 由响应的实际来源 IP 与报文中声明的业务 TCP 端口拼成，绝不盲信自报地址列表。
    pub addr: SocketAddr,
    pub is_trusted: bool,
}

impl DiscoveredPeer {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.addr.ip(), self.tcp_port)
    }
}

#[derive(Debug, Clone, Default)]
pub struct DiscoveryReport {
    pub peers: Vec<DiscoveredPeer>,
    /// 扫描期间连本机回环都没有任何有效响应或发送/绑定被阻塞时为 `true`。
    pub firewall_warning: bool,
    pub probed_interfaces: usize,
}

/// 可替换的局域网发现通道。真实实现见 `discovery_udp`，测试替身见 `discovery_mock`。
pub trait LanDiscovery: Send + Sync {
    fn scan(&self, timeout: Duration) -> BoxFuture<'_, Result<DiscoveryReport, TransportError>>;

    fn resolve_manual<'a>(
        &'a self,
        addr_or_host: &'a str,
        default_port: u16,
    ) -> BoxFuture<'a, Result<Vec<SocketAddr>, TransportError>> {
        Box::pin(async move { resolve_manual_addresses(addr_or_host, default_port).await })
    }
}

/// 手动地址解析：支持 IP、`IP:端口`、`[IPv6]:端口`，以及 `.local`/DNS 主机名（走系统解析）。
pub async fn resolve_manual_addresses(
    addr_or_host: &str,
    default_port: u16,
) -> Result<Vec<SocketAddr>, TransportError> {
    let text = addr_or_host.trim();
    if text.is_empty() {
        return Err(TransportError::InvalidAddress("empty address".to_string()));
    }
    if let Ok(addr) = text.parse::<SocketAddr>() {
        return Ok(vec![addr]);
    }
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, default_port)]);
    }

    let has_port =
        !text.contains("::") && text.rsplit_once(':').map(|(_, port)| port.parse::<u16>().is_ok()).unwrap_or(false);
    let addrs: Vec<SocketAddr> = if has_port {
        tokio::net::lookup_host(text)
            .await
            .map_err(|e| TransportError::InvalidAddress(format!("cannot resolve {text}: {e}")))?
            .collect()
    } else {
        tokio::net::lookup_host((text, default_port))
            .await
            .map_err(|e| TransportError::InvalidAddress(format!("cannot resolve {text}: {e}")))?
            .collect()
    };

    let mut out = Vec::new();
    for addr in addrs {
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    if out.is_empty() {
        return Err(TransportError::InvalidAddress(format!("{text} resolved to no address")));
    }
    Ok(out)
}

pub(crate) fn next_request_id() -> u64 {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, ip: &str, mask: &str) -> DiscoveryInterface {
        DiscoveryInterface::ipv4(name, ip.parse().unwrap(), mask.parse().unwrap())
    }

    #[test]
    fn virtual_nic_filtering_and_interface_selection() {
        for name in [
            "docker0",
            "br-1234",
            "vethabc",
            "virbr0",
            "vEthernet (WSL)",
            "tailscale0",
            "utun3",
            "lo",
            "Loopback Pseudo-Interface 1",
        ] {
            assert!(is_virtual_nic_name(name), "{name} should be virtual");
        }
        for name in ["eth0", "wlan0", "enp0s3", "Ethernet", "Wi-Fi"] {
            assert!(!is_virtual_nic_name(name), "{name} should be physical");
        }

        let all = vec![
            iface("lo", "127.0.0.1", "255.0.0.0"),
            iface("docker0", "172.17.0.1", "255.255.0.0"),
            iface("vEthernet (WSL)", "172.20.0.1", "255.255.240.0"),
            iface("eth0", "192.168.1.10", "255.255.255.0"),
            iface("wlan0", "10.0.0.5", "255.255.255.0"),
            DiscoveryInterface { is_up: false, ..iface("eno1", "192.168.2.2", "255.255.255.0") },
        ];
        let selected = select_physical_interfaces(&all);
        let names: Vec<&str> = selected.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["eth0", "wlan0"]);
        assert_eq!(selected[0].broadcast, "192.168.1.255".parse::<Ipv4Addr>().unwrap());
    }

    #[test]
    fn lan_source_validation_accepts_private_linklocal_loopback_cgnat_and_local_subnet() {
        let local = vec![iface("eth0", "203.0.113.10", "255.255.255.0")];
        for good in ["192.168.1.20", "10.1.2.3", "172.16.4.5", "169.254.1.2", "127.0.0.1", "100.64.3.4", "203.0.113.99"]
        {
            assert!(is_valid_lan_source(good.parse().unwrap(), &local), "{good} should be valid");
        }
        for bad in ["8.8.8.8", "203.0.114.1", "0.0.0.0", "224.0.0.1", "2001:db8::1"] {
            assert!(!is_valid_lan_source(bad.parse().unwrap(), &local), "{bad} should be rejected");
        }
        assert!(!is_valid_lan_source("100.128.1.1".parse().unwrap(), &local));
    }
}
