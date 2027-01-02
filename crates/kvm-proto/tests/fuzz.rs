//! 三套编解码器的随机畸形字节模糊测试：任何输入都不得 panic。

use kvm_proto::{Frame, PairingFrame, SlowFrame, decode as decode_fast, decode_header as header_fast, pairing, slow};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

const FAST_TAGS: [u8; 24] = [
    0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x10, 0x11, 0x12, 0x13, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x2B, 0x2C, 0x2D,
];
const SLOW_TAGS: [u8; 4] = [0x31, 0x32, 0x33, 0x34];
const PAIRING_TAGS: [u8; 3] = [0x41, 0x42, 0x43];

#[test]
fn random_bytes_never_panic_in_fast_codec() {
    let mut rng = Rng::new(0x1234_5678_9ABC_DEF0);
    for _ in 0..60_000 {
        let len = rng.below(96);
        let mut buf = rng.bytes(len);
        if buf.len() >= 4 && rng.next().is_multiple_of(2) {
            buf[0] = FAST_TAGS[rng.below(FAST_TAGS.len())];
            let payload_len = (buf.len() - 4) as u16;
            buf[2..4].copy_from_slice(&payload_len.to_be_bytes());
        }
        let _ = decode_fast(&buf);
        if buf.len() >= 4 {
            let _ = header_fast([buf[0], buf[1], buf[2], buf[3]]);
            let _ = kvm_proto::decode_payload(buf[0], &buf[4..]);
        }
    }
}

#[test]
fn random_bytes_never_panic_in_slow_codec() {
    let mut rng = Rng::new(0x0FED_CBA9_8765_4321);
    for _ in 0..60_000 {
        let len = rng.below(140);
        let mut buf = rng.bytes(len);
        if buf.len() >= 6 && rng.next().is_multiple_of(2) {
            buf[0] = SLOW_TAGS[rng.below(SLOW_TAGS.len())];
            let payload_len = (buf.len() - 6) as u32;
            buf[2..6].copy_from_slice(&payload_len.to_be_bytes());
        }
        let _ = SlowFrame::decode(&buf);
        if buf.len() >= 6 {
            let header = [buf[0], buf[1], buf[2], buf[3], buf[4], buf[5]];
            let _ = slow::decode_header(header);
            let _ = slow::decode_payload(buf[0], &buf[6..]);
        }
    }
}

#[test]
fn random_bytes_never_panic_in_pairing_codec() {
    let mut rng = Rng::new(0xA5A5_5A5A_C3C3_3C3C);
    for _ in 0..60_000 {
        let len = rng.below(96);
        let mut buf = rng.bytes(len);
        if buf.len() >= 4 && rng.next().is_multiple_of(2) {
            buf[0] = PAIRING_TAGS[rng.below(PAIRING_TAGS.len())];
            let payload_len = (buf.len() - 4) as u16;
            buf[2..4].copy_from_slice(&payload_len.to_be_bytes());
        }
        let _ = PairingFrame::decode(&buf);
        if buf.len() >= 4 {
            let _ = pairing::decode_header([buf[0], buf[1], buf[2], buf[3]]);
            let _ = pairing::decode_payload(buf[0], &buf[4..]);
        }
    }
}

#[test]
fn mutated_valid_frames_never_panic_in_any_codec() {
    let mut rng = Rng::new(0xDEAD_BEEF_CAFE_BABE);
    let fast = Frame::LayoutSnapshot {
        rev: 9,
        author_id: kvm_proto::DeviceId([1; 32]),
        groups: vec![kvm_proto::WireGroupPlacement { device_id: kvm_proto::DeviceId([2; 32]), x: -10, y: 20 }],
    }
    .to_bytes();
    let slow_frame =
        SlowFrame::DataStart { rev: 1, owner: kvm_proto::DeviceId([3; 32]), total_len: 100, sha256: [4; 32] }
            .to_bytes();
    let pairing = PairingFrame::PairingComplete {
        accepted: true,
        members: vec![kvm_proto::WireMember {
            device_id: kvm_proto::DeviceId([5; 32]),
            display_name: "peer".to_string(),
            revoked: false,
            last_addrs: vec!["10.0.0.2:24800".to_string()],
        }],
    }
    .to_bytes();
    for _ in 0..10_000 {
        for original in [&fast, &slow_frame, &pairing] {
            let mut buf = original.clone();
            let flips = 1 + rng.below(4);
            for _ in 0..flips {
                if !buf.is_empty() {
                    let idx = rng.below(buf.len());
                    buf[idx] ^= (rng.next() & 0xFF) as u8;
                }
            }
            if !buf.is_empty() && rng.next().is_multiple_of(3) {
                let cut = rng.below(buf.len());
                buf.truncate(cut);
            }
            let _ = decode_fast(&buf);
            let _ = SlowFrame::decode(&buf);
            let _ = PairingFrame::decode(&buf);
        }
    }
}
