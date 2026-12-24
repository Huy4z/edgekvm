//! 确定性内存发现替身：模拟多台设备、多网卡、防火墙阻塞与 DHCP 换地址，
//! 让发现/配对测试完全脱离真实网卡和广播域。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::TransportError;
use crate::discovery::{
    BoxFuture, DiscoveredPeer, DiscoveryConfig, DiscoveryInterface, DiscoveryPacket, DiscoveryPacketKind,
    DiscoveryReport, LanDiscovery, MAX_PEERS, next_request_id, select_physical_interfaces,
};

struct MockDeviceState {
    config: DiscoveryConfig,
    nics: Mutex<Vec<DiscoveryInterface>>,
    addr: Mutex<SocketAddr>,
    firewall_blocked: AtomicBool,
    online: AtomicBool,
    probes_received: AtomicUsize,
    responses_sent: AtomicUsize,
}

#[derive(Clone)]
pub struct InMemoryDiscoveryHub {
    devices: Arc<Mutex<Vec<Arc<MockDeviceState>>>>,
}

impl Default for InMemoryDiscoveryHub {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryDiscoveryHub {
    pub fn new() -> Self {
        Self { devices: Arc::new(Mutex::new(Vec::new())) }
    }

    /// 注册一台模拟设备；虚拟网卡会被真实过滤逻辑排除，默认地址取第一张物理网卡。
    pub fn register(&self, config: DiscoveryConfig, nics: Vec<DiscoveryInterface>) -> MockDiscovery {
        let physical = select_physical_interfaces(&nics);
        let initial_addr = physical
            .first()
            .map(|nic| SocketAddr::new(IpAddr::V4(nic.ip), config.tcp_port))
            .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), config.tcp_port));
        let state = Arc::new(MockDeviceState {
            config,
            nics: Mutex::new(nics),
            addr: Mutex::new(initial_addr),
            firewall_blocked: AtomicBool::new(false),
            online: AtomicBool::new(true),
            probes_received: AtomicUsize::new(0),
            responses_sent: AtomicUsize::new(0),
        });
        self.devices.lock().expect("hub lock").push(state.clone());
        MockDiscovery { hub: self.clone(), state }
    }
}

/// 单台模拟设备的发现句柄。
#[derive(Clone)]
pub struct MockDiscovery {
    hub: InMemoryDiscoveryHub,
    state: Arc<MockDeviceState>,
}

impl MockDiscovery {
    pub fn device_id(&self) -> kvm_proto::DeviceId {
        self.state.config.device_id
    }

    pub fn allow_flag(&self) -> Arc<AtomicBool> {
        self.state.config.allow_discovery_and_pairing.clone()
    }

    pub fn set_allow(&self, allow: bool) {
        self.state.config.allow_discovery_and_pairing.store(allow, Ordering::SeqCst);
    }

    pub fn advertised_addr(&self) -> SocketAddr {
        *self.state.addr.lock().expect("addr lock")
    }

    pub fn set_addr(&self, addr: SocketAddr) {
        *self.state.addr.lock().expect("addr lock") = addr;
    }

    /// 模拟 DHCP 换地址（IP 与业务端口一起变化）。
    pub fn simulate_ip_change(&self, addr: SocketAddr) {
        self.set_addr(addr);
    }

    pub fn set_firewall_blocked(&self, blocked: bool) {
        self.state.firewall_blocked.store(blocked, Ordering::SeqCst);
    }

    pub fn set_online(&self, online: bool) {
        self.state.online.store(online, Ordering::SeqCst);
    }

    pub fn set_nics(&self, nics: Vec<DiscoveryInterface>) {
        *self.state.nics.lock().expect("nics lock") = nics;
    }

    pub fn probes_received(&self) -> usize {
        self.state.probes_received.load(Ordering::SeqCst)
    }

    pub fn responses_sent(&self) -> usize {
        self.state.responses_sent.load(Ordering::SeqCst)
    }
}

impl LanDiscovery for MockDiscovery {
    fn scan(&self, timeout: Duration) -> BoxFuture<'_, Result<DiscoveryReport, TransportError>> {
        let state = self.state.clone();
        let hub = self.hub.clone();
        Box::pin(async move {
            let _ = timeout;
            let allow = state.config.allow_discovery();
            let nics = state.nics.lock().expect("nics lock").clone();
            let physical = select_physical_interfaces(&nics);
            let probed_interfaces = physical.len();
            if state.firewall_blocked.load(Ordering::SeqCst) || physical.is_empty() {
                return Ok(DiscoveryReport { peers: Vec::new(), firewall_warning: true, probed_interfaces });
            }

            let request_id = next_request_id();
            let probe = DiscoveryPacket {
                kind: DiscoveryPacketKind::Probe,
                request_id,
                device_id: state.config.device_id,
                display_name: state.config.display_name.clone(),
                os_kind: state.config.os_kind,
                tcp_port: state.config.tcp_port,
                is_trusted_probe: !allow,
            };
            let _ = probe.encode()?;

            let devices = hub.devices.lock().expect("hub lock").clone();
            let mut responses_total = 0usize;
            let mut peers: Vec<DiscoveredPeer> = Vec::new();
            for target in devices {
                if !target.online.load(Ordering::SeqCst) {
                    continue;
                }
                let target_nics = target.nics.lock().expect("target nics lock").clone();
                if select_physical_interfaces(&target_nics).is_empty() {
                    continue;
                }
                let is_self = target.config.device_id == state.config.device_id;
                if !is_self && target.firewall_blocked.load(Ordering::SeqCst) {
                    continue;
                }
                let target_allow = target.config.allow_discovery();
                let target_trusts_prober = target.config.is_trusted(state.config.device_id);
                let respond = is_self || target_trusts_prober || (target_allow && !probe.is_trusted_probe);
                if !respond {
                    continue;
                }
                target.probes_received.fetch_add(1, Ordering::SeqCst);
                let source_addr = *target.addr.lock().expect("target addr lock");
                if source_addr.ip().is_unspecified() {
                    continue;
                }
                target.responses_sent.fetch_add(1, Ordering::SeqCst);
                responses_total += 1;
                if is_self {
                    continue;
                }
                let peer_trusted = state.config.is_trusted(target.config.device_id);
                if !allow && !peer_trusted {
                    continue;
                }
                if peers.len() >= MAX_PEERS || peers.iter().any(|p| p.device_id == target.config.device_id) {
                    continue;
                }
                peers.push(DiscoveredPeer {
                    device_id: target.config.device_id,
                    display_name: target.config.display_name.clone(),
                    os_kind: target.config.os_kind,
                    tcp_port: source_addr.port(),
                    addr: source_addr,
                    is_trusted: peer_trusted,
                });
            }
            Ok(DiscoveryReport { peers, firewall_warning: responses_total == 0, probed_interfaces })
        })
    }
}
