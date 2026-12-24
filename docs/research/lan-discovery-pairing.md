# 局域网自动发现与配对码机制调研（RustDesk / lan-mouse / Deskflow）

> 对应工单：[#2 调研：RustDesk 与同类开源工具的局域网发现和配对码机制](https://github.com/Huy4z/edgekvm/issues/2)
> 适用范围：同一局域网内、少于 10 台**设备**、完全去中心化（无中心服务器）、跨 Windows 10/11 与现代 Linux 的**信任设备群**搭建场景。

---

## 结论先行（TL;DR）

| 维度 | 推荐给 EdgeKVM 的落地路线 | 核心依据 |
| :--- | :--- | :--- |
| **局域网发现** | **逐网卡 UDP 广播 `ping/pong`（主）+ 手动输入 IP/主机名（兜底）** | 借鉴 RustDesk [`src/lan.rs`](https://github.com/rustdesk/rustdesk/blob/master/src/lan.rs)：逐张 IPv4 网卡独立绑定 socket 广播，规避 Windows/Linux 多网卡路由选错与 mDNS 抢占 UDP 5353 端口的坑；手动输入时复用系统 `lookup_host`（借鉴 lan-mouse [`src/dns.rs`](https://github.com/feschber/lan-mouse/blob/main/src/dns.rs)）即可白嫖系统 `.local` 解析。 |
| **6 位配对码** | **基于 TLS 1.3 `export_keying_material` 的双向 6 位数字核对码（SAS）** | 直接复用 EdgeKVM 现有的自签名证书 + TLS 1.3 双向认证（[`crates/kvm-transport/src/tls.rs`](../../crates/kvm-transport/src/tls.rs)），从单次配对握手的 `exporter_master_secret`（RFC 8446 §7.5 / RFC 9266）派生 6 位**配对码**，彻底杜绝离线碰撞与局域网中间人（MITM）攻击，单次交互碰撞概率为 $10^{-6}$。 |
| **信任持久化** | **以证书 SHA-256 哈希为设备唯一主键，IP/端口仅作可刷新缓存** | 借鉴 Deskflow 与 lan-mouse 的证书哈希白名单思想，但**双向**强制校验（补齐 lan-mouse 单向校验漏洞、规避 RustDesk 局域网直连明文坑），并在 DHCP 更换 IP 时通过广播按证书标识自动寻回重连。 |

---

## 一、三款同类开源工具的一手源码拆解

### 1. RustDesk（`rustdesk/rustdesk`）

RustDesk 是远程桌面工具，面向公网穿透与企业运维，但其局域网发现模块非常轻量且久经真机考验。

#### 1.1 局域网发现：纯 UDP 广播（非 mDNS）

- **协议与端口**：监听 `0.0.0.0:21119`（`RENDEZVOUS_PORT + 3`，其中 `RENDEZVOUS_PORT = 21116` 定义于 [`rustdesk/hbb_common/src/config.rs#L119-L120`](https://github.com/rustdesk/hbb_common/blob/master/src/config.rs#L119-L120)，端口计算见 [`src/lan.rs#L141-L144`](https://github.com/rustdesk/rustdesk/blob/master/src/lan.rs#L141-L144)），向 `255.255.255.255:21119` 发送 Protobuf 封装的 `PeerDiscovery { cmd: "ping" }`，收到后单播回复 `cmd: "pong"`（含设备 ID、主机名、MAC、平台、用户名）([`src/lan.rs#L27-L74`](https://github.com/rustdesk/rustdesk/blob/master/src/lan.rs#L27-L74))。
- **多网卡广播技巧**：[`create_broadcast_sockets()`](https://github.com/rustdesk/rustdesk/blob/master/src/lan.rs#L198-L226) 用 `default_net::get_interfaces()` 枚举本机所有 IPv4 网卡，**为每张网卡的本地 IPv4 地址单独绑定一个开启 `SO_BROADCAST` 的 UDP socket**，最后再追加一个 `0.0.0.0` 兜底，发送时遍历全部 socket 发出广播。这直接解决了 Windows/Linux 多网卡只走默认路由网卡的问题。
- **来源合法性过滤**：[`is_local_ping()`](https://github.com/rustdesk/rustdesk/blob/master/src/lan.rs#L77-L105) 仅响应来自私网段（RFC 1918）、链路本地（`169.254.0.0/16`）、回环、CGNAT（`100.64.0.0/10`）或与本机任一网卡同子网掩码的 IPv4 请求（后者专治使用公网 IP 段搭建内网的情况，见源码注释 `#4663`）。
- **防泛洪与畸形包保护**：[`src/lan/discovery.rs#L5-L92`](https://github.com/rustdesk/rustdesk/blob/master/src/lan/discovery.rs#L5-L92) 对单次扫描做了硬上限：扫描窗口 `SCAN_DURATION = 3s`、总收包预算 `MAX_DATAGRAMS`、单源 IP 上限 `MAX_PER_SOURCE = 16`、设备总数上限 `MAX_PEERS = 1024`、字段字节长度上限（如主机名 `<= 512B`），并且专门吞掉了 Windows UDP 超大包错误码 `WSAEMSGSIZE (10040)` 防止扫描线程崩掉。

#### 1.2 局域网直连、配对确认与隐藏坑点

- **局域网直连默认不加密（关键避坑点）**：RustDesk 的端到端加密依赖中心服务器（`hbbs`）用根私钥对目标设备的公钥签名（`signed_id_pk`）。当用户走局域网直接 IP 连接（端口 `RELAY_PORT + 1 = 21118`）时，[`src/client.rs#L440-L467`](https://github.com/rustdesk/rustdesk/blob/master/src/client.rs#L440-L467) 直接返回无签名公钥的原始 TCP 流；随后在 [`src/client.rs#L1692-L1703`](https://github.com/rustdesk/rustdesk/blob/master/src/client.rs#L1692-L1703) 中，由于 `sign_pk` 为 `None`，代码直接跳过密钥协商以明文继续（`is_secured() == false`，界面显示红盾警告）。
- **审批与连接限流机制**：受控侧支持 `ApproveMode::Click`（弹窗手动点同意）、密码校验与混合模式（[`src/server/connection.rs#L3238-L3240`](https://github.com/rustdesk/rustdesk/blob/master/src/server/connection.rs#L3238-L3240)）；对尚未通过授权的挂起连接施加了非常干净的资源保护：`LOGIN_GRACE = 180s` 超时强制断开、全局未授权连接上限 `MAX_UNAUTHORIZED_CONNS = 64`、单 IP 配额限制（[`src/server/connection.rs#L87-L98`](https://github.com/rustdesk/rustdesk/blob/master/src/server/connection.rs#L87-L98)）。

#### 1.3 对 EdgeKVM 的取舍

- **值得直接借鉴**：逐网卡 UDP 广播架构、本地源 IP 过滤、Windows `WSAEMSGSIZE` 容错、扫描收包预算上限、未授权挂起连接的超时与并发上限。
- **坚决不要照搬**：9 位数字 ID、`hbbs/hbbr` 中心签名体系、固定/临时密码、2FA/TOTP、基于中心签发令牌的 `trusted_devices`（[`src/server/connection/trusted_devices.rs`](https://github.com/rustdesk/rustdesk/blob/master/src/server/connection/trusted_devices.rs)）以及直连退回明文的妥协。这些都是公网远程桌面所需的复杂度，在 <10 台设备的纯局域网场景里完全多余。

---

### 2. lan-mouse（`feschber/lan-mouse`）

`lan-mouse` 是 Rust 编写的轻量级局域网软件 KVM，与 EdgeKVM 定位最接近。

#### 2.1 发现方式：无自动发现，依赖系统域名解析

- `lan-mouse` **没有**内置 UDP 广播或 mDNS 服务广播，用户必须手动添加目标**设备**的 IP 或主机名（[`README.md#L328`](https://github.com/feschber/lan-mouse/blob/main/README.md#L328)）。
- 值得借鉴的一点是 [`src/dns.rs#L190-L203`](https://github.com/feschber/lan-mouse/blob/main/src/dns.rs#L190-L203)：它刻意弃用了纯 DNS 库（如 `hickory`），改用操作系统的 `tokio::net::lookup_host`（底层走 Unix `getaddrinfo` / Windows `GetAddrInfoEx`），从而免费复用 Linux `/etc/nsswitch.conf`（Avahi mDNS）与 Windows/macOS 系统 `.local` 解析。

#### 2.2 身份认证与证书固定（DTLS）

- **本机身份**：[`src/crypto.rs#L53-L68`](https://github.com/feschber/lan-mouse/blob/main/src/crypto.rs#L53-L68) 首次启动自动生成自签名证书并存为 `lan-mouse.pem`（Unix 下设权限 `0o400`，源码第 65 行留有 `/* FIXME windows permissions */` 注释，说明 Windows 文件权限保护很容易被忽略）。
- **接收端授权流程**：监听侧 [`src/listen.rs#L282-L324`](https://github.com/feschber/lan-mouse/blob/main/src/listen.rs#L282-L324) 使用 `webrtc-dtls` 强制要求对端出示证书（`RequireAnyClientCert`），计算叶子证书 DER 的 SHA-256 哈希并与内存中的 `authorized_keys`（持久化在 `config.toml` 的 `authorized_fingerprints` 表中，见 [`src/config.rs#L71`](https://github.com/feschber/lan-mouse/blob/main/src/config.rs#L71)）比对。
- **未信任弹窗**：若不在白名单内，握手拒绝并通过 `ListenEvent::Rejected { fingerprint }`（节流每 2 秒触发一次，见 [`src/emulation.rs#L186-L190`](https://github.com/feschber/lan-mouse/blob/main/src/emulation.rs#L186-L190)）上报给界面，弹出授权框让用户人工核对一长串 64 位十六进制 SHA-256 字符串后点击批准。
- **严重安全缺口（单向校验）**：发起连接的一侧 [`src/connect.rs#L555-L561`](https://github.com/feschber/lan-mouse/blob/main/src/connect.rs#L555-L561) 配置了 **`insecure_skip_verify: true`**，完全不验证接收侧的证书哈希！这意味着在局域网内如果有恶意**设备**冒充接收侧 IP（如 ARP 欺骗或 DHCP 复用旧 IP），发起侧会把键盘敲击（包括密码）毫无察觉地发给冒充者。EdgeKVM 当前的双向 `PinnedVerifier` 已避免此问题，配对流程也必须保持**双向**核验。
- **防火墙打包细节**：仓库附带了 Linux `firewalld` 服务定义文件 [`firewall/lan-mouse.xml`](https://github.com/feschber/lan-mouse/blob/main/firewall/lan-mouse.xml)，提醒我们 Linux 发行版防火墙放行需要文档/配置支持。

---

### 3. Deskflow（`deskflow/deskflow`）

Deskflow 是老牌开源软件 KVM（Synergy/Barrier 社区继任者），在证书固定与用户核验体验上有很成熟的实践。

#### 3.1 发现方式：无内置自动发现

- Deskflow 核心库同样**没有**实现 mDNS/Bonjour 或 UDP 广播自动发现，用户需手动输入 IP 或主机名连接。

#### 3.2 双向证书固定与人工核对（TLS over TCP）

- **本机身份**：[`src/lib/net/SecureUtils.cpp#L66-L115`](https://github.com/deskflow/deskflow/blob/master/src/lib/net/SecureUtils.cpp#L66-L115) 用 OpenSSL 生成自签名 RSA 证书（注意其硬编码了 `expirationDays = 365`，满一年过期会引发全体重配对烦恼——EdgeKVM 应设足够长的有效期，或参考 `rcgen` 默认长有效期，避免无意义过期）。
- **三级安全模式与双向校验**：[`src/lib/net/SecurityLevel.h`](https://github.com/deskflow/deskflow/blob/master/src/lib/net/SecurityLevel.h) 定义了 `PlainText`、`Encrypted`、`PeerAuth` 三档。在 `PeerAuth` 模式下，[`src/lib/net/SecureSocket.cpp#L363-L368`](https://github.com/deskflow/deskflow/blob/master/src/lib/net/SecureSocket.cpp#L363-L368) 跳过 CA 链校验但强制双向出示证书（`SSL_VERIFY_PEER | SSL_VERIFY_FAIL_IF_NO_PEER_CERT`），握手完成后在 [`verifyCertFingerprint()`](https://github.com/deskflow/deskflow/blob/master/src/lib/net/SecureSocket.cpp#L618-L654) 比对对端证书 SHA-256 是否存在于本地纯文本白名单文件（`tls/trusted-servers` 与 `tls/trusted-clients`，每行格式为 `v2:sha256:<hex>`，见 [`src/lib/net/Fingerprint.cpp#L24-L32`](https://github.com/deskflow/deskflow/blob/master/src/lib/net/Fingerprint.cpp#L24-L32) 与 [`src/lib/common/Settings.cpp#L461-L469`](https://github.com/deskflow/deskflow/blob/master/src/lib/common/Settings.cpp#L461-L469)）。
- **人工核对 UX（TOFU）**：首次连接因不在白名单而断开，同时通过 IPC 把对端哈希发给界面弹出 [`FingerprintDialog`](https://github.com/deskflow/deskflow/blob/master/src/lib/gui/dialogs/FingerprintDialog.cpp#L15-L120)。它把本机与对端两张图并排展示，默认采用 OpenSSH 同款的 **ASCII RandomArt（醉汉漫步图案）** 降低核对 64 位十六进制字符串的眼花程度，并允许一键切换回哈希文本，且**默认键盘焦点落在「No（拒绝）」按钮上**以防用户顺手按回车误授权。

---

### 4. 三款工具横向对比

| 特性 | RustDesk | lan-mouse | Deskflow | EdgeKVM 目标定位 |
| :--- | :--- | :--- | :--- | :--- |
| **局域网自动发现** | 逐网卡 UDP 广播 `ping/pong`（端口 21119） | 无（手动输入 + OS 解析） | 无（手动输入） | **逐网卡 UDP 广播 + 手动兜底** |
| **无中心服务器加密** | 局域网直连**明文无加密** | DTLS 加密 | TLS 加密 | **TLS 1.3 强制加密（已有基础）** |
| **对端身份校验** | 依赖中心服务器签名 | **仅单向**（发起方跳过校验） | 双向 SHA-256 白名单（`PeerAuth`） | **双向 SHA-256 白名单（已实现）** |
| **首次配对 UX** | 密码 / 弹窗点击同意 | 核对 64 位十六进制哈希 | 并排核对 ASCII RandomArt / 哈希 | **双端核对 6 位数字配对码** |
| **持久化模型** | ID + 密码/中心令牌 | `config.toml` 哈希表 | `trusted-clients/servers` 文本文件 | **对等 `trusted_peers` 表（各设备地位完全对等）** |

---

## 二、局域网发现方案对比：UDP 广播 vs mDNS

EdgeKVM 限定在**少于 10 台设备的同一局域网、跨 Windows 10/11 与 Linux、无中心服务器**，候选发现方案主要有两种：

### 方案 A：逐网卡自定义 UDP 广播（借鉴 RustDesk）

- **工作原理**：每台**设备**的**后台引擎**监听固定 UDP 端口（例如 `42421`），收到同局域网广播的轻量探测包（含协议版本、请求 ID）后，单播回复本机的 `device_id`（稳定随机 UUID）、设备显示名、操作系统、TCP 服务端口、以及证书 SHA-256 的短摘要（仅用于 UI 去重与快速匹配，**绝不**作为信任依据）。
- **优势**：
  1. **零端口冲突**：完全不碰 UDP 5353，不会与 Windows 内置 mDNS 服务或 Linux `avahi-daemon` / `systemd-resolved` 打架。
  2. **多网卡极可控**：按 RustDesk 的做法枚举物理/私网 IPv4 网卡逐一绑定发包，不会被 Docker/WSL2 虚拟网卡劫持默认路由。
  3. **按需安静**：平时不发广播噪音；仅在用户打开**控制界面**「添加设备」页、**后台引擎**刚启动、或某台已配对**设备**重连超时（疑似 DHCP 换 IP）时主动发 1~2 轮探测，3 秒收口。
  4. **实现极简、可单测**：只需标准库/Tokio UDP + 轻量的接口枚举库（如 `if-addrs`），纯协议编解码与防泛洪逻辑可脱离真机跑单元测试。
- **限制**：只在同一二层广播域（同一子网/VLAN）有效；若公司 Wi-Fi 开启了 AP 隔离（Client Isolation），广播包会被路由器丢弃（此时由「手动输入 IP:端口」兜底）。

### 方案 B：纯用户态 mDNS / DNS-SD（如 Rust `mdns-sd` crate，RFC 6762）

- **工作原理**：绑定 UDP 5353 加入组播组 `224.0.0.251` / `ff02::fb`，广播 `_edgekvm._tcp.local.` 服务记录。
- **实际工程代价**（参见 [`keepsimple1/mdns-sd` 文档与仓库](https://docs.rs/mdns-sd/latest/mdns_sd/)）：
  1. **5353 端口共存问题**：用户态直接绑 5353 依赖 `SO_REUSEADDR`/`SO_REUSEPORT`，在某些 Windows/Linux 配置下易与系统原生 mDNS 响应器冲突或出现单播回复被系统吃掉的问题。
  2. **多网卡与虚拟网卡噪音**：需要显式调用 `ServiceDaemon::disable_interface` 屏蔽 WSL/Docker/VPN 接口，否则容易把 `172.17.0.1` 或 `172.24.x.x` 广播出去，导致对端连错地址。
  3. **依赖与状态机重**：为了不到 10 台设备的局域网互认，引入完整 DNS 报文解析、TTL 缓存、冲突探测（Probing）状态机，收益与维护成本倒挂。

### 推荐选择

**采用「方案 A（逐网卡 UDP 广播）」作为自动发现主通道，配合「手动输入 IP/主机名（走 OS `tokio::net::lookup_host`）」作为兜底**。
这样既保留了开箱即用的局域网自动发现体验，又把网络依赖和跨平台故障面压到最低；如果未来确实有跨子网或外部工具集成需求，再把 mDNS 作为可选模块叠加即可。

---

## 三、在现有 mTLS 上实现 6 位「配对码」（防 MITM 且极简）

EdgeKVM 已经在 [`crates/kvm-transport/src/identity.rs`](../../crates/kvm-transport/src/identity.rs) 和 [`crates/kvm-transport/src/tls.rs`](../../crates/kvm-transport/src/tls.rs) 跑通了**自签名证书 + SHA-256 白名单 + TLS 1.3 双向签名校验**。现在要解决的是：**首次配对时，双方还没有对方的证书哈希，如何不用肉眼核对 64 位十六进制字符串，而是只核对 6 位数字配对码，同时严防局域网中间人攻击（MITM）？**

### 1. 为什么不能直接拿证书哈希截取 6 位数字？

如果把两台**设备**的静态证书哈希拼起来做 SHA-256 再取前 6 位数字，会存在**离线碰撞攻击**：
6 位十进制数字只有 $10^6 \approx 2^{19.93}$ 种可能。攻击者只要截获一次局域网广播或公开证书，在自己电脑上离线生成约 100 万张自签名临时证书（现代 CPU 仅需数秒），就能造出一张假证书，使其与目标**设备**组合后算出**一模一样的 6 位数字**，从而无感插入中间人。

### 2. 标准解法：基于 TLS 1.3 握手导出密钥材料（EKM）派生动态配对码

该机制结合了 **RFC 8446 §7.5（TLS 1.3 Exporters）**、**RFC 9266（`tls-exporter` 通道绑定）** 与 **RFC 6189（ZRTP SAS 短认证串） / Bluetooth Numeric Comparison** 的成熟密码学原理：

- **核心原理**：
  1. 在 `rustls 0.23` 中，TLS 1.3 握手完成后，双方都可以调用 [`ConnectionCommon::export_keying_material`](https://docs.rs/rustls/0.23/rustls/struct.ConnectionCommon.html#method.export_keying_material) 导出共享密钥材料：
     ```rust
     // 伪代码示意：绑定到本次 TLS 1.3 握手 + 双方完整证书哈希
     let mut context = [0u8; 64];
     let (lo, hi) = if local_fp.0 <= peer_fp.0 {
         (&local_fp.0, &peer_fp.0)
     } else {
         (&peer_fp.0, &local_fp.0)
     };
     context[..32].copy_from_slice(lo);
     context[32..].copy_from_slice(hi);

     let mut raw = [0u8; 8];
     tls_conn.export_keying_material(
         &mut raw,
         b"EXPORTER-edgekvm-pairing-v1",
         Some(&context),
     )?;
     let code = u64::from_be_bytes(raw) % 1_000_000;
     // 展示给用户：format!("{:03} {:03}", code / 1000, code % 1000)
     ```
  2. **为什么能防离线碰撞与主动 MITM**：
     - 根据 [RFC 8446 §7.1 & §7.5](https://www.rfc-editor.org/rfc/rfc8446#section-7.5)，`exporter_master_secret` 混入了**本次握手的临时 ECDHE 共享密钥**、**双方各自随机生成的 32 字节随机数**，以及**包含双方 `Certificate` 与 `CertificateVerify` 在内的完整握手记录哈希**。
     - 因为随机数每次握手都变，攻击者**完全无法离线预计算**。
     - 如果局域网内存在主动 MITM（攻击者在中间分别与设备 A、设备 B 各建一条 TLS 1.3 隧道），两条隧道的 `exporter_master_secret` 相互独立，设备 A 和设备 B 算出的 6 位**配对码**完全无关——两者凑巧一致的概率仅为 **$1/1{,}000{,}000$（99.9999% 概率暴露）**，与蓝牙安全简单配对（Numeric Comparison，见 [NIST SP 800-121](https://csrc.nist.gov/pubs/sp/800/121/r2/upd1/final)）及 [RFC 6189](https://www.rfc-editor.org/rfc/rfc6189) 的安全强度一致。
     - 用 `u64::from_be_bytes(raw) % 1_000_000` 取模的偏差小于 $10^{-13}$，完全均匀。

### 3. 完整配对交互流程（对等、极简、抗滥用）

```mermaid
sequenceDiagram
    participant A as 设备 A（发起方）
    participant B as 设备 B（被添加方）

    Note over A,B: 1. 用户在设备 A 的控制界面点击「添加设备」，设备 A 发 UDP 广播发现设备 B
    A->>B: 2. 建立临时配对 TLS 1.3 连接（ALPN = "edgekvm-pair/1"）
    Note over A,B: 双方都出示各自持久化自签名证书 + 校验 TLS 1.3 私钥签名<br/>但临时允许“未知证书”完成握手（不进入正常键鼠通道）
    Note over A,B: 3. 双方各自调用 export_keying_material 算出同一组 6 位配对码（如 482 917）
    Note over A: 控制界面展示：设备 B 名称 + 482 917<br/>按钮：确认一致 / 取消（默认焦点在取消）
    Note over B: 控制界面弹出提示：设备 A 请求配对 + 482 917<br/>按钮：确认一致 / 拒绝（默认焦点在拒绝）
    A->>B: 4. 用户点击确认 → 发送 PairConfirm
    B->>A: 4. 用户点击确认 → 发送 PairConfirm
    Note over A,B: 5. 双方均收到对方 PairConfirm 后，原子写入本地 trusted_peers<br/>关闭配对通道，切换为严格白名单 mTLS 正式通道（ALPN = "edgekvm/1"）
```

### 4. 配对通道必须自带的 5 条工程护栏

如果不设护栏，开放一个「接受未知证书」的配对入口会成为弹窗骚扰或在线爆破（100 万次尝试）的靶子。结合 RustDesk 与 Deskflow 的经验，必须加上：

1. **协议层硬隔离（ALPN 区分）**：正式业务通道（`ALPN = "edgekvm/1"`）继续使用现有的严格 `PinnedVerifier`，绝不放行未信任**设备**；配对通道使用独立 `ALPN = "edgekvm-pair/1"`（且仅在用户显式点击「允许配对」窗口开启，或在受限流保护的配对端口/分支上只处理配对确认消息，绝对不会流入键鼠注入逻辑）。
2. **双端确认 + 默认拒绝**：只有**两端**都在各自**控制界面**（或 CLI）点击确认、并收到对方的 `PairConfirm` 后才落盘信任；弹窗默认焦点放在「拒绝/取消」（借鉴 Deskflow [`FingerprintDialog.cpp#L62`](https://github.com/deskflow/deskflow/blob/master/src/lib/gui/dialogs/FingerprintDialog.cpp#L62)），避免误触回车。
3. **短超时 + 严格限流（堵死在线爆破）**：单次配对会话有效期 **60 秒**；同时挂起的未授权配对连接上限设为极小值（如全局最多 4 个、单 IP 最多 1 个，借鉴 RustDesk [`src/server/connection.rs#L91-L98`](https://github.com/rustdesk/rustdesk/blob/master/src/server/connection.rs#L91-L98)）；连续失败或被拒绝 3 次后对该源 IP 冷却 60 秒。在线爆破 $10^6$ 次在限流下需要数年且每次都在屏幕弹窗，完全不可行。
4. **身份持久化格式与原子写入**：
   - 证书与私钥：`cert.pem` + `key.pem`（长期有效，如 10~20 年，避免 Deskflow 365 天过期坑；Linux 保持 `0700/0600`，Windows 需通过 ACL 限制仅当前用户可读，补齐 `lan-mouse` 的 `FIXME`）。
   - 信任表（`trusted_peers.toml` 或 `json`）：以**完整 32 字节证书 SHA-256 哈希**为主键，附带 `device_id`、`display_name`、`last_addrs`（最近可用 IP:端口列表）与 `paired_at`。写入采用「写同目录临时文件 → `sync_all` → 原子 `rename`」，防止断电写坏配置。
5. **与多设备群组同步的边界**：在 <10 台**设备**规模下，新**设备**只需与群内任意一台**设备**通过 6 位**配对码**完成配对；至于是否自动介绍给群内其余**设备**（信任传递），还是逐对配对，留待群组协议文档统一拍板（本机制对两种模式完全兼容）。

---

## 四、Windows 10/11 与 Linux 真实局域网坑点及对策

### 1. Windows Defender 防火墙与「专有/公用网络」切换

- **真实坑点**：
  - Windows 连接一个新 Wi-Fi 时，系统默认将其标记为 **Public（公用网络）**。根据 Microsoft 官方安全基线（[Windows Core Networking / Defender Firewall 文档](https://learn.microsoft.com/en-us/windows/security/operating-system-security/network-security/windows-firewall/)），Public 配置文件默认严格拦截未明确放行的入站 TCP/UDP 流量及 mDNS（UDP 5353）。
  - **后台引擎**首次监听端口时，Windows 会弹出「Windows 安全警报」让用户勾选「专用网络 / 公用网络」。如果用户没注意直接点取消，或者只勾选了专用网络，之后换连一次热点/办公室 Wi-Fi 就会静默收不到发现包也连不上，且调用侧看到的只是超时。
- **工程对策**：
  - 安装/首次启动引导明确提醒用户放行「专用网络」，并提供一键 PowerShell 规则命令（放行**后台引擎**可执行文件的入站 TCP 业务端口 + UDP 发现端口）。
  - 在**控制界面**提供「网络自检」提示：如果发出的 UDP 广播在 3 秒内连自己或任何相邻**设备**都没有有效反馈、或长期无入站连接，直接给出「检查 Windows 网络类型是否为专用网络 / 防火墙放行」与「手动输入 IP:端口」的引导。

### 2. Linux 防火墙与本地服务差异（UFW / firewalld / Avahi）

- **真实坑点**：
  - Ubuntu 桌面版默认关闭 `ufw`，但只要用户开过 `ufw enable`，或者使用 Fedora / openSUSE / Arch 搭配 `firewalld`，默认入站策略都会直接丢弃自定义的 UDP 广播端口和 TCP 端口（这也是 `lan-mouse` 专门维护 [`firewall/lan-mouse.xml`](https://github.com/feschber/lan-mouse/blob/main/firewall/lan-mouse.xml) 的原因）。
  - 若使用 mDNS（UDP 5353），Linux 上常驻的 `avahi-daemon` 或 `systemd-resolved` 与用户态程序存在端口共享与响应竞争；采用独立 UDP 广播端口则直接绕过该问题。
- **工程对策**：
  - 在文档与打包脚本中直接提供 `ufw allow <tcp_port>/tcp && ufw allow <udp_port>/udp` 以及对应的 `firewalld` XML 服务模板。

### 3. 多网卡（Multi-NIC）与开发机虚拟网卡泛滥

- **真实坑点**：
  - 开发者笔记本（尤其跑着 **Docker Desktop、WSL2 `vEthernet (WSL)`、Hyper-V、VMware/VirtualBox、Tailscale/Clash/WireGuard 虚拟网卡**）往往同时有 4~8 张处于 UP 状态的 IPv4 网卡。
  - **坑一（广播发错口）**：在 Windows 与 Linux 上，如果只创建一个绑定 `0.0.0.0` 的 UDP socket 往 `255.255.255.255` 发包，内核只会挑路由跃点数（Metric）最低的那一张网卡发出去——一旦 VPN 或虚拟交换机 metric 更低，真实 Wi-Fi/有线局域网一包都收不到。
  - **坑二（上报假 IP）**：如果直接把自己本机所有 IP 都塞进发现回复，对方可能会先去连 `172.17.0.1`（Docker 桥）或 `172.26.x.x`（WSL 虚拟网），平白卡住 5 秒握手超时。
- **工程对策**：
  1. **发送端逐网卡广播**（同 RustDesk [`src/lan.rs#L198-L258`](https://github.com/rustdesk/rustdesk/blob/master/src/lan.rs#L198-L258)）：枚举全部 `UP && !LOOPBACK` 的 IPv4 接口，过滤掉明显的虚拟网桥名（Linux 如 `docker*`、`br-*`、`veth*`、`virbr*`；Windows 如 `vEthernet (WSL*)`）或将其降为低优先级，对每张候选网卡分别绑定 `(iface_ip, 0)` 发送**子网定向广播（如 `192.168.1.255`）与 `255.255.255.255`**。
  2. **接收端直接信任 UDP 包源 IP**：收到对端 `pong` 回复时，优先记录 `recv_from()` 拿到的实际可达源地址 `addr.ip()`（加上报文里声明的 TCP 业务端口），而不是盲信对方自报的网卡列表——既然这个 `pong` 能从该 IP 回来，说明这条物理路径一定是通的！
  3. **多候选地址并发竞速建连**：当一台**设备**同时连着有线和 Wi-Fi（有多个候选 IP）时，可借鉴 `lan-mouse` [`connect_any()`](https://github.com/feschber/lan-mouse/blob/main/src/connect.rs#L572-L591) 的 Happy-Eyeballs 思路，对缓存的多个地址并发尝试 TCP+mTLS 连接，谁先握手成功就用谁，其余取消。

### 4. DHCP 租约变更导致局域网 IP 漂移

- **真实坑点**：
  - 笔记本合盖休眠、换连 5GHz/2.4GHz、或路由器重启后，DHCP 分配的 IP 经常变化。如果把 IP 当作设备身份标识，或只连配置里写死的旧 IP，就会频繁失联甚至连到拿了旧 IP 的陌生设备上。
- **工程对策**：
  1. **身份与地址解耦**：**信任设备群**配置以证书 SHA-256 哈希为唯一主键，`last_addrs` 只是可随时覆盖的缓存。即使旧 IP 被局域网内另一台设备占用，mTLS 的 `PinnedVerifier` 也会立刻拒绝（不会误发键鼠事件）。
  2. **无感寻回重连**：向缓存 `last_addrs` 建连失败（`ConnectionRefused` / `Timeout` / `Untrusted`）时，**后台引擎**自动发一次局域网 UDP 广播探测；收到带匹配证书短摘要（或 `device_id`）的 `pong` 后，立刻对新 `addr.ip():tcp_port` 发起严格 mTLS 连接——只有完整 32 字节证书哈希校验通过后，才刷新本地缓存的 `last_addrs`（防局域网伪造 `pong` 污染缓存）。

---

## 五、参考一手资料索引

1. **RustDesk 局域网发现与防泛洪实现**：
   - `rustdesk/rustdesk` [`src/lan.rs`](https://github.com/rustdesk/rustdesk/blob/master/src/lan.rs)（UDP 广播监听、`is_local_ping`、`create_broadcast_sockets` 逐网卡广播）
   - `rustdesk/rustdesk` [`src/lan/discovery.rs`](https://github.com/rustdesk/rustdesk/blob/master/src/lan/discovery.rs)（`SCAN_DURATION`、收包预算、字段长度上限、Windows `WSAEMSGSIZE` 处理）
   - `rustdesk/hbb_common` [`src/config.rs#L119-L120`](https://github.com/rustdesk/hbb_common/blob/master/src/config.rs#L119-L120)（`RENDEZVOUS_PORT = 21116`、`RELAY_PORT = 21117`）
2. **RustDesk 直连与审批/未授权限流**：
   - `rustdesk/rustdesk` [`src/client.rs#L440-L467`](https://github.com/rustdesk/rustdesk/blob/master/src/client.rs#L440-L467) & [`src/client.rs#L1692-L1703`](https://github.com/rustdesk/rustdesk/blob/master/src/client.rs#L1692-L1703)（Direct IP 走 `RELAY_PORT + 1` 且无 `sign_pk` 退回明文）
   - `rustdesk/rustdesk` [`src/server/connection.rs#L87-L98`](https://github.com/rustdesk/rustdesk/blob/master/src/server/connection.rs#L87-L98) & [`#L3238-L3240`](https://github.com/rustdesk/rustdesk/blob/master/src/server/connection.rs#L3238-L3240)（`LOGIN_GRACE`、`MAX_UNAUTHORIZED_CONNS`、`ApproveMode`）
   - `rustdesk/rustdesk` [`src/server/connection/trusted_devices.rs`](https://github.com/rustdesk/rustdesk/blob/master/src/server/connection/trusted_devices.rs)
3. **lan-mouse 证书固定、DNS 解析与授权流程**：
   - `feschber/lan-mouse` [`src/crypto.rs`](https://github.com/feschber/lan-mouse/blob/main/src/crypto.rs)（自签名证书生成与文件权限）
   - `feschber/lan-mouse` [`src/listen.rs#L282-L365`](https://github.com/feschber/lan-mouse/blob/main/src/listen.rs#L282-L365) & [`src/emulation.rs#L186-L191`](https://github.com/feschber/lan-mouse/blob/main/src/emulation.rs#L186-L191)（接收侧证书哈希白名单与拒绝事件上报）
   - `feschber/lan-mouse` [`src/connect.rs#L544-L591`](https://github.com/feschber/lan-mouse/blob/main/src/connect.rs#L544-L591)（`insecure_skip_verify: true` 单向校验风险与 `connect_any` 并发竞速建连）
   - `feschber/lan-mouse` [`src/dns.rs#L190-L203`](https://github.com/feschber/lan-mouse/blob/main/src/dns.rs#L190-L203)（复用 OS `lookup_host` 支持 `.local`）
   - `feschber/lan-mouse` [`firewall/lan-mouse.xml`](https://github.com/feschber/lan-mouse/blob/main/firewall/lan-mouse.xml)
4. **Deskflow 双向 TLS 认证与人工核对界面**：
   - `deskflow/deskflow` [`src/lib/net/SecurityLevel.h`](https://github.com/deskflow/deskflow/blob/master/src/lib/net/SecurityLevel.h) & [`src/lib/net/SecureSocket.cpp#L363-L368`](https://github.com/deskflow/deskflow/blob/master/src/lib/net/SecureSocket.cpp#L363-L368) & [`#L618-L654`](https://github.com/deskflow/deskflow/blob/master/src/lib/net/SecureSocket.cpp#L618-L654)
   - `deskflow/deskflow` [`src/lib/net/SecureUtils.cpp`](https://github.com/deskflow/deskflow/blob/master/src/lib/net/SecureUtils.cpp)（365 天自签名证书生成与 ASCII RandomArt 算法）
   - `deskflow/deskflow` [`src/lib/net/Fingerprint.cpp`](https://github.com/deskflow/deskflow/blob/master/src/lib/net/Fingerprint.cpp) & [`src/lib/net/FingerprintDatabase.cpp`](https://github.com/deskflow/deskflow/blob/master/src/lib/net/FingerprintDatabase.cpp)
   - `deskflow/deskflow` [`src/lib/gui/dialogs/FingerprintDialog.cpp`](https://github.com/deskflow/deskflow/blob/master/src/lib/gui/dialogs/FingerprintDialog.cpp)（双端并排展示、默认聚焦拒绝）
5. **密码学标准与平台文档**：
   - [RFC 8446 §7.5: Exporters (TLS 1.3)](https://www.rfc-editor.org/rfc/rfc8446#section-7.5) & [RFC 9266: Channel Bindings for TLS 1.3 (`tls-exporter`)](https://www.rfc-editor.org/rfc/rfc9266)
   - [`rustls::ConnectionCommon::export_keying_material` (docs.rs, 0.23)](https://docs.rs/rustls/0.23/rustls/struct.ConnectionCommon.html#method.export_keying_material)
   - [RFC 6189: ZRTP Short Authentication String (SAS)](https://www.rfc-editor.org/rfc/rfc6189) & [NIST SP 800-121 Rev. 2 (Bluetooth Numeric Comparison)](https://csrc.nist.gov/pubs/sp/800/121/r2/upd1/final)
   - [`mdns-sd` Rust crate 文档 (`keepsimple1/mdns-sd`)](https://docs.rs/mdns-sd/latest/mdns_sd/)
   - [Microsoft Learn: Windows Defender Firewall 配置文件与规则指南](https://learn.microsoft.com/en-us/windows/security/operating-system-security/network-security/windows-firewall/)
   - EdgeKVM 现有传输层实现：[`crates/kvm-transport/src/identity.rs`](../../crates/kvm-transport/src/identity.rs)、[`crates/kvm-transport/src/tls.rs`](../../crates/kvm-transport/src/tls.rs)、[`crates/kvm-transport/src/tcp.rs`](../../crates/kvm-transport/src/tcp.rs)
