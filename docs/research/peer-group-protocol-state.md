# 多设备对等信任设备群的传输协议、全局排布同步与并发控制模式调研

> 对应调研任务：[Huy4z/edgekvm#4](https://github.com/Huy4z/edgekvm/issues/4)  
> 适用范围：局域网内少于 10 台**设备**的对等**信任设备群**（无中心控制端），支持 Windows 10/11 与现代 Linux，默认点击切换**焦点屏幕**（支持切换为跟随**鼠标所在屏**），剪贴板仅同步纯**文本剪贴板**。  
> 调研对象（均为一手源码）：[`feschber/lan-mouse`](https://github.com/feschber/lan-mouse/tree/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8)、[`deskflow/deskflow`](https://github.com/deskflow/deskflow/tree/df2e604e7853a2d43d125d0e0d0216435cbb54a2)、微软 PowerToys [`MouseWithoutBorders`](https://github.com/microsoft/PowerToys/tree/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders) 及 EdgeKVM 现有代码（commit `b5c0e7a`）。

---

## 一、核心调研结论速览

| 调研维度 | 标杆项目的主流做法与坑点 | 对 EdgeKVM（局域网 < 10 台设备）的推荐方案 |
| :--- | :--- | :--- |
| **1. 传输层与协议** | `lan-mouse` 用 UDP+DTLS（低延迟但无可靠流、无剪贴板、需手工重发 `Enter`）；`Deskflow` 用单条 TCP+TLS + 512 KiB 剪贴板分块（大文本与输入共流）；`MouseWithoutBorders` 用**双端口 TCP**（15101 走 32/64B 定长输入包，15100 专走剪贴板按需拉取）+ `NoDelay=true`。 | **控制与输入优先走可靠传输，输入与剪贴板必须通道隔离**。近期直接复用现有 `rustls` mTLS + `TCP_NODELAY`，通过**双通道（实时控制/输入连接 + 独立的文本剪贴板按需拉取连接）**彻底消除大文本对 1000Hz 鼠标的队头阻塞；同时因 `quinn` 天然复用现有 `rustls` 指纹校验器，保留 **QUIC（控制可靠流 + 剪贴板独立流 + 鼠标位移可切换可靠/Datagram）** 作为可插拔传输实现，用于 Wi-Fi 弱网实测对比。**文本剪贴板**采用“元数据广播 + 切入时按需拉取 + 流式大小硬上限”。 |
| **2. 全局排布与在线状态同步** | `Deskflow` 依赖中心设备配置；`lan-mouse` 无同步、各设备手改本地配置；`MouseWithoutBorders` 广播 4 格矩阵但无版本号、无冲突裁决、限死 4 台且每次同步重连。 | **不引入 Raft/Paxos（会制造半数离线不可修改的反向故障），也不用细粒度坐标 CRDT（易合并出拼图重叠）**。将状态拆为两类：① 慢变持久化状态（**全局排布**、信任列表）用 **带单调修订号（Lamport 逻辑时钟）+ `DeviceId` 平局决胜的全量快照广播 + 重连反熵对齐**；② 快变瞬态状态（各设备自己的**本机屏组**几何信息、在线状态）遵循**单写者权威发布 + 直连全互联心跳（最多 9 条连接/设备）**。 |
| **3. 并发控制与“鼠标所在屏 ≠ 焦点屏幕”** | `Deskflow`、`MouseWithoutBorders`、`lan-mouse` 三者均将鼠标和键盘绑死在同一目标设备上；EdgeKVM 现有 `InputCapture::set_grab(bool)` 也把键鼠绑在同一个布尔开关里。 | 将状态机拆为**正交的指针通道（鼠标所在屏）与键盘通道（焦点屏幕）**，平台抓取接口拆为独立掩码 `GrabMask { mouse, keyboard }`；多设备抢占由**被控端按租约单点裁决**（最后活跃抢占 + `DeviceId` 字典序破除并发环路）；跨多台设备连续穿越**共享边**时采用 **一跳移交（`NextMachine`）** 禁止二次中继；保留并按 `PeerId` 隔离 `KeyGuard`、松键切换和底层逃生热键。 |

### 标杆项目横向事实对照表

| 维度 | `lan-mouse` (`deac540`) | `Deskflow` (`df2e604`) | `MouseWithoutBorders` (`8ac4e2e`) | EdgeKVM 现状 (`b5c0e7a`) |
| :--- | :--- | :--- | :--- | :--- |
| **组网模型** | 点对点配置（无统一群状态） | 中心主设备 + 多个从属设备（星型） | 对等设备群（硬上限 `MAX_MACHINE = 4`） | 1 对 1（`listen` / `connect` 区分优先级） |
| **传输层** | UDP + DTLS（`webrtc-dtls`） | TCP + TLS（`TCP_NODELAY` + KeepAlive） | 双端口 TCP（15101 消息 / 15100 剪贴板，`NoDelay=true`） | TCP + TLS 1.3 mTLS（`TCP_NODELAY`，SHA-256 指纹白名单） |
| **输入帧长度** | 定长，最大 `MAX_EVENT_SIZE = 21` 字节 | 变长带长度前缀，上限 4 MiB | 定长 32 / 64 字节（`PACKAGE_SIZE` / `PACKAGE_SIZE_EX`） | 4 字节头 + 负载，硬上限 `MAX_PAYLOAD = 64` 字节 |
| **剪贴板支持** | 无 | 推模式 + 512 KiB 分块（`DataStart/Chunk/End`） | 仅广播元信息，切入或请求时经独立 TCP 端口按需拉取 | 尚未支持（受限于 `MAX_PAYLOAD = 64` 与 `Frame: Copy`） |
| **排布同步** | 无（每台设备手写 `config.toml`） | 中心设备单方持有 | 全量广播 4 格矩阵（无版本号、覆盖写） | 无（一期为热键切换，无**全局排布**） |
| **鼠标/焦点分离** | 不支持（单一 `active_client`） | 不支持（单一 `m_active`） | 不支持（单一 `DesMachineID`） | 不支持（单一 `State` 与 `set_grab(bool)`） |
| **心跳/离线判定** | 500ms 发 4 次 Ping（2s 无回断连）；被控端 1s 无包即放键 | 3s 一次 KeepAlive，连丢 3 次（9s）断连 | `MachinePool` 活跃时间戳 + 写异常立即标离线 | 1s 一次 Ping，3s 无收包超时断连；发送队列满 4096 帧即断连 |

---

## 二、领域一：传输层与协议设计（TCP+mTLS vs QUIC/UDP）

### 2.1 一手源码里的工程实证

#### 1. `feschber/lan-mouse`：纯 UDP + DTLS 的极简路线与代价
- **传输与加密**：使用 `webrtc-dtls = "0.12.0"` 包装 `tokio::net::UdpSocket`（[`Cargo.toml`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/Cargo.toml#L58-L65)），自签名证书 + SHA-256 指纹白名单认证（[`src/listen.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/listen.rs#L173-L185)）。
- **包大小与前向兼容**：协议最大帧仅 21 字节（`type: u8 + time: u32 + dx: f64 + dy: f64`，[`lan-mouse-proto/src/lib.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/lan-mouse-proto/src/lib.rs#L11-L13)）。每个 DTLS `recv` 天然是一条独立数据报，遇到不认识的新帧类型可以直接跳过而不破坏帧边界（[`src/listen.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/listen.rs#L198-L216)）。
- **不可靠传输暴露的真实代价**：
  1. **控制信令必须手工做可靠重传**：在 [`src/capture.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/capture.rs#L380-L397) 中，进入目标设备后状态机停在 `State::WaitingForAck`，在收到对端 `Ack` 之前，每一条输入事件都被替换成重发 `ProtoEvent::Enter`；
  2. **没有剪贴板和排布同步能力**：`ProtoEvent` 仅有输入、Enter/Leave/Ack、Ping/Pong、Hello 几类定长短消息（[`lan-mouse-proto/src/lib.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/lan-mouse-proto/src/lib.rs#L45-L76)），一旦要传输数 KB~数 MB 的**文本剪贴板**或**全局排布**快照，裸 DTLS/UDP 既受 MTU 限制又缺可靠分片重组，必须额外再造一套可靠流协议。
  3. **连接保活靠轮询重发**：[`src/connect.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/connect.rs#L225-L251) 每 500ms 连发 4 次 Ping（允许个别 UDP 包丢失），2 秒内无一次 Pong 才判离线。

#### 2. `deskflow/deskflow`：单连接 TCP + TLS 与剪贴板分块的教训
- **Socket 调优**：在 [`src/lib/net/TCPSocket.cpp`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/net/TCPSocket.cpp#L283-L289) 建连后立刻打开 `TCP_NODELAY`（注释直指“鼠标移动延迟后价值大打折扣”）和 `SO_KEEPALIVE`。
- **剪贴板分块与历史安全坑点**：
  - `ProtocolTypes.h` 声明最大单帧 `PROTOCOL_MAX_MESSAGE_LENGTH = 4 * 1024 * 1024`（4 MiB，[`ProtocolTypes.h`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/deskflow/ProtocolTypes.h#L110-L120)），虽然注释写“32KB chunks”，但实际源码 [`StreamChunker.cpp`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/deskflow/StreamChunker.cpp#L14-L53) 使用的是 `g_chunkSize = 512 * 1024`（512 KiB），按 `DataStart（总大小） -> DataChunk* -> DataEnd` 三段写入同一条 TCP 流。
  - **队头阻塞风险**：512 KiB 分块和鼠标/按键复用同一条 TCP 连接；如果用户在百兆 Wi-Fi 上复制 2 MB 文本后立刻移动鼠标，大块数据塞满发送缓冲区会直接拖慢鼠标响应。
  - **流式上限防 OOM 教训**：[`ClipboardChunk.cpp`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/deskflow/ClipboardChunk.cpp#L24-L27) 在修复安全漏洞后加入了 `wouldExceed(currentSize, extraSize, limit)`，在收到 `DataStart` 和**每一个** `DataChunk` 时实时校验总大小，防止恶意或故障对端先报小尺寸再无限追加撑爆内存。

#### 3. 微软 `MouseWithoutBorders`：双 TCP 通道 + 剪贴板按需拉取
- **物理隔离的“快慢双端口”**：在 [`SocketStuff.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Class/SocketStuff.cs#L498-L499) 中，同时监听两个 TCP 端口：
  - `TcpPort + 1`（默认 15101，`skMessageServer`）：专跑 32/64 字节定长输入与控制包（[`Package.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Core/Package.cs#L15-L22)、[`DATA.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Core/DATA.cs#L25-L74)），开启 `currentSocket.NoDelay = true`、发送超时 500ms（[`SocketStuff.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Class/SocketStuff.cs#L1399-L1402)）；
  - `TcpPort`（默认 15100，`skClipboardServer`）：专跑剪贴板与大块数据流，彻底避免剪贴板传输阻塞实时键鼠。
- **按需拉取（Lazy Pull）而非全群盲推**：在 [`Receiver.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Core/Receiver.cs#L272-L290) 中，复制操作发生时，设备只发极小的 `PackageType.Clipboard` 通知（记录“哪台设备有最新剪贴板”）；直到用户把鼠标切到目标设备（`PackageType.MachineSwitched`）或发起请求（`PackageType.ClipboardAsk`）时，才通过剪贴板通道按需拉取正文。这样在 5~9 台设备的群里，日常在单台电脑上频繁 Ctrl+C 不会反复把几百 KB 文本广播给 8 台根本没在用的设备。

---

### 2.2 局域网 < 10 台设备：TCP+mTLS (`TCP_NODELAY`) vs QUIC (`quinn`) 硬核对比

在 EdgeKVM 现有代码中，1000Hz 鼠标移动每帧为 20 字节（[`crates/kvm-proto/src/lib.rs`](../../crates/kvm-proto/src/lib.rs#L241-L244)），且 `EvdevTranslator` 已在 `SYN_REPORT` 合并 `REL_X`/`REL_Y`（[`crates/kvm-platform/src/linux.rs`](../../crates/kvm-platform/src/linux.rs#L175-L184)），写任务也已把同批排队帧合并单次 `write_all`（[`crates/kvm-transport/src/connection.rs`](../../crates/kvm-transport/src/connection.rs#L84-L98)）。1000Hz 全速移动时的纯负载带宽仅 **20 KB/s**（含 TLS 1.3 记录与包头约 60–90 KB/s），远非带宽瓶颈，核心矛盾只在**尾延迟（抖动/队头阻塞）与大块剪贴板隔离**。

| 对比维度 | 方案 A：TCP + TLS 1.3 mTLS (`TCP_NODELAY`) + 双通道（快/慢流分离） | 方案 B：QUIC (`quinn`，单 UDP 端口多流 + RFC 9221 `DATAGRAM`) |
| :--- | :--- | :--- |
| **1000Hz 鼠标（有线 / 优质 Wi-Fi）** | 局域网 RTT 通常 0.2–1.5ms，关闭 Nagle 后与 QUIC 无体感差异；单字节流零乱序。 | RTT 同样 0.2–1.5ms；但每包走用户态 UDP + QUIC 帧解析，CPU 略高（在 1000Hz 下依然 < 1% 单核）。 |
| **1000Hz 鼠标（Wi-Fi 1%–3% 丢包抖动）** | **存在传输层队头阻塞**：丢 1 个鼠标位移包会卡住紧随其后的鼠标和按键，直到 TCP 重传（通常 10–50ms 级尾延迟尖刺）。 | **可消除跨流队头阻塞**：控制/按键走可靠流，剪贴板走独立可靠流，高频鼠标位移可走独立流或不可靠 `send_datagram`（[RFC 9221](https://datatracker.ietf.org/doc/html/rfc9221)）。但注意：**若相对位移 `dx/dy` 走不可靠 Datagram 丢包，会造成少量位移丢失**（手感轻微变短），若采用“由发送端纯推算远端光标坐标”会产生坐标漂移，必须依赖“被控端真实光标触边上报”才能安全丢包。 |
| **文本剪贴板大包隔离** | 若单连接需自行分片（≤ 16 KiB）+ 发送端优先队列；若仿 MWB **按需建立/复用独立慢通道 TCP 连接**（或单端口内按首包用途区分快/慢连接），实现极简且彻底零阻塞。 | **原生强项**：单条 QUIC 连接直接 `open_uni()` 开一条新可靠流发剪贴板，发完即关，协议栈底层自动隔离并做流控，完全不阻塞键鼠流。 |
| **加密与身份认证复用** | 现有 [`crates/kvm-transport/src/tls.rs`](../../crates/kvm-transport/src/tls.rs) 已完整跑通 `rustls` TLS 1.3 + `PinnedVerifier` 双向指纹校验，**零新增依赖**。 | `quinn` 底层同样直接复用 `rustls::ClientConfig` / `ServerConfig` 与同一个 `PinnedVerifier`，证书和指纹逻辑 100% 复用。 |
| **休眠唤醒与网络切换** | IP 变化或休眠后 TCP 必须断线重连（局域网 1-RTT TCP + 1-RTT TLS1.3 约 2–5ms，体验可接受）。 | 原生支持连接迁移（Connection Migration）与更快的 1-RTT/0-RTT 建连，笔记本合盖再开或 Wi-Fi/有线切换更平滑。 |
| **防火墙与部署摩擦** | Windows / Linux / 企业局域网对单端口 TCP 极度友好，几乎零踩坑。 | 少数路由器/企业 Wi-Fi/Windows 防火墙策略对高频 UDP 有额外限速或 MTU/分片异常（不过 `quinn` 默认带 PMTU 探测与保守 1200B 初始包）。 |

### 2.3 对 EdgeKVM 现有协议与传输层的具体改造建议

1. **传输抽象按“通道语义”而非“单帧列表”建模**：
   - 现有 `kvm-transport` 把连接抽象为单一的 `try_send(Frame)` / `recv() -> Frame`（[`connection.rs`](../../crates/kvm-transport/src/connection.rs#L33-L122)）。面向多设备与剪贴板，建议将上层接口抽象为 3 条逻辑通道（底层既可映射到“双 TCP+mTLS 连接”，也可映射到“单 QUIC 连接的多流 + Datagram”）：
     - **实时控制与按键通道**（可靠、有序、最高优先级）：`Hello`、心跳、**全局排布**快照、**本机屏组**通告、指针/焦点进入与退出、按键、鼠标按键、滚轮；
     - **高频鼠标位移通道**（可合帧、可独立于大块数据）：`MouseMotion { dx, dy }`；
     - **大块数据通道**（可靠、低优先级、独立流控）：**文本剪贴板**正文拉取。
2. **推荐落地路径（先稳后优，拒绝过早复杂度）**：
   - **主选（默认传输）**：延续已验证的 **TCP + TLS 1.3 mTLS（`TCP_NODELAY`）**，并在单监听端口上通过首帧握手字节区分「实时连接」与「剪贴板数据连接」（复用同一监听端口，不增加用户防火墙配端口负担，又能像 MouseWithoutBorders 一样物理隔离大文本传输）。
   - **可选演进后端**：在相同传输抽象下提供 **`quinn` QUIC 后端**（同样复用 `PinnedVerifier`），把“鼠标位移走可靠流 vs RFC 9221 Datagram”做成可观测配置，用真实 Wi-Fi 压测数据验证 P99 尾延迟收益，再决定是否将 QUIC 提升为默认。
3. **打破 `kvm-proto` 现有的三个硬限制**：
   - 当前 [`crates/kvm-proto/src/lib.rs`](../../crates/kvm-proto/src/lib.rs#L11-L42) 中 `MAX_PAYLOAD = 64`、`Frame: Copy`、帧头长度仅 `u16`（最大 64 KiB），完全无法承载**全局排布**快照（约 0.5–4 KiB）和**文本剪贴板**（常见几 KB 到 1–4 MiB）。
   - 建议拆分为两类消息边界：
     - **实时小帧**：仍保持紧凑二进制编码（零堆分配或小栈缓冲，上限如 4 KiB 足够承载**本机屏组**与**全局排布**快照），`Frame` 移除 `Copy`（保留 `Clone`）以支持小变长字段；
     - **文本剪贴板协议（借鉴 MWB 按需拉取 + Deskflow 流式上限）**：
       1. 复制时仅在实时通道广播轻量元数据 `ClipboardOffer { rev: u64, owner: DeviceId, byte_len: u32, sha256: [u8; 32] }`（< 64 字节）；
       2. 只有当目标设备成为**焦点屏幕**（或用户触发粘贴前预取）且本地剪贴板摘要不同时，才通过大块数据通道发送 `ClipboardFetch { rev }` 拉取 UTF-8 纯文本；
       3. 强制流式硬上限（例如默认 **4 MiB**，吸取 Deskflow 漏洞教训，在 `DataStart` 和每个分片接收时双检 `would_exceed`，超限即拒收并清理缓存，不拖垮连接）。
   - 协议头预留清晰的长度字段：遇到高版本未知帧类型时，如果是带长度前缀的帧，能按长度跳过（或在握手协商能力位图 `capabilities: u64`），避免 `lan-mouse` v0.11.0 曾遇到的新旧版本未知帧断连问题（[`lan-mouse-proto/src/lib.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/lan-mouse-proto/src/lib.rs#L65-L76)）。

---

## 三、领域二：全局排布与在线状态的对等同步（< 10 台设备最简方案）

### 3.1 标杆项目怎么做的？为什么都不能直接照抄？

1. **`Deskflow`**：纯中心化架构。只有“主设备”持有完整屏幕连接配置，其余设备启动时只能单向连接主设备（[`Server.cpp`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/server/Server.cpp#L43-L50)）。主设备一关机，其余设备全部失联，直接违背 EdgeKVM “任意**设备**离线不影响其余**设备**继续互联”的产品边界。
2. **`lan-mouse`**：彻底不做群内同步。每台设备各自维护本地 `config.toml` 中的 `[[clients]]` 列表及相对方向 `position = left|right|top|bottom`（[`src/config.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/config.rs#L63-L84)）。2 台设备还好，一旦到了 3–6 台设备，用户改一次摆放要逐台电脑改配置，极易出现“A 认为 B 在右边，B 却认为 A 在上边”的错位。
3. **`MouseWithoutBorders`**：做了对等同步，但实现非常粗糙：
   - 写死最多 4 台设备（`MAX_MACHINE = 4`，单行或 2×2 排列），用户在任一台设备拖动顺序后，通过 `PackageType.Matrix` 连续发出 4 个包覆盖全群（[`MachineStuff.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Core/MachineStuff.cs#L980-L1008)）；
   - **没有修订号与冲突裁决**：并发修改或网络延迟会导致后到的旧包覆盖新排布，且收到第 4 个槽位后会强行标记 `ReopenSocketDueToReadError = true` 触发全群重连；
   - **在线状态值得借鉴的部分**：[`MachinePool.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Class/MachinePool.cs#L19-L127) 用一把细粒度锁隔离设备在线表（绝不在锁内做网络 I/O 防死锁），同时结合“定时心跳时间戳”和“Socket 发送异常时立刻调用 `SetMachineDisconnected`”实现快速故障摘除。

### 3.2 三种分布式同步模式对比（针对 < 10 台局域网设备）

| 同步模式 | 工作原理 | 优点 | 致命短板 / 代价 | 是否适合 EdgeKVM |
| :--- | :--- | :--- | :--- | :--- |
| **Raft / Paxos 强一致共识** | 选出 Leader，所有**全局排布**修改必须超过半数（Quorum，如 5 台中至少 3 台在线）提交日志。 | 强线性一致，绝无分叉。 | **在桌面多设备场景是致命反模式**：用户家里配对了 4 台电脑，今天只开了 2 台（甚至只带 1 台笔记本出门想调配置），达不到 Quorum 就**完全无法修改排布或增删设备**！且引入日志压缩、选主超时、成员变更（Joint Consensus）等巨量工程复杂度。 | **明确排除** |
| **细粒度 CRDT（如 LWW-Map 按设备坐标独立合并）** | 每台设备的 `(x, y)` 坐标独立带时间戳，各自合并。 | 离线可编辑，最终必然收敛。 | **会合并出语义非法的拼图**：如果用户甲把设备 B 拖到 A 右边，用户乙同时把设备 C 也拖到 A 右边，按设备键独立合并后 B 和 C 会在二维平面上**完全重叠**，破坏**共享边**几何不变量。 | **不推荐用于排布坐标**（适合无几何约束的独立键值，如设备昵称） |
| **版本化全量快照广播（Lamport 逻辑时钟 + 确定性平局决胜 + 建连反熵）** | 每次在**控制界面**拖拽保存**全局排布**时，将整张排布作为一个原子快照打包，附带 `(rev, author_id)` 广播给所有在线设备；离线设备上线建连时互换 `(rev, digest)`，落后方直接拉取全量快照覆盖。 | ① **0 依赖、单台离线可改**；② **整图原子替换，永远保证几何合法（无重叠/裂缝）**；③ < 10 台设备的整张排布 JSON/二进制仅 **~1–2 KiB**，全量同步开销可忽略；④ 代码不到 150 行，100% 可纯逻辑单测。 | 极端情况下“两台彼此断网的设备同时修改排布”，重连后只能保留其中一个版本（另一版本被覆盖，而非合并）。但对个人/小团队极低频的排布调整而言完全可接受，且可通过 UI 提示“已同步来自设备 X 的最新排布”。 | **强烈推荐（最简且最稳）** |

### 3.3 推荐的状态分层同步设计

在**信任设备群**（< 10 台**设备**）中，把需要同步的数据严格拆成**两类不同所有权的状态**，冲突面瞬间缩小到极致：

1. **单写者瞬态状态（天然零冲突，绝不持久化）**
   - **各设备的本机屏组（`DisplayGroup`）**：每台**设备**的物理**屏幕**数量、分辨率、缩放比例、多屏相对坐标，只由**这台设备自己的后台引擎**从操作系统读取并权威发布 `DisplayGroupUpdate { device_id, display_rev, screens: Vec<Rect> }`。其他设备只读缓存，绝不修改别人的**本机屏组**，因此不存在多写冲突。当某台笔记本插拔外接显示器时，其**后台引擎**递增 `display_rev` 并广播，其余设备更新自己内存中该拼图块的轮廓并重算**共享边**。
   - **在线状态与连通性**：< 10 台设备构成全互联直连网，总连接数至多 $\binom{9}{2} = 36$ 条，每台**设备**最多只需维护 **8 条长连接**（内存与心跳开销极低）。在线状态不经过中心或二次转发，直接以“本机与该**设备**的 mTLS 实时连接是否存活（1s 心跳 / 3s 超时 + 写错即断）”为准。若出现极罕见的非对称连通（A 连得上 B、B 连得上 C、A 连不上 C），仅在线直连的邻居才激活**共享边**，避免把鼠标推向不可达设备。

2. **多写者慢变持久化状态（全量快照 + Lamport 逻辑时钟）**
   - 涵盖：**全局排布**（每台设备**本机屏组**在二维全局平面上的锚点坐标 `(x, y)`）以及**信任设备群**成员增删/撤销记录（带墓碑标记 `revoked: bool`，防止离线设备上线后把已移除的设备重新带回群里）。
   - **版本号比较规则（全序，无时钟同步依赖）**：
     - 快照头包含 `rev: u64`（Lamport 逻辑时钟，不是墙上时钟，不怕两台电脑系统时间差几小时！）和 `author_id: DeviceId`（设备证书 SHA-256 指纹，全群唯一）。
     - 任一设备在本地修改排布时，令 `new_rev = local_snapshot.rev + 1`、`author_id = self.device_id`。
     - 收到对端快照 `(remote_rev, remote_author)` 时，按字典序比较二元组 `(rev, author_id)`：
       - 若 `(remote_rev, remote_author) > (local_rev, local_author)`：校验几何合法性后原子替换本地快照并落盘，同时向其他已连设备转发一次（因全互联且带版本号去重，不会风暴）；
       - 若相等：忽略；
       - 若小于：向对端回推本地更高版本的快照（反熵修复）。
   - **防双连竞态（全互联建连规范）**：两台对等设备同时上线时，若 A 连 B 的同时 B 也连 A，会产生两条重复连接。工程上的标准解法是**确定性发起方规则**：比较双方 `DeviceId` 字典序，约定 `self.device_id < peer.device_id` 的一方主动发起 TCP 连接，另一方只被动接受（或若双连同时到达，保留发起方 `DeviceId` 较小那条，优雅关闭另一条）。这同时彻底替代了 EdgeKVM 现有依赖 CLI 参数 `listen/connect` 决定的临时 `priority: bool`！

---

## 四、领域三：并发控制与“鼠标所在屏 ≠ 焦点屏幕”的输入路由模型

### 4.1 标杆项目为什么都没解决 EdgeKVM 的焦点模型？

查看三者一手源码可见，它们**全部采用“鼠标走到哪、键盘就打到哪”的单目标模型**：
- **`Deskflow`**：[`Server.cpp`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/server/Server.cpp#L491-L497) 跨屏时切换唯一指针 `m_active = dst`，[`Server::onKeyDown`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/server/Server.cpp#L1541-L1548) 直接把按键发往 `m_active`。
- **`MouseWithoutBorders`**：[`InputHook.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Class/InputHook.cs#L256-L368) 虽然安装了独立的 `WH_MOUSE_LL` 和 `WH_KEYBOARD_LL` 两个低级钩子，但两者都用同一个全局变量 `Common.DesMachineID == Common.MachineID` 判断是否吞掉本地事件，因此鼠标和键盘强绑定。
- **`lan-mouse`**：[`src/capture.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/capture.rs#L380-L397) 只有单一的 `active_client: Option<CaptureHandle>`，跨边后所有捕获到的键鼠事件一起发往 `active_client`。

而 EdgeKVM 的核心产品差异化正是：**默认采用“点击切换焦点屏幕（Click-to-Focus）”**——鼠标从设备 A 滑过**共享边**进入设备 B（**鼠标所在屏** = B），只要用户还没在 B 上点击鼠标，**焦点屏幕**仍然停留在设备 A，此时敲击设备 A 的物理键盘必须继续打字到设备 A 的当前窗口里！

### 4.2 揭示现有代码硬伤与“双通道独立抓取”路由模型

检查 EdgeKVM 现有代码可以发现两个必须重构的耦合点：
1. **平台抓取层耦合**：[`crates/kvm-platform/src/lib.rs`](../../crates/kvm-platform/src/lib.rs#L41-L42) 定义的 `fn set_grab(&mut self, grab: bool)` 只有单个布尔值；[`crates/kvm-platform/src/linux.rs`](../../crates/kvm-platform/src/linux.rs#L273-L382) 收到 `GrabCmd::Grab` 后会对所有发现的物理键盘和物理鼠标**一并执行 `EVIOCGRAB`**。一旦鼠标跨过**共享边**开启抓取，本地键盘会被瞬间吞掉，无法继续在设备 A 打字。
2. **状态机单态耦合**：[`crates/kvm-daemon/src/session.rs`](../../crates/kvm-daemon/src/session.rs#L25-L30) 的 `State { Idle, Capturing, Emulating }` 假定“要么整个本地键鼠都归本机，要么整个本地键鼠都发往唯一对端”。

#### 推荐的正交状态与路由模型

将本机捕获路由拆为**两套正交目标 + 独立抓取掩码**：

```rust
// 逻辑示意（对应未来状态机与平台抽象边界）
pub struct GrabMask {
    pub mouse: bool,    // true = 独占/吞掉本机物理鼠标，发往 pointer_target
    pub keyboard: bool, // true = 独占/吞掉本机物理键盘，发往 focus_target
}

// 发出方向（本机物理输入路由到哪台设备）
pub struct LocalRouting {
    pub pointer_target: Target, // Local | Remote(DeviceId)  —— 鼠标所在屏归属设备
    pub focus_target: Target,   // Local | Remote(DeviceId)  —— 焦点屏幕归属设备
    pub focus_locked: bool,     // 焦点锁定开关：为 true 时屏蔽共享边穿越
}
```

结合**默认点击切焦点**、**跟随鼠标**、**快捷键直切**三种模式，完整状态转换如下：

| 场景 / 用户动作 | `pointer_target`（鼠标所在屏） | `focus_target`（焦点屏幕） | 设备 A 的 `GrabMask` | 实际效果 |
| :--- | :--- | :--- | :--- | :--- |
| **初始态** | `Local(A)` | `Local(A)` | `mouse: false, keyboard: false` | A 正常使用本地键鼠 |
| **点击切焦点模式**：A 的鼠标滑过**共享边**进入 B | `Remote(B)` | **`Local(A)`（保持不变！）** | **`mouse: true, keyboard: false`** | A 的物理鼠标移动/滚轮发往 B（B 上光标跟随移动、可滚动 B 窗口）；A 的物理键盘**完全不被抓取**，继续零延迟输入到 A！ |
| **紧接上步**：用户在 B 上按下鼠标按键（如左键/右键点击） | `Remote(B)` | **`Remote(B)`** | **`mouse: true, keyboard: true`** | 先放行点击事件到 B，同时触发 `FocusAcquire(B)`；等 A 本地按键松开（或通过 `KeyGuard` 保护）后抓取键盘，后续打字发往 B。 |
| **紧接上步**：A 的鼠标滑回 A，但尚未在 A 点击 | `Local(A)` | **`Remote(B)`（保持不变！）** | **`mouse: false, keyboard: true`** | A 的鼠标恢复控制 A 的屏幕（可悬停/滚轮看文档）；A 的键盘仍被抓取并继续输入到 B！在 A 上点击任意位置后恢复 `focus_target = Local(A)`、`keyboard: false`。 |
| **跟随鼠标模式**：A 的鼠标滑过**共享边**进入 B | `Remote(B)` | `Remote(B)` | `mouse: true, keyboard: true` | 与传统 KVM 一致，鼠键同时切往 B。 |
| **快捷键直切到 C** | 可选保持不变或跳至 C 屏中心 | `Remote(C)` | `keyboard: true`（`mouse` 视配置） | 键盘立刻切往 C；开启**焦点锁定**后不再响应**共享边**穿越。 |

#### 必须正视的平台底层限制与真实组合坑点

在落地“独立抓取掩码”时，不同操作系统后端与输入组合存在 3 个真实的工程坑点，必须提前写进架构边界：

1. **复合键鼠设备（USB 无线二合一接收器，如 Logitech Unifying / 2.4G 键鼠套装）**：
   - 在 Linux `evdev` 下，有些 2.4G 接收器把键盘和鼠标暴露在**同一个** `/dev/input/eventX` 设备文件上（`is_keyboard == true && is_mouse == true`，见 [`linux.rs`](../../crates/kvm-platform/src/linux.rs#L115-L120)）。对这种设备文件执行 `EVIOCGRAB` 会同时吞掉键和鼠！
   - **兜底方式**：当 `mouse != keyboard` 且命中复合设备文件时，仍然对该文件执行 `EVIOCGRAB`，但在**后台引擎**内部按事件类型分流——需要发往远端的事件走网络，需要留在本地的事件立即通过本机 `uinput` 虚拟键盘/虚拟鼠标**回注本地**（注意我们的虚拟设备已带 `"EdgeKVM "` 前缀，不会产生自捕获回环）。
2. **Wayland `xdg-desktop-portal` InputCapture 的平台约束**：
   - Windows 的 `WH_MOUSE_LL` / `WH_KEYBOARD_LL` 与 Linux `evdev` 都可以按需只拦鼠标、不拦键盘；
   - 但 Wayland 桌面合成器提供的 `xdg-desktop-portal` InputCapture 会话在触边激活后，默认把**整个键鼠输入流**一并交给 EIS（`libei`），不允许只向合成器申请“仅捕获鼠标、键盘仍留在本地焦点窗口”。
   - **兜底方式**：若在 Wayland Portal 模式下出现 `pointer_target = Remote(B)` 而 `focus_target = Local(A)`，要么通过本地 `libei` / `RemoteDesktop` 虚拟键盘将键盘事件回注回本机（需实测焦点窗口与快捷键是否受影响），要么在 Portal 权限受限环境下向用户明确提示此平台限制，或在具备 `evdev` 权限时走无损独立抓取。这点需要在后续 OS 底层原型验证中重点实测。
3. **跨端修饰键组合（如 `Ctrl + 滚轮缩放`、`Shift + 左键多选`）的真实坑点**：
   - 设想场景：`pointer_target = Remote(B)`、`focus_target = Local(A)`。用户在 A 的物理键盘按住 `Ctrl`，同时滚动鼠标滚轮，期望缩放 B 上的浏览器页面（或者按住 `Shift` 点击 B 上的列表项）。
   - 如果完全不把 `Ctrl` 状态同步给 B，B 收到的是普通滚轮，缩放失效；如果盲目把 A 的键盘事件也转发给 B，就会违背“焦点还在 A”的原则（甚至导致 A 的焦点窗口和 B 同时收到快捷键）。
   - **推荐处理原则（清晰无歧义）**：
     - 在**未点击切换焦点前**（`pointer_target != focus_target`），**绝不转发任何键盘事件**（保持概念纯粹：键盘只认**焦点屏幕**，就像桌面系统里鼠标悬停在非焦点窗口上滚轮可以滚动，但敲键盘仍打在焦点窗口一样）；
     - 当用户在 B 上点击鼠标并触发**焦点屏幕**切往 B 时，为了防止用户“正按住 Shift/Ctrl 点击”导致按键卡死或状态错乱：本地已按住的键**不偷渡**到新焦点（维持 EdgeKVM 现有 [`session.rs`](../../crates/kvm-daemon/src/session.rs#L142-L145) 的 `sent.track()` 纪律——只转发切换完成后新按下的键，避免切换前按住的键在新设备上找不到配对的按下/抬起），同时通过 `Pending` 机制在本地键状态清晰时完成键盘抓取切换，杜绝本机卡键。

---

### 4.3 多台设备并发操作时的抢占仲裁与防环路机制

现有 EdgeKVM 的 [`session.rs`](../../crates/kvm-daemon/src/session.rs#L61-L62) 用 `priority: bool` 解决两台设备同时按热键的冲突，但在 N 台（< 10 台）对等**设备**的**信任设备群**中，存在三类新并发场景：

1. **互不干扰的并行操作**：设备 A 控制自己，设备 C 控制设备 D——两者完全独立，不需要全群全局锁，各控制各自的通道即可。
2. **两台设备同时争夺同一台目标设备 B**（例如 A 正在控制 B，C 的鼠标又滑进了 B）：
   - **单点权威裁决（被控端拥有本机注入的最终解释权）**：不需要分布式共识，**目标设备 B 自己就是本机虚拟鼠标与虚拟键盘的唯一裁决者**！
   - B 为“指针注入”和“键盘注入”分别维护独立租约：
     - `incoming_pointer_lease: Option<(DeviceId, u32 /* serial */)>`
     - `incoming_keyboard_lease: Option<(DeviceId, u32 /* serial */)>`
   - **抢占策略（Last-Active-Wins，最后活跃者优先）**：
     - 当 C 发来 `PointerEnter(serial)`（或 B 本机用户动了自己的物理鼠标/敲了键盘）时，B 立即批准新的活跃控制方（或回收给本机）：
       1. 先用 B 针对 A 维护的独立 `KeyGuard` 释放 A 注入到 B 的全部已按下鼠标按钮/按键；
       2. 向 A 发送 `ControlRevoked { channel: Pointer/Keyboard, serial, reason: Preempted }`；
       3. 更新租约归属为 C 并回复 `Ack`。
     - A 收到 `ControlRevoked` 后，释放自己对 B 的转发状态和对应抓取掩码，把鼠标安全退回本机（不留卡键、不锁死）。
3. **成环并发抢占（A 控 B 的同一毫秒 B 也企图控 A，或 A→B→C→A）**：
   - **双端对冲（A ↔ B 同时发起 `Enter`）**：用**确定性设备身份平局决胜（`DeviceId` 字典序）**替代原来的 `priority: bool`。若本机正处于 `Outgoing`（或 `PendingEnter`）且收到同一对端的 `Enter`：`self.device_id > peer.device_id` 的一方保留发出控制权并拒绝对方，`self.device_id < peer.device_id` 的一方主动退让、释放抓取并转为接收注入。
   - **防多跳中继环路（借鉴 MouseWithoutBorders 的 `NextMachine` 移交）**：
     - 假设**全局排布**为 `[A] - [B] - [C]`，用户坐在 A 前面，把鼠标从 A 滑进 B，再继续向右滑过 B-C **共享边**进入 C。
     - **严禁 A → B → C 二次转发**（会叠加双倍网络延迟、丢包放大，且极易在环状排布中引发 A→B→C→A 死循环）。
     - 正确做法（与 MWB [`Receiver.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Core/Receiver.cs#L157-L169) 同理）：当 B 正在接收来自 A 的远端指针，检测到光标触碰到 B-C 的**共享边**时，B 向 A 返回一条 `Handoff { target: C, entry_edge, norm_pos }`，同时 B 释放 A 的指针租约；A 收到后直接向 C 发起 `PointerEnter`，所有输入始终保持 **1 跳直连**（A → C）！

---

### 4.4 断线、超时与防卡键的五条核心安全不变量

EdgeKVM 现有的单对单状态机已经打下了非常扎实的安全基础（[`session.rs`](../../crates/kvm-daemon/src/session.rs) 与 [`guard.rs`](../../crates/kvm-daemon/src/guard.rs) 的 300 轮随机序列不变量测试）。扩展到多设备对等群和键鼠双通道后，必须守住以下五条不变量：

1. **按 `(DeviceId, Channel)` 隔离 `KeyGuard`**：
   - 被控端必须按“来源设备”独立记录注入的按键与鼠标按钮；任一远端设备断线、心跳超时或被抢占时，只精确释放该来源设备遗留的按键，不误伤本机或其他独立通道。
   - 借鉴 `lan-mouse`（[`src/emulation.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/emulation.rs#L210-L219) 1 秒无包自动放键）和 EdgeKVM 现有设计（[`session.rs`](../../crates/kvm-daemon/src/session.rs#L22-L23) 1s Ping / 3s 超时）：只要处于接收注入状态且超过 **3 秒**未收到对端任何帧（心跳或输入），立即触发 `on_peer_disconnect(peer)` 释放全部注入键并归还空闲态。
2. **发送队列背压即断连，绝不阻塞主循环**：
   - 保留现有 [`connection.rs`](../../crates/kvm-transport/src/connection.rs#L22) 和 [`runtime.rs`](../../crates/kvm-daemon/src/runtime.rs#L129-L136) 的设计：对某台设备的实时连接 `try_send` 满队（说明链路已卡死）时，**只断开该设备连接**并立刻将其从 `pointer_target`/`focus_target` 退回 `Local`，绝不 `await` 阻塞主循环，也不拖累**信任设备群**里的其他在线设备。
3. **本机“松键后再抓/放”规则独立作用于键盘与鼠标**：
   - 现有 `Pending::GrabAndEnter` / `Pending::Ungrab` 等待 `held.is_empty()` 防止热键修饰键卡死本机（[`session.rs`](../../crates/kvm-daemon/src/session.rs#L32-L41)）；拆分通道后，`held_keys` 与 `held_buttons` 分开计数——鼠标跨边只需等鼠标按钮（或支持带拖拽跨屏时显式处理，不因键盘正在打字而阻塞鼠标跨屏！），键盘焦点切换只看 `held_keys`。
4. **控制方单边断线立刻回收本地抓取**：
   - 无论因对端崩溃、网线拔出、Wi-Fi 闪断还是心跳超时导致 `pointer_target` 或 `focus_target` 对应连接断开，该通道立刻回退为 `Local` 并更新 `GrabMask`，确保用户永远不会被“锁死在空屏幕里”。
5. **底层硬件级逃生热键不可绕过**：
   - 保留现有 [`linux.rs`](../../crates/kvm-platform/src/linux.rs#L31-L33) 在设备读取最底层硬编码的 `LeftCtrl + LeftAlt + Backspace` 强制 `ungrab`（Windows 侧在底层 Hook 线程同样实现硬编码逃生热键），即使上层事件循环或网络死锁也能秒级脱困。

---

## 五、对 EdgeKVM 后续架构决策的直接输入

结合本仓库现有 crate 结构，本次调研直接导出以下 4 项待固化到 ADR 或重构规格里的具体改动边界：

1. **`kvm-proto` 演进**：取消 `MAX_PAYLOAD = 64` 与 `Frame: Copy` 限制，明确区分「实时控制/输入帧」与「大块数据分片流」，新增设备身份/能力协商、`DisplayGroupUpdate`、`LayoutSnapshot { rev, author_id, ... }`、`PointerEnter/Leave/Handoff`、`FocusAcquire/Release/ControlRevoked`、`ClipboardOffer/Fetch` 帧，并对未知帧与大包总大小施加流式硬上限（默认 4 MiB）。
2. **`kvm-transport` 演进**：保留 `rustls` TLS 1.3 mTLS + `PinnedVerifier`，新增“实时连接 / 剪贴板按需连接”双通道抽象，引入 `DeviceId` 字典序确定性建连规则消除双连竞态；保留 `quinn` QUIC 后端的 trait 扩展位以便后续做 Wi-Fi 尾延迟实测。
3. **`kvm-platform` 演进**：将 `InputCapture::set_grab(&mut self, grab: bool)` 演进为 `set_grab(&mut self, mask: GrabMask)`，支持指针与键盘独立抓取（并在 Linux 复合键鼠设备与 Wayland Portal 场景下明确回注/降级策略）。
4. **`kvm-daemon` 状态机演进**：将当前单对单 `Session` 重构为多设备 sans-IO 核心协调器（`PeerGroupEngine`）：管理 N 个对等连接状态、`(rev, author_id)` **全局排布**快照、各设备**本机屏组**与**共享边**几何路由、正交的 `pointer_target` / `focus_target` 路由表，以及按来源隔离的 `KeyGuard` 与单点租约仲裁。

---

## 六、一手参考来源

- **`feschber/lan-mouse`**（commit `deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8`）：
  - [`Cargo.toml`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/Cargo.toml)（`webrtc-dtls` 依赖与工作区模块划分）
  - [`lan-mouse-proto/src/lib.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/lan-mouse-proto/src/lib.rs)（`MAX_EVENT_SIZE = 21`、`ProtoEvent`、`Hello` 兼容说明）
  - [`src/connect.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/connect.rs#L225-L299)（DTLS 建连、500ms×4 Ping-Pong 保活）
  - [`src/listen.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/listen.rs#L173-L220)（DTLS 指纹校验与数据报未知帧跳过）
  - [`src/capture.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/capture.rs#L348-L440)（`WaitingForAck` 重发 `Enter`、释放前合成抬起事件）
  - [`src/emulation.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/emulation.rs#L209-L220)（被控端 1s 超时自动清理防卡键）
  - [`src/config.rs`](https://github.com/feschber/lan-mouse/blob/deac5400c4e8a0a28f8b917b7bcbd9cc9cdd35d8/src/config.rs#L63-L84)（纯本地 `config.toml` 设备位置配置）
- **`deskflow/deskflow`**（commit `df2e604e7853a2d43d125d0e0d0216435cbb54a2`）：
  - [`src/lib/net/TCPSocket.cpp`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/net/TCPSocket.cpp#L283-L289)（`TCP_NODELAY` 与 `SO_KEEPALIVE`）
  - [`src/lib/deskflow/ProtocolTypes.h`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/deskflow/ProtocolTypes.h#L58-L120)（KeepAlive 3s×3、4 MiB 单帧上限）
  - [`src/lib/deskflow/StreamChunker.cpp`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/deskflow/StreamChunker.cpp#L14-L53)（实际 512 KiB 剪贴板分块实现）
  - [`src/lib/deskflow/ClipboardChunk.cpp`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/deskflow/ClipboardChunk.cpp#L24-L172)（`DataStart/DataChunk/DataEnd` 与流式 `maxDataSize` 溢出防护）
  - [`src/lib/server/Server.cpp`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/server/Server.cpp#L459-L515) & [`L1541-L1562`](https://github.com/deskflow/deskflow/blob/df2e604e7853a2d43d125d0e0d0216435cbb54a2/src/lib/server/Server.cpp#L1541-L1562)（中心 `m_active` 单目标鼠键绑定与切屏推送剪贴板）
- **微软 PowerToys `MouseWithoutBorders`**（commit `8ac4e2e26e69ec940de36caa102810d37c15ef52`）：
  - [`App/Class/SocketStuff.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Class/SocketStuff.cs#L498-L499) & [`L1399-L1403`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Class/SocketStuff.cs#L1399-L1403)（双端口消息/剪贴板分离、`NoDelay = true`、500ms 发送超时）
  - [`App/Core/Package.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Core/Package.cs#L15-L22) & [`App/Core/DATA.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Core/DATA.cs#L24-L74)（32/64B 定长包结构）
  - [`App/Core/Receiver.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Core/Receiver.cs#L146-L202) & [`L272-L290`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Core/Receiver.cs#L272-L290)（`NextMachine` 一跳移交、剪贴板元信息通知与切入拉取）
  - [`App/Core/MachineStuff.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Core/MachineStuff.cs#L980-L1008) & [`App/Class/MachinePool.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Class/MachinePool.cs#L19-L127)（4 格矩阵无版本广播、在线时间戳与写错立即断线）
  - [`App/Class/InputHook.cs`](https://github.com/microsoft/PowerToys/blob/8ac4e2e26e69ec940de36caa102810d37c15ef52/src/modules/MouseWithoutBorders/App/Class/InputHook.cs#L256-L369)（独立 `WH_MOUSE_LL`/`WH_KEYBOARD_LL` 钩子但共享单一 `DesMachineID`）
- **IETF & Rust QUIC 规范**：
  - [RFC 9221: An Unreliable Datagram Extension to QUIC](https://datatracker.ietf.org/doc/html/rfc9221)
  - [`quinn::Connection` API 文档（`send_datagram` / `send_datagram_wait` / `max_datagram_size`）](https://docs.rs/quinn/latest/quinn/struct.Connection.html)
- **EdgeKVM 仓库现状（commit `b5c0e7a`）**：
  - [`crates/kvm-proto/src/lib.rs`](../../crates/kvm-proto/src/lib.rs)
  - [`crates/kvm-transport/src/tcp.rs`](../../crates/kvm-transport/src/tcp.rs)、[`connection.rs`](../../crates/kvm-transport/src/connection.rs)、[`tls.rs`](../../crates/kvm-transport/src/tls.rs)
  - [`crates/kvm-daemon/src/session.rs`](../../crates/kvm-daemon/src/session.rs)、[`runtime.rs`](../../crates/kvm-daemon/src/runtime.rs)、[`guard.rs`](../../crates/kvm-daemon/src/guard.rs)
  - [`crates/kvm-platform/src/lib.rs`](../../crates/kvm-platform/src/lib.rs)、[`linux.rs`](../../crates/kvm-platform/src/linux.rs)
