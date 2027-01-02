//! `clipboard_logic` 的纯逻辑单测（拆分以控制 `clipboard_logic.rs` 在 500 行以内）。

use crate::windows::clipboard_logic::*;

use std::cell::Cell;

#[test]
fn converts_utf16_clipboard_text_with_crlf_and_trailing_nul() {
    let units = wire_to_windows_clipboard_utf16("line1\nline2\n");
    let expected_prefix: Vec<u16> = "line1\r\nline2\r\n".encode_utf16().collect();
    assert_eq!(&units[..units.len() - 1], expected_prefix.as_slice());
    assert_eq!(*units.last().unwrap(), 0);
    assert_eq!(windows_clipboard_to_wire(&units).unwrap(), "line1\nline2\n");

    // 已含 CRLF 的输入不会重复插 \r，孤立 \r 也会归一。
    assert_eq!(windows_text_for_clipboard("a\r\nb\rc\n"), "a\r\nb\r\nc\r\n");
    assert_eq!(normalize_line_endings_lf("a\r\nb\rc\n"), "a\nb\nc\n");
    assert_eq!(wire_text_from_windows("a\r\nb\r\n"), "a\nb\n");

    // 代理对（emoji）与非法代理项处理。
    let emoji = wire_to_windows_clipboard_utf16("hi 👋\n");
    assert_eq!(emoji.len(), "hi 👋\r\n".encode_utf16().count() + 1);
    assert_eq!(windows_clipboard_to_wire(&emoji).unwrap(), "hi 👋\n");
    assert_eq!(decode_utf16_units(&[0xD800]), None);
    assert_eq!(decode_utf16_units(&[0x0041, 0x0000, 0x0000]).unwrap(), "A");
    assert_eq!(encode_utf16_units("AB"), vec![0x0041, 0x0042]);
}

#[test]
fn hashes_lf_normalized_text_independently_of_crlf() {
    assert_eq!(text_sha256_hex("a\r\nb"), text_sha256_hex("a\nb"));
    assert_eq!(text_sha256_hex("a\nb").len(), 64);
    assert_ne!(text_sha256_hex("a"), text_sha256_hex("b"));
}

#[test]
fn clipboard_filter_dedupes_sequence_and_suppresses_self_writes() {
    let mut filter = ClipboardFilter::new();
    filter.note_self_write("hello\n");
    assert_eq!(filter.observe(10, true, "hello\r\n"), ClipboardObservation::IgnoredSelfWrite);
    assert_eq!(filter.last_sequence(), 10);

    // 同一个系统序列号重复通知一律忽略，即使文本不同。
    assert_eq!(filter.observe(10, false, "other"), ClipboardObservation::IgnoredDuplicate);

    // 第三方剪贴板工具抹掉自定义格式但内容哈希一致：仍判为本机写入回环。
    assert_eq!(filter.observe(11, false, "hello\r\n"), ClipboardObservation::IgnoredSelfWrite);

    // 外部新内容放行，换行统一为 LF，并清除旧自写指纹。
    assert_eq!(
        filter.observe(12, false, "world\r\n"),
        ClipboardObservation::External { text: "world\n".into(), sequence: 12 }
    );
    assert_eq!(
        filter.observe(13, false, "hello\n"),
        ClipboardObservation::External { text: "hello\n".into(), sequence: 13 }
    );
    assert_eq!(filter.observe(13, false, "hello\n"), ClipboardObservation::IgnoredDuplicate);
}

#[test]
fn open_clipboard_retry_policy_uses_bounded_exponential_backoff() {
    let policy = RetryPolicy::default();
    assert_eq!(
        policy.delays(),
        vec![Duration::from_millis(2), Duration::from_millis(4), Duration::from_millis(8), Duration::from_millis(16),]
    );

    let capped = RetryPolicy {
        max_attempts: 6,
        initial_delay: Duration::from_millis(10),
        multiplier: 3,
        max_delay: Duration::from_millis(25),
    };
    assert_eq!(
        capped.delays(),
        vec![
            Duration::from_millis(10),
            Duration::from_millis(25),
            Duration::from_millis(25),
            Duration::from_millis(25),
            Duration::from_millis(25),
        ]
    );

    let attempts = Cell::new(0u32);
    let mut sleeps = Vec::new();
    let result = retry_with_backoff(
        &policy,
        || {
            attempts.set(attempts.get() + 1);
            if attempts.get() >= 3 { Some("opened") } else { None }
        },
        |d| sleeps.push(d),
    );
    assert_eq!(result, Some("opened"));
    assert_eq!(attempts.get(), 3);
    assert_eq!(sleeps, vec![Duration::from_millis(2), Duration::from_millis(4)]);

    let mut failed_attempts = 0u32;
    let mut failed_sleeps = Vec::new();
    let result = retry_with_backoff::<()>(
        &policy,
        || {
            failed_attempts += 1;
            None
        },
        |d| failed_sleeps.push(d),
    );
    assert_eq!(result, None);
    assert_eq!(failed_attempts, 5);
    assert_eq!(failed_sleeps.len(), 4);
}

#[test]
fn read_capacity_precheck_uses_worst_case_crlf_expansion_terminator_and_bounded_slack() {
    // GlobalSize 以字节计，UTF-16 每码元 2 字节；奇数尾字节按整除丢弃。
    assert_eq!(utf16_units_from_global_bytes(64), 32);
    assert_eq!(utf16_units_from_global_bytes(65), 32);
    assert_eq!(utf8_upper_bound_from_utf16_units(usize::MAX), usize::MAX);

    // 上限 100 字节：容量上限 = 100*2 + 1(NUL) + 64(有界余量) = 265 码元。
    let limit = read_capacity_limit_units(100);
    assert_eq!(limit, 100 * 2 + 1 + READ_CAPACITY_SLACK_UNITS);
    assert_eq!(limit, 265);
    assert_eq!(check_read_capacity(limit * 2, 100).ok(), Some(limit));
    assert_eq!(check_read_capacity((limit - 1) * 2, 100).ok(), Some(limit - 1));
    // 超过容量上限：在 GlobalLock 之前直接拒绝，报告的下界为 max_bytes + 1。
    assert!(matches!(
        check_read_capacity((limit + 1) * 2, 100),
        Err(PlatformError::ClipboardTooLarge { byte_len: 101, max_bytes: 100 })
    ));
    // 巨大的 GlobalSize（2 MiB 容量）在 1024 字节上限下必然被容量预检拒绝。
    assert!(matches!(check_read_capacity(2 * 1024 * 1024, 1024), Err(PlatformError::ClipboardTooLarge { .. })));
}

#[test]
fn write_prescreen_uses_actual_utf8_bytes_not_worst_case_upper_bound() {
    let ascii = "a".repeat(2 * 1024 * 1024);
    assert_eq!(ascii.len(), 2 * 1024 * 1024);
    assert!(check_write_within_limit(&ascii, 4 * 1024 * 1024).is_ok());

    // 恰好等于上限放行，超限 1 字节拒绝。
    let exact = "x".repeat(64);
    assert!(check_write_within_limit(&exact, 64).is_ok());
    assert!(matches!(
        check_write_within_limit(&exact, 63),
        Err(PlatformError::ClipboardTooLarge { byte_len: 64, max_bytes: 63 })
    ));

    // 中文（3 字节/字符）与多行 CRLF 按实际 UTF-8 字节数判定。
    let cn = "中文文本\r\n第二行\n".to_string();
    let cn_bytes = cn.len();
    assert!(check_write_within_limit(&cn, cn_bytes).is_ok());
    assert!(matches!(
        check_write_within_limit(&cn, cn_bytes - 1),
        Err(PlatformError::ClipboardTooLarge { byte_len, max_bytes }) if byte_len == cn_bytes && max_bytes == cn_bytes - 1
    ));

    // 代理对（emoji，4 字节 UTF-8 / 2 个 UTF-16 码元）同样按实际字节计。
    let emoji = "hi 👋\n".to_string();
    assert_eq!(emoji.len(), 8, "h+i+space(3) + emoji(4) + LF(1)");
    assert!(check_write_within_limit(&emoji, 8).is_ok());
    assert!(matches!(check_write_within_limit(&emoji, 7), Err(PlatformError::ClipboardTooLarge { .. })));
}

/// 把一段 UTF-16 文本按 Win32 剪贴板布局（末尾 NUL + 容量填充）构造出来，走与生产相同的
/// `read_utf16_bytes_within_limit`（包含 `GlobalSize` 预检 + NUL 扫描 + 完整解码）路径。
fn read_via_shared_path(text: &str, padding: &[u16], max_bytes: usize) -> Result<Option<String>, PlatformError> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    units.extend_from_slice(padding);
    let global_bytes = units.len() * std::mem::size_of::<u16>();
    read_utf16_bytes_within_limit(global_bytes, &units, max_bytes)
}

#[test]
fn scan_and_decode_rejects_oversized_global_size_before_locking_memory() {
    let mut lock_called = false;
    let max_bytes = 64;
    let oversized_global_bytes = (read_capacity_limit_units(max_bytes) + 1) * 2;
    let err = scan_and_decode_utf16(oversized_global_bytes, max_bytes, |_cap| {
        lock_called = true;
        Ok(None)
    })
    .unwrap_err();
    assert!(!lock_called, "GlobalLock reader must never be invoked when GlobalSize exceeds read capacity limit");
    assert!(matches!(err, PlatformError::ClipboardTooLarge { byte_len: 65, max_bytes: 64 }));
}

#[test]
fn read_path_handles_ascii_exact_limit_and_one_byte_over() {
    // 5 字节 ASCII：上限 4 必须拒绝（旧实现会截断成 4 字节成功返回）。
    assert!(matches!(
        read_via_shared_path("hello", &[], 4),
        Err(PlatformError::ClipboardTooLarge { byte_len: 5, max_bytes: 4 })
    ));
    // 恰好 4 字节放行。
    assert_eq!(read_via_shared_path("abcd", &[], 4).unwrap().as_deref(), Some("abcd"));
    // 超 1 字节拒绝。
    assert!(matches!(
        read_via_shared_path("abcde", &[], 4),
        Err(PlatformError::ClipboardTooLarge { byte_len: 5, max_bytes: 4 })
    ));
}

#[test]
fn read_path_handles_crlf_expansion_exactly_and_over_limit() {
    // Windows 剪贴板里是 "a\r\nb\r\n"（6 码元），归一后是 "a\nb\n"（4 字节）。
    assert_eq!(read_via_shared_path("a\r\nb\r\n", &[], 4).unwrap().as_deref(), Some("a\nb\n"));
    // 上限 3 时真实归一后 4 字节超限（不会被 CRLF 展开误判为 6 字节，也不会被截短）。
    assert!(matches!(
        read_via_shared_path("a\r\nb\r\n", &[], 3),
        Err(PlatformError::ClipboardTooLarge { byte_len: 4, max_bytes: 3 })
    ));
    // 全换行最坏膨胀：N 个 "\n" 在剪贴板中是 2N 个码元，归一后 N 字节恰好达限。
    let many_newlines = "\r\n".repeat(10);
    assert_eq!(read_via_shared_path(&many_newlines, &[], 10).unwrap().as_deref(), Some("\n".repeat(10).as_str()));
    // 容量预检必须容忍这种 2 倍膨胀（容量 21 码元 <= limit(10)=86 码元）。
    assert!(capacity_ok_for(&many_newlines, 10));
}

fn capacity_ok_for(clipboard_text: &str, max_bytes: usize) -> bool {
    let global_bytes = (clipboard_text.encode_utf16().count() + 1) * 2;
    check_read_capacity(global_bytes, max_bytes).is_ok()
}

#[test]
fn read_path_handles_surrogate_pairs_and_nul_padding() {
    // 代理对（emoji）：4 字节 UTF-8 / 2 个 UTF-16 码元。
    assert_eq!(read_via_shared_path("hi 👋", &[], 7).unwrap().as_deref(), Some("hi 👋"));
    assert!(matches!(
        read_via_shared_path("hi 👋", &[], 6),
        Err(PlatformError::ClipboardTooLarge { byte_len: 7, max_bytes: 6 })
    ));

    // NUL 之后的填充（可能未初始化/非法代理项）不被读取：只按完整前缀解码。
    let padding = [0xD800u16, 0xFFFF, 0x0041, 0x0000, 0x0043];
    assert_eq!(read_via_shared_path("hi\n", &padding, 100).unwrap().as_deref(), Some("hi\n"));
    // 首个码元即 NUL → 空文本（None）。
    assert_eq!(read_utf16_bytes_within_limit(6, &[0u16, 0x0041, 0x0042], 100).unwrap(), None);
}

#[test]
fn read_path_rejects_missing_nul_instead_of_truncating() {
    // 没有终止 NUL（到容量界仍找不到）：明确拒绝，绝不能把前缀当完整文本返回。
    let units = [b'a' as u16, b'b' as u16, b'c' as u16, b'd' as u16, b'e' as u16];
    let global_bytes = units.len() * 2;
    let err = read_utf16_bytes_within_limit(global_bytes, &units, 64).unwrap_err();
    assert!(
        matches!(err, PlatformError::Io(ref e) if e.kind() == std::io::ErrorKind::InvalidData),
        "missing NUL must be an explicit InvalidData error, got {err:?}"
    );
    // 同样拒绝：内容超限但无 NUL（no truncation success）。
    assert!(read_utf16_bytes_within_limit(global_bytes, &units, 4).is_err());
}

#[test]
fn clipboard_filter_tracks_dynamic_max_bytes_with_default_fallback() {
    let mut filter = ClipboardFilter::new();
    assert_eq!(filter.max_bytes(), DEFAULT_MAX_CLIPBOARD_BYTES);
    filter.set_max_bytes(2 * 1024 * 1024);
    assert_eq!(filter.max_bytes(), 2 * 1024 * 1024);
    filter.set_max_bytes(0);
    assert_eq!(filter.max_bytes(), DEFAULT_MAX_CLIPBOARD_BYTES);
}

#[test]
fn latest_slot_keeps_only_newest_value_with_bounded_memory() {
    let mut slot: LatestSlot<u32> = LatestSlot::new();
    assert!(slot.is_empty());
    assert_eq!(slot.take(), None);
    slot.publish(1);
    slot.publish(2);
    slot.publish(3);
    assert!(!slot.is_empty());
    assert_eq!(slot.take(), Some(3), "newest value wins and earlier values are dropped");
    assert!(slot.is_empty());
    assert_eq!(slot.take(), None);
}

#[test]
fn clipboard_too_large_error_can_be_published_through_latest_slot() {
    let mut slot: LatestSlot<Result<String, PlatformError>> = LatestSlot::new();
    slot.publish(Err(PlatformError::ClipboardTooLarge { byte_len: 100, max_bytes: 50 }));
    // 超限错误保留最新：随后一次有效复制覆盖它(代表下一次复制仍可同步)。
    slot.publish(Ok("ok".into()));
    assert!(matches!(slot.take(), Some(Ok(ref s)) if s == "ok"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn latest_event_channel_never_falsely_closes_under_concurrent_publish_and_coalesces_latest() {
    let (tx, mut rx) = latest_event_channel::<Result<u64, PlatformError>>();

    // 连续高速发布在消费前合并为最新值，不丢失最终事件也不产生假 Closed。
    tx.publish(Err(PlatformError::ClipboardTooLarge { byte_len: 200, max_bytes: 100 }));
    tx.publish(Ok(1));
    tx.publish(Ok(2));
    assert_eq!(rx.recv().await.unwrap().unwrap(), 2);

    // 并发多线程发布与接收：绝不会因空通知竞态提前返回 None/Closed，最终必须收到末值。
    let producer = std::thread::spawn(move || {
        for seq in 1u64..=2000 {
            tx.publish(Ok(seq));
            if seq % 17 == 0 {
                std::thread::yield_now();
            }
        }
        // 显式发布末值后再 drop，验证关闭前会先排空末值。
        tx.publish(Ok(999_999));
    });

    let mut last_seen = 0u64;
    while let Some(item) = rx.recv().await {
        let v = item.unwrap();
        assert!(v >= last_seen, "latest channel must remain monotonic, got {v} after {last_seen}");
        last_seen = v;
    }
    producer.join().unwrap();
    assert_eq!(last_seen, 999_999, "final published value must be delivered before channel closes");
}
