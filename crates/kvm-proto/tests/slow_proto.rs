//! 慢通道编解码与文本剪贴板流式组装器测试。

use kvm_core::ClipboardRejectReason;
use kvm_event::DeviceId;
use kvm_proto::{
    ClipboardStreamAssembler, ClipboardStreamError, ClipboardText, DEFAULT_CLIPBOARD_MAX_BYTES, MAX_SLOW_CHUNK_LEN,
    ProtoError, SlowFrame, decode, slow,
};
use sha2::{Digest, Sha256};

fn device(seed: u8) -> DeviceId {
    DeviceId([seed; 32])
}

fn digest(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn push_text(
    assembler: &mut ClipboardStreamAssembler,
    rev: u64,
    owner: DeviceId,
    body: &[u8],
) -> Result<Option<ClipboardText>, ClipboardStreamError> {
    let sha256 = digest(body);
    assembler.push(SlowFrame::DataStart { rev, owner, total_len: body.len() as u32, sha256 })?;
    for (seq, chunk) in body.chunks(MAX_SLOW_CHUNK_LEN).enumerate() {
        assembler.push(SlowFrame::DataChunk { rev, seq: seq as u32, data: chunk.to_vec() })?;
    }
    assembler.push(SlowFrame::DataEnd { rev })
}

#[test]
fn slow_frames_roundtrip() {
    let owner = device(7);
    let samples = vec![
        SlowFrame::DataStart { rev: 11, owner, total_len: 1234, sha256: [0xAB; 32] },
        SlowFrame::DataChunk { rev: 11, seq: 0, data: Vec::new() },
        SlowFrame::DataChunk { rev: 11, seq: 1, data: vec![1, 2, 3, 4, 5] },
        SlowFrame::DataEnd { rev: 11 },
    ];
    for frame in samples {
        let bytes = frame.to_bytes();
        let (back, used) = SlowFrame::decode(&bytes).unwrap();
        assert_eq!(back, frame);
        assert_eq!(used, bytes.len());
        let (back2, used2) = slow::decode(&bytes).unwrap();
        assert_eq!(back2, frame);
        assert_eq!(used2, bytes.len());
    }
    for reason in [
        ClipboardRejectReason::TooLarge,
        ClipboardRejectReason::Disabled,
        ClipboardRejectReason::NotFound,
        ClipboardRejectReason::Busy,
    ] {
        let frame = SlowFrame::DataReject { rev: 3, reason };
        let bytes = frame.to_bytes();
        assert_eq!(SlowFrame::decode(&bytes).unwrap(), (frame, bytes.len()));
    }
}

#[test]
fn slow_chunk_accepts_max_len_and_rejects_oversize() {
    let max_frame = SlowFrame::DataChunk { rev: 1, seq: 2, data: vec![0xA5; MAX_SLOW_CHUNK_LEN] };
    let bytes = max_frame.to_bytes();
    assert_eq!(bytes.len(), slow::SLOW_HEADER_LEN + 12 + MAX_SLOW_CHUNK_LEN);
    assert_eq!(SlowFrame::decode(&bytes).unwrap(), (max_frame, bytes.len()));

    let oversize = SlowFrame::DataChunk { rev: 1, seq: 2, data: vec![0; MAX_SLOW_CHUNK_LEN + 1] };
    assert!(oversize.to_bytes().is_empty());
    let mut out = Vec::new();
    assert!(matches!(oversize.try_encode(&mut out), Err(ProtoError::BadLength { .. })));
    assert!(out.is_empty());
}

#[test]
fn slow_codec_rejects_oversize_unknown_and_truncated_frames() {
    assert!(matches!(slow::decode_header([0x32, 0, 0xFF, 0xFF, 0xFF, 0xFF]), Err(ProtoError::BadLength { .. })));
    assert!(matches!(slow::decode_header([0x31, 0, 0, 0, 0, 77]), Err(ProtoError::BadLength { ty: 0x31, len: 77 })));
    assert_eq!(slow::decode(&[0x7F, 0, 0, 0, 0, 0]), Err(ProtoError::UnknownType(0x7F)));

    let valid = SlowFrame::DataChunk { rev: 1, seq: 0, data: vec![9; 16] }.to_bytes();
    for cut in 0..valid.len() {
        assert!(matches!(SlowFrame::decode(&valid[..cut]), Err(ProtoError::Incomplete { .. })));
    }

    // 负载过短、过长、非法枚举值与多余尾字节。
    assert!(matches!(slow::decode_payload(0x32, &[0u8; 11]), Err(ProtoError::BadLength { .. })));
    let mut over = vec![0u8; 12];
    over.extend(vec![0u8; MAX_SLOW_CHUNK_LEN + 1]);
    assert!(matches!(slow::decode_payload(0x32, &over), Err(ProtoError::BadLength { .. })));
    let mut reject = SlowFrame::DataReject { rev: 1, reason: ClipboardRejectReason::Busy }.to_bytes();
    *reject.last_mut().unwrap() = 9;
    assert_eq!(SlowFrame::decode(&reject), Err(ProtoError::InvalidValue(0x34)));

    let mut trailing = SlowFrame::DataEnd { rev: 1 }.to_bytes();
    trailing.push(0);
    trailing[2..6].copy_from_slice(&9u32.to_be_bytes());
    assert!(matches!(SlowFrame::decode(&trailing), Err(ProtoError::BadLength { ty: 0x33, .. })));
    // 慢通道帧不能被快通道误解析。
    assert_eq!(decode(&SlowFrame::DataEnd { rev: 1 }.to_bytes()), Err(ProtoError::UnknownType(0x33)));
}

#[test]
fn assembler_default_and_custom_limits() {
    let default = ClipboardStreamAssembler::new();
    assert_eq!(default.max_bytes(), DEFAULT_CLIPBOARD_MAX_BYTES);
    assert!(!default.is_active());
    assert_eq!(default.buffered_len(), 0);

    let custom = ClipboardStreamAssembler::with_max_bytes(16);
    assert_eq!(custom.max_bytes(), 16);
}

#[test]
fn assembler_accepts_exact_4mib_and_rejects_4mib_plus_one() {
    let mut assembler = ClipboardStreamAssembler::new();
    let owner = device(1);
    let body = vec![b'a'; DEFAULT_CLIPBOARD_MAX_BYTES];
    let done = push_text(&mut assembler, 9, owner, &body).unwrap().unwrap();
    assert_eq!(done.rev, 9);
    assert_eq!(done.owner, owner);
    assert_eq!(done.text.len(), DEFAULT_CLIPBOARD_MAX_BYTES);
    assert_eq!(done.sha256, digest(&body));
    assert!(!assembler.is_active());

    let mut assembler = ClipboardStreamAssembler::new();
    let too_big =
        SlowFrame::DataStart { rev: 10, owner, total_len: (DEFAULT_CLIPBOARD_MAX_BYTES + 1) as u32, sha256: [0; 32] };
    assert_eq!(assembler.push(too_big), Err(ClipboardStreamError::Rejected(ClipboardRejectReason::TooLarge)));
    assert!(!assembler.is_active());
    assert_eq!(assembler.buffered_len(), 0);
}

#[test]
fn assembler_clears_buffer_when_chunk_would_exceed_limit_or_declared_length() {
    let owner = device(2);
    let body = b"12345678";
    let mut assembler = ClipboardStreamAssembler::with_max_bytes(8);
    assembler.push(SlowFrame::DataStart { rev: 1, owner, total_len: 8, sha256: digest(body) }).unwrap();
    assembler.push(SlowFrame::DataChunk { rev: 1, seq: 0, data: b"12345".to_vec() }).unwrap();
    assert_eq!(assembler.buffered_len(), 5);
    assert_eq!(
        assembler.push(SlowFrame::DataChunk { rev: 1, seq: 1, data: b"6789".to_vec() }),
        Err(ClipboardStreamError::Rejected(ClipboardRejectReason::TooLarge))
    );
    assert_eq!(assembler.buffered_len(), 0);
    assert!(!assembler.is_active());

    // 超过 DataStart 声明的总长度也会被拒绝并清空。
    let mut assembler = ClipboardStreamAssembler::with_max_bytes(8);
    assembler.push(SlowFrame::DataStart { rev: 2, owner, total_len: 4, sha256: digest(b"1234") }).unwrap();
    assembler.push(SlowFrame::DataChunk { rev: 2, seq: 0, data: b"123".to_vec() }).unwrap();
    assert_eq!(
        assembler.push(SlowFrame::DataChunk { rev: 2, seq: 1, data: b"45".to_vec() }),
        Err(ClipboardStreamError::ExceedsDeclaredLength)
    );
    assert_eq!(assembler.buffered_len(), 0);
}

#[test]
fn assembler_validates_utf8_sha256_and_truncation() {
    let owner = device(3);

    let mut assembler = ClipboardStreamAssembler::new();
    let bad_utf8 = [0xFF, 0xFE];
    assembler.push(SlowFrame::DataStart { rev: 1, owner, total_len: 2, sha256: digest(&bad_utf8) }).unwrap();
    assembler.push(SlowFrame::DataChunk { rev: 1, seq: 0, data: bad_utf8.to_vec() }).unwrap();
    assert_eq!(assembler.push(SlowFrame::DataEnd { rev: 1 }), Err(ClipboardStreamError::InvalidUtf8));
    assert!(!assembler.is_active());

    let mut assembler = ClipboardStreamAssembler::new();
    assembler.push(SlowFrame::DataStart { rev: 2, owner, total_len: 5, sha256: [0; 32] }).unwrap();
    assembler.push(SlowFrame::DataChunk { rev: 2, seq: 0, data: b"hello".to_vec() }).unwrap();
    assert_eq!(assembler.push(SlowFrame::DataEnd { rev: 2 }), Err(ClipboardStreamError::ChecksumMismatch));
    assert!(!assembler.is_active());

    let mut assembler = ClipboardStreamAssembler::new();
    assembler.push(SlowFrame::DataStart { rev: 3, owner, total_len: 5, sha256: digest(b"hello") }).unwrap();
    assembler.push(SlowFrame::DataChunk { rev: 3, seq: 0, data: b"he".to_vec() }).unwrap();
    assert_eq!(assembler.push(SlowFrame::DataEnd { rev: 3 }), Err(ClipboardStreamError::Truncated));
    assert!(!assembler.is_active());

    let mut assembler = ClipboardStreamAssembler::new();
    let done = push_text(&mut assembler, 4, owner, b"hello").unwrap().unwrap();
    assert_eq!(done.text, "hello");
    assert_eq!(done.sha256, digest(b"hello"));
    assert_eq!(assembler.push(SlowFrame::DataEnd { rev: 4 }), Err(ClipboardStreamError::UnexpectedFrame));
}

#[test]
fn assembler_rejects_out_of_order_duplicate_and_unexpected_frames() {
    let owner = device(4);
    let mut assembler = ClipboardStreamAssembler::new();
    assert_eq!(
        assembler.push(SlowFrame::DataChunk { rev: 1, seq: 0, data: b"x".to_vec() }),
        Err(ClipboardStreamError::UnexpectedFrame)
    );
    assert_eq!(assembler.push(SlowFrame::DataEnd { rev: 1 }), Err(ClipboardStreamError::UnexpectedFrame));

    assembler.push(SlowFrame::DataStart { rev: 1, owner, total_len: 4, sha256: digest(b"abcd") }).unwrap();
    assert_eq!(
        assembler.push(SlowFrame::DataChunk { rev: 1, seq: 1, data: b"ab".to_vec() }),
        Err(ClipboardStreamError::OutOfOrder)
    );
    assert!(!assembler.is_active());

    assembler.push(SlowFrame::DataStart { rev: 2, owner, total_len: 4, sha256: digest(b"abcd") }).unwrap();
    assembler.push(SlowFrame::DataChunk { rev: 2, seq: 0, data: b"ab".to_vec() }).unwrap();
    assert_eq!(
        assembler.push(SlowFrame::DataChunk { rev: 2, seq: 0, data: b"ab".to_vec() }),
        Err(ClipboardStreamError::OutOfOrder)
    );
    assert_eq!(assembler.buffered_len(), 0);

    assembler.push(SlowFrame::DataStart { rev: 3, owner, total_len: 4, sha256: [0; 32] }).unwrap();
    assert_eq!(
        assembler.push(SlowFrame::DataChunk { rev: 3, seq: 0, data: vec![0; MAX_SLOW_CHUNK_LEN + 1] }),
        Err(ClipboardStreamError::Rejected(ClipboardRejectReason::TooLarge))
    );
    assert_eq!(assembler.buffered_len(), 0);

    assembler.push(SlowFrame::DataStart { rev: 4, owner, total_len: 4, sha256: [0; 32] }).unwrap();
    // 过期版本的 DataReject 不得清掉正在进行的新版本流。
    assert_eq!(
        assembler.push(SlowFrame::DataReject { rev: 3, reason: ClipboardRejectReason::Busy }),
        Err(ClipboardStreamError::OutOfOrder)
    );
    assert!(assembler.is_active());
    assert_eq!(
        assembler.push(SlowFrame::DataReject { rev: 4, reason: ClipboardRejectReason::Disabled }),
        Err(ClipboardStreamError::Rejected(ClipboardRejectReason::Disabled))
    );
    assert!(!assembler.is_active());
}

#[test]
fn slow_decode_header_rejects_unknown_type_immediately() {
    assert_eq!(kvm_proto::slow::decode_header([0x7F, 0, 0x00, 0x01, 0x00, 0x00]), Err(ProtoError::UnknownType(0x7F)));
}
