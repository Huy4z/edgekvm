//! 真实逐网卡 UDP 广播发现：为每张物理 IPv4 网卡绑定独立 `SO_BROADCAST` socket，
//! 向子网定向广播和 `255.255.255.255` 发送探测包，并单播回复。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::Arc;
use std::time::Duration;

use if_addrs::{IfAddr, get_if_addrs};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};
use tracing::{debug, warn};

use crate::TransportError;
use crate::discovery::{
    BoxFuture, DiscoveredPeer, DiscoveryConfig, DiscoveryInterface, DiscoveryPacket, DiscoveryPacketKind,
    DiscoveryReport, LanDiscovery, MAX_PEERS, MAX_PER_SOURCE, WINDOWS_MSG_SIZE_ERROR, broadcast_for,
    is_valid_lan_source, next_request_id, select_physical_interfaces,
};

const RECV_BUF_LEN: usize = 2048;
const CHANNEL_CAPACITY: usize = 256;

/// 枚举本机 IPv4 网络接口，转换为可单测的纯数据结构。
pub fn discover_local_interfaces() -> Result<Vec<DiscoveryInterface>, TransportError> {
    let raw = get_if_addrs()?;
    let mut out = Vec::new();
    for iface in raw {
        let is_up = iface.is_oper_up();
        let name = iface.name;
        if let IfAddr::V4(v4) = iface.addr {
            let broadcast = v4.broadcast.unwrap_or_else(|| broadcast_for(v4.ip, v4.netmask));
            out.push(DiscoveryInterface {
                name,
                ip: v4.ip,
                netmask: v4.netmask,
                broadcast,
                is_up,
                is_loopback: v4.is_loopback(),
            });
        }
    }
    Ok(out)
}

/// 真实 UDP 发现通道，同时持有监听探测请求的响应任务。
pub struct UdpDiscovery {
    config: Arc<DiscoveryConfig>,
    udp_port: u16,
    responder_task: JoinHandle<()>,
}

impl UdpDiscovery {
    /// 绑定 `0.0.0.0:udp_port`（传 0 由系统分配测试端口）并启动后台响应任务。
    pub async fn bind(config: DiscoveryConfig) -> Result<Self, TransportError> {
        let bind_addr = SocketAddr::from(([0, 0, 0, 0], config.udp_port));
        let std_socket = StdUdpSocket::bind(bind_addr)?;
        std_socket.set_nonblocking(true)?;
        let udp_port = std_socket.local_addr()?.port();
        let socket = Arc::new(UdpSocket::from_std(std_socket)?);
        let config = Arc::new(config);
        let responder_task = tokio::spawn(run_responder(socket, config.clone()));
        Ok(Self { config, udp_port, responder_task })
    }

    pub fn udp_port(&self) -> u16 {
        self.udp_port
    }

    async fn scan_inner(&self, scan_timeout: Duration) -> Result<DiscoveryReport, TransportError> {
        let local_ifaces = discover_local_interfaces().unwrap_or_default();
        let physical = select_physical_interfaces(&local_ifaces);
        let probed_interfaces = physical.len();
        if physical.is_empty() {
            return Ok(DiscoveryReport { peers: Vec::new(), firewall_warning: true, probed_interfaces });
        }

        let allow = self.config.allow_discovery();
        let request_id = next_request_id();
        let probe = DiscoveryPacket {
            kind: DiscoveryPacketKind::Probe,
            request_id,
            device_id: self.config.device_id,
            display_name: self.config.display_name.clone(),
            os_kind: self.config.os_kind,
            tcp_port: self.config.tcp_port,
            is_trusted_probe: !allow,
        };
        let probe_bytes = probe.encode()?;
        let deadline = Instant::now() + scan_timeout;
        let (tx, mut rx) = mpsc::channel(CHANNEL_CAPACITY);
        let mut workers = Vec::new();
        let mut probes_sent = 0usize;

        for iface in &physical {
            let bind_addr = SocketAddr::new(IpAddr::V4(iface.ip), 0);
            let std_socket = match StdUdpSocket::bind(bind_addr) {
                Ok(socket) => socket,
                Err(e) => {
                    debug!(nic = %iface.name, "discovery socket bind failed: {e}");
                    continue;
                }
            };
            if let Err(e) = std_socket.set_broadcast(true) {
                debug!(nic = %iface.name, "discovery set_broadcast failed: {e}");
                continue;
            }
            if let Err(e) = std_socket.set_nonblocking(true) {
                debug!(nic = %iface.name, "discovery set_nonblocking failed: {e}");
                continue;
            }
            let socket = match UdpSocket::from_std(std_socket) {
                Ok(socket) => socket,
                Err(e) => {
                    debug!(nic = %iface.name, "discovery socket registration failed: {e}");
                    continue;
                }
            };
            let mut sent_here = 0usize;
            for dest in [iface.broadcast, Ipv4Addr::new(255, 255, 255, 255)] {
                let target = SocketAddr::new(IpAddr::V4(dest), self.udp_port);
                match socket.send_to(&probe_bytes, target).await {
                    Ok(_) => sent_here += 1,
                    Err(e) => debug!(nic = %iface.name, %target, "discovery probe send failed: {e}"),
                }
            }
            if sent_here > 0 {
                probes_sent += sent_here;
                workers.push(spawn_receiver(socket, deadline, tx.clone()));
            }
        }

        // 回环自检：本机 responder 能收到并回复，才说明本地 UDP 通道未被防火墙/绑定问题掐断。
        if probes_sent > 0 {
            workers.push(spawn_loopback_self_probe(probe_bytes.clone(), self.udp_port, deadline, tx.clone()));
        }
        drop(tx);
        if probes_sent == 0 {
            for worker in workers {
                worker.abort();
            }
            return Ok(DiscoveryReport { peers: Vec::new(), firewall_warning: true, probed_interfaces });
        }

        let mut responses_total = 0usize;
        let mut per_source: HashMap<IpAddr, usize> = HashMap::new();
        let mut peers: Vec<DiscoveredPeer> = Vec::new();
        loop {
            match timeout_at(deadline, rx.recv()).await {
                Err(_) | Ok(None) => break,
                Ok(Some((data, source))) => {
                    if !is_valid_lan_source(source.ip(), &local_ifaces) {
                        continue;
                    }
                    let count = per_source.entry(source.ip()).or_insert(0);
                    if *count >= MAX_PER_SOURCE {
                        continue;
                    }
                    *count += 1;
                    let packet = match DiscoveryPacket::decode(&data) {
                        Ok(packet) => packet,
                        Err(_) => continue,
                    };
                    if packet.kind != DiscoveryPacketKind::Response || packet.request_id != request_id {
                        continue;
                    }
                    responses_total += 1;
                    if packet.device_id == self.config.device_id {
                        continue;
                    }
                    let trusted = self.config.is_trusted(packet.device_id);
                    if !allow && !trusted {
                        continue;
                    }
                    if peers.len() >= MAX_PEERS || peers.iter().any(|p| p.device_id == packet.device_id) {
                        continue;
                    }
                    let addr = SocketAddr::new(source.ip(), packet.tcp_port);
                    peers.push(DiscoveredPeer {
                        device_id: packet.device_id,
                        display_name: packet.display_name,
                        os_kind: packet.os_kind,
                        tcp_port: packet.tcp_port,
                        addr,
                        is_trusted: trusted,
                    });
                }
            }
        }
        for worker in workers {
            worker.abort();
        }
        Ok(DiscoveryReport { peers, firewall_warning: responses_total == 0, probed_interfaces })
    }
}

impl Drop for UdpDiscovery {
    fn drop(&mut self) {
        self.responder_task.abort();
    }
}

impl LanDiscovery for UdpDiscovery {
    fn scan(&self, timeout: Duration) -> BoxFuture<'_, Result<DiscoveryReport, TransportError>> {
        Box::pin(async move { self.scan_inner(timeout).await })
    }
}

fn spawn_loopback_self_probe(
    probe: Vec<u8>,
    udp_port: u16,
    deadline: Instant,
    tx: mpsc::Sender<(Vec<u8>, SocketAddr)>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let std_socket = match StdUdpSocket::bind(bind_addr) {
            Ok(socket) => socket,
            Err(e) => {
                debug!("discovery loopback bind failed: {e}");
                return;
            }
        };
        if std_socket.set_nonblocking(true).is_err() {
            return;
        }
        let socket = match UdpSocket::from_std(std_socket) {
            Ok(socket) => socket,
            Err(e) => {
                debug!("discovery loopback registration failed: {e}");
                return;
            }
        };
        let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), udp_port);
        if let Err(e) = socket.send_to(&probe, target).await {
            debug!("discovery loopback probe send failed: {e}");
            return;
        }
        let mut buf = [0u8; RECV_BUF_LEN];
        loop {
            match timeout_at(deadline, socket.recv_from(&mut buf)).await {
                Err(_) => return,
                Ok(Ok((len, source))) => {
                    let data = buf[..len.min(RECV_BUF_LEN)].to_vec();
                    if tx.send((data, source)).await.is_err() {
                        return;
                    }
                }
                Ok(Err(e)) => {
                    if e.raw_os_error() == Some(WINDOWS_MSG_SIZE_ERROR) {
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    })
}

fn spawn_receiver(socket: UdpSocket, deadline: Instant, tx: mpsc::Sender<(Vec<u8>, SocketAddr)>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = [0u8; RECV_BUF_LEN];
        loop {
            match timeout_at(deadline, socket.recv_from(&mut buf)).await {
                Err(_) => return,
                Ok(Ok((len, source))) => {
                    let data = buf[..len.min(RECV_BUF_LEN)].to_vec();
                    if tx.send((data, source)).await.is_err() {
                        return;
                    }
                }
                Ok(Err(e)) => {
                    if e.raw_os_error() == Some(WINDOWS_MSG_SIZE_ERROR) {
                        continue;
                    }
                    debug!("discovery receiver error: {e}");
                    if Instant::now() >= deadline {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    })
}

async fn run_responder(socket: Arc<UdpSocket>, config: Arc<DiscoveryConfig>) {
    let mut buf = [0u8; RECV_BUF_LEN];
    loop {
        match socket.recv_from(&mut buf).await {
            Ok((len, source)) => {
                let local_ifaces = discover_local_interfaces().unwrap_or_default();
                if !is_valid_lan_source(source.ip(), &local_ifaces) {
                    continue;
                }
                let packet = match DiscoveryPacket::decode(&buf[..len.min(RECV_BUF_LEN)]) {
                    Ok(packet) => packet,
                    Err(_) => continue,
                };
                if packet.kind != DiscoveryPacketKind::Probe {
                    continue;
                }
                let allow = config.allow_discovery();
                let trusted = config.is_trusted(packet.device_id);
                let is_self = packet.device_id == config.device_id;
                let self_loopback_probe = is_self && source.ip().is_loopback();
                let respond = self_loopback_probe || trusted || (allow && !packet.is_trusted_probe);
                if !respond {
                    continue;
                }
                let response = DiscoveryPacket {
                    kind: DiscoveryPacketKind::Response,
                    request_id: packet.request_id,
                    device_id: config.device_id,
                    display_name: config.display_name.clone(),
                    os_kind: config.os_kind,
                    tcp_port: config.tcp_port,
                    is_trusted_probe: false,
                };
                match response.encode() {
                    Ok(bytes) => {
                        if let Err(e) = socket.send_to(&bytes, source).await {
                            debug!("discovery response send failed: {e}");
                        }
                    }
                    Err(e) => warn!("cannot encode discovery response: {e}"),
                }
            }
            Err(e) => {
                if e.raw_os_error() == Some(WINDOWS_MSG_SIZE_ERROR) {
                    continue;
                }
                debug!("discovery responder error: {e}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}
