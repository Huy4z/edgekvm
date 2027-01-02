//! 发现通道 UDP 报文编解码（魔数 + 协议版本 + 请求号 + 设备元数据）。

use kvm_event::{DeviceId, OsKind};

use crate::TransportError;

/// 设备显示名/主机名在发现报文里的最大字节数。
pub const MAX_HOSTNAME_LEN: usize = 512;
/// 发现报文固定头长度（不含主机名）。
const PACKET_FIXED_LEN: usize = 4 + 2 + 1 + 1 + 8 + 32 + 2 + 1 + 2;
pub const MAX_DISCOVERY_PACKET_LEN: usize = PACKET_FIXED_LEN + MAX_HOSTNAME_LEN;
/// 发现报文魔数前缀。
pub const DISCOVERY_MAGIC: [u8; 4] = *b"EKD1";
/// 发现报文协议版本。
pub const DISCOVERY_PROTOCOL_VERSION: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryPacketKind {
    Probe = 1,
    Response = 2,
}

impl DiscoveryPacketKind {
    fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Probe),
            2 => Some(Self::Response),
            _ => None,
        }
    }
}

/// 发现通道的轻量 UDP 报文（魔数 + 版本 + 请求号 + 设备元数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryPacket {
    pub kind: DiscoveryPacketKind,
    pub request_id: u64,
    pub device_id: DeviceId,
    pub display_name: String,
    pub os_kind: OsKind,
    pub tcp_port: u16,
    pub is_trusted_probe: bool,
}

impl DiscoveryPacket {
    pub fn encode(&self) -> Result<Vec<u8>, TransportError> {
        let name = self.display_name.as_bytes();
        if name.len() > MAX_HOSTNAME_LEN {
            return Err(TransportError::Protocol(format!("discovery display name exceeds {MAX_HOSTNAME_LEN} bytes")));
        }
        let mut out = Vec::with_capacity(PACKET_FIXED_LEN + name.len());
        out.extend_from_slice(&DISCOVERY_MAGIC);
        out.extend_from_slice(&DISCOVERY_PROTOCOL_VERSION.to_be_bytes());
        out.push(self.kind as u8);
        out.push(self.is_trusted_probe as u8);
        out.extend_from_slice(&self.request_id.to_be_bytes());
        out.extend_from_slice(&self.device_id.0);
        out.extend_from_slice(&self.tcp_port.to_be_bytes());
        out.push(match self.os_kind {
            OsKind::Linux => 0,
            OsKind::Windows => 1,
            OsKind::Other => 2,
        });
        out.extend_from_slice(&(name.len() as u16).to_be_bytes());
        out.extend_from_slice(name);
        Ok(out)
    }

    pub fn decode(buf: &[u8]) -> Result<Self, TransportError> {
        let bad = |reason: &str| TransportError::Protocol(format!("bad discovery packet: {reason}"));
        if buf.len() < PACKET_FIXED_LEN || buf.len() > MAX_DISCOVERY_PACKET_LEN {
            return Err(bad("invalid length"));
        }
        if buf[0..4] != DISCOVERY_MAGIC {
            return Err(bad("bad magic"));
        }
        let version = u16::from_be_bytes([buf[4], buf[5]]);
        if version != DISCOVERY_PROTOCOL_VERSION {
            return Err(bad("unsupported version"));
        }
        let kind = DiscoveryPacketKind::from_wire(buf[6]).ok_or_else(|| bad("unknown kind"))?;
        let flags = buf[7];
        if flags & !1 != 0 {
            return Err(bad("unknown flags"));
        }
        let request_id = u64::from_be_bytes([buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15]]);
        let mut device_id = [0u8; 32];
        device_id.copy_from_slice(&buf[16..48]);
        let tcp_port = u16::from_be_bytes([buf[48], buf[49]]);
        let os_kind = match buf[50] {
            0 => OsKind::Linux,
            1 => OsKind::Windows,
            2 => OsKind::Other,
            _ => return Err(bad("unknown os kind")),
        };
        let name_len = u16::from_be_bytes([buf[51], buf[52]]) as usize;
        if name_len > MAX_HOSTNAME_LEN || PACKET_FIXED_LEN + name_len != buf.len() {
            return Err(bad("invalid hostname length"));
        }
        let display_name =
            std::str::from_utf8(&buf[PACKET_FIXED_LEN..]).map_err(|_| bad("hostname is not utf-8"))?.to_string();
        Ok(Self {
            kind,
            request_id,
            device_id: DeviceId(device_id),
            display_name,
            os_kind,
            tcp_port,
            is_trusted_probe: flags & 1 != 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_packet_roundtrip_and_malformed_rejection() {
        let packet = DiscoveryPacket {
            kind: DiscoveryPacketKind::Probe,
            request_id: 0x1122_3344_5566_7788,
            device_id: DeviceId([7u8; 32]),
            display_name: "ubuntu-laptop".to_string(),
            os_kind: OsKind::Linux,
            tcp_port: 24800,
            is_trusted_probe: true,
        };
        let bytes = packet.encode().unwrap();
        assert_eq!(DiscoveryPacket::decode(&bytes).unwrap(), packet);

        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert!(DiscoveryPacket::decode(&bad_magic).is_err());
        let mut bad_version = bytes.clone();
        bad_version[5] = 9;
        assert!(DiscoveryPacket::decode(&bad_version).is_err());
        assert!(DiscoveryPacket::decode(&bytes[..PACKET_FIXED_LEN - 1]).is_err());
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(DiscoveryPacket::decode(&trailing).is_err());

        let long = DiscoveryPacket { display_name: "x".repeat(MAX_HOSTNAME_LEN + 1), ..packet.clone() };
        assert!(long.encode().is_err());
        let mut bad_utf8 = bytes.clone();
        let name_at = PACKET_FIXED_LEN;
        bad_utf8[name_at] = 0xFF;
        assert!(DiscoveryPacket::decode(&bad_utf8).is_err());
    }
}
