# EdgeKVM 编码与审查规范（CODING_STANDARDS.md）

> 本文只记录**无法由 `rustfmt` / `clippy` / `cargo deny` / `node --check` 机械捕获**的工程判断规则，供代码审查与设计取舍使用。工具已强制执行的项见根 `Cargo.toml`、`clippy.toml`、`deny.toml` 与 `scripts/check.sh`。

## 1. 领域词汇与 ADR 一致性

- 公开类型、控制接口字段、界面文案、日志与测试命名严格对齐 `GLOSSARY.md`（**设备**、**信任设备群**、**配对码**、**屏幕**、**本机屏组**、**全局排布**、**共享边**、**鼠标所在屏**、**焦点屏幕**、**焦点锁定**、**文本剪贴板**、**后台引擎**、**控制界面**），不混用 `_Avoid_` 同义词。
- 不在无充分理由的情况下违背 `docs/adr/0001~0004`；若发现实现与 ADR 冲突，先标出冲突点并说明代价，再决定修代码还是修订 ADR。

## 2. 模块深度、分层与文件内聚

- **纯逻辑零 IO 铁律**：`kvm-event`、`kvm-layout`、`kvm-proto`、`kvm-core` 绝不引入网络、文件系统、桌面门户或系统线程；状态机与几何逻辑必须通过输入事件 → 输出动作在毫秒级内存中可测。
- **薄组合根、深接口**：`kvm-daemon` 只负责装配、事件循环与控制接口暴露，不把几何算法或对等状态机写回 daemon；跨模块交互通过窄接口（如原子化 `DaemonHandle` 命令）完成，避免把多步读写拆分给调用方造成竞态或多次同步落盘。
- **避免横向切碎大结构体**：遵循 ADR-0004 单文件原则（核心逻辑文件尽量 ≤ 400–500 行），但拆文件时优先提炼带窄接口的子模块，而不是在平级文件间暴露大量 `pub(crate)` 字段或形成双向循环依赖。
- **窄 `pub` 表面**：模块内部实现细节与测试替身（`mock` / `discovery_mock`）不无条件暴露到生产公开接口，测试替身一律收敛到 `#[cfg(any(test, feature = "test-utils"))]`。

## 3. 并发、锁纪律与防卡死

- **热路径禁阻塞**：不把同步 OS 钩子、`evdev` 读取或阻塞式 Win32 API 直接放到 Tokio 工作线程（使用专用 OS 线程 + 有界通道桥接）；控制热路径不引入无界任务派生或无超时阻塞写（如 SSE 推送必须带写超时与并发上限）。
- **锁纪律**：绝不跨越 `.await` 持有 `std::sync::Mutex` / `RwLock`；简单标量共享优先用原子类型（`AtomicU64`/`AtomicBool`）；锁中毒不得静默吞掉撤销/安全状态变更，应恢复并记录告警。
- **有界背压**：网络发送/接收队列、TLS 握手并发、SSE 连接数均需有明确上限；队列满时按 ADR-0003 主动断开并释放本机抓取，禁止无限排队导致键鼠锁死。

## 4. 安全边界与防卡键不变量

- **信任准入（ADR-0001）**：未鉴权局域网 UDP 发现报文只能作为拨号候选地址，绝不能直接覆写 `TrustStore` 的已验证地址缓存；撤销清除（`clear_revocation_on_re_pair`）只允许在真实 6 位**配对码**握手完成，或收到已鉴权群内可信设备同步的重新配对记录且经本机准入策略/人工审批通过后触发。
- **防卡键不变量（ADR-0003）**：任何断线、心跳超时、抢占、本地动手收回、会话重置或逃生热键（`LeftCtrl + LeftAlt + Backspace`）路径，都必须按来源设备全量释放 `KeyGuard` 中已按下的按键与鼠标按钮。
- **本机控制接口（ADR-0004）**：仅允许绑定回环地址（`127.0.0.1` / `[::1]`），强制一次性随机口令、`Host`/`Origin`/`Referer` 校验、防点击劫持响应头（`frame-ancestors 'none'`、`X-Frame-Options: DENY`、`X-Content-Type-Options: nosniff`），拒绝重复关键 HTTP 头与 `Transfer-Encoding` 走私；日志与 `Debug` 输出绝不打印明文口令。
- **Win32 `unsafe` 边界**：`unsafe` 仅允许存在于 `crates/kvm-platform/src/windows/` 的 5 个 Win32 FFI 适配模块（`capture_hooks.rs`、`capture_win32.rs`、`clipboard_win32.rs`、`display_win32.rs`、`injector_win32.rs`）中，**每一个** `unsafe` 块与 `unsafe fn` 都必须带具体、准确的 `// SAFETY:` 不变量说明（指针生命周期、线程归属、缓冲区大小、所有权转移或 FFI 前置条件），严禁空话；`clipboard_logic.rs`、`clipboard_client.rs`、`clipboard_worker.rs` 等跨平台纯逻辑/编排子模块保持零 `unsafe`。UIPI 注入失败保持有界重试并返回 `PermissionDenied`。

## 5. 内嵌控制界面（`ui/`）

- 零构建纯 ES 模块，不引入打包器、外链 CDN 脚本或炫酷动效/光晕/粒子（ADR-0004 灰黑极简工具风）。
- 禁止使用 `innerHTML`、`outerHTML`、`insertAdjacentHTML`、`document.write`、`eval`、`new Function`；动态文本一律用 DOM API + `textContent` 或 `<canvas>` 渲染。
- 配对确认弹窗默认焦点必须在「拒绝」，禁止回车误触「接受」。

## 6. 在接口层做测试

- 优先通过模块公开接口或 4 项平台替身 / 单机多后台引擎模拟群测覆盖真实端到端不变量，减少只断言内部源码字符串的脆弱测试。
- 每次修复安全、并发或几何边界 bug，同步补一条最小定向回归测试锁死该边界条件。
