# EdgeKVM 工程设计

> 目标：优先在两台 **Ubuntu（含 Ubuntu 26.04）** 之间低延迟、安全地共享一套键盘和鼠标，同时在架构上用 Trait 隔离平台层，保持向 Windows 扩展的跨平台能力。  
> 参考对象：`feschber/lan-mouse`（Rust 对等分层）与 `deskflow/deskflow`（成熟协议边界），去掉两者的历史包袱，保留最核心的系统与网络骨架。

---

## 一、明确范围边界

- **一期优先（真机全闭环）**：**Linux ↔ Linux** 双向键鼠共享；单二进制守护进程 + CLI 控制；热键切换；双向证书指纹鉴权（mTLS）；防卡键与断线自动归还控制权；传输层支持 `TCP+TLS` 与 `QUIC` 切换并内置延迟压测。
- **二期按需扩展**：① Linux Wayland 原生边缘切换后端（`xdg-desktop-portal` + `libei`，实现鼠标滑过屏幕边缘无感切机）；② Windows 后端实现（Ubuntu 下先做交叉编译检查，真机行为用 KVM Windows 虚拟机验证）。
- **不做**：macOS；桌面 GUI 界面；文件拖拽；富文本剪贴板。

---

## 二、代码怎么组织（5 个 Crate 的职责边界）

采用 Rust Cargo Workspace，把“纯逻辑”和“平台脏活”彻底拆开：

```text
edgekvm/
├── Cargo.toml
└── crates/
    ├── kvm-event/      # 统一事件定义（移动/点击/滚轮/按键）+ Linux 标准键码（及预留跨平台键码映射）
    ├── kvm-proto/      # 紧凑二进制帧编解码 + 畸形包校验（纯计算，零 IO，无任何 OS 依赖）
    ├── kvm-transport/  # 网络收发抽象 Trait + 自签名 mTLS 指纹校验 + TCP 实现 + QUIC 实现
    ├── kvm-platform/   # 键鼠捕获与注入抽象 Trait + Linux(evdev/uinput 优先, 后续扩展 libei) + Mock 假设备 + Windows 预留位
    └── kvm-daemon/     # 主程序：单线程异步事件循环、状态机、防卡键守卫、心跳、CLI 与压测子命令
```

**为什么要这么拆（而不是全写在一个 `src/` 里）**：
- `kvm-event`、`kvm-proto`、状态机完全不依赖操作系统和网卡，在任何机器上跑 `cargo test` 都能秒级测完。
- 换传输协议（TCP → QUIC）只动 `kvm-transport`，上层状态机零改动。
- 换平台实现（Linux `evdev` → Wayland `libei`，或测试用 `Mock`）只动 `kvm-platform`。

---

## 三、数据怎么流

### 1. 双向发送/接收链路

- **捕获发送侧**：物理键鼠输入 → `InputCapture`（捕获并吞掉本地输入）→ `KeyGuard`（记录按下按键、拦截逃生热键）→ `SessionStateMachine` → `kvm-proto` 编码 → `kvm-transport` 加密发送。
- **接收注入侧**：`kvm-transport` 解密收包 → `kvm-proto` 解码 → `SessionStateMachine` → `KeyGuard`（追踪远端按下按键）→ `InputEmulation` 注入目标操作系统。

### 2. 三个互斥状态（防止事件死循环）

每台机器同一时刻只能处于以下 3 个状态之一：

- **`Idle`**：正常本地使用键鼠。
- **`Capturing`**：本机正在控制对方。吞掉本地键鼠输入发往远端；**丢弃**任何收到的远端输入事件。
- **`Emulating`**：对方正在控制本机。把收到的事件注入系统；**禁止**触发本地捕获回传。

任意异常退出路径（逃生热键、网络断开、3 秒心跳超时）都会回到 `Idle`，并由 `KeyGuard` 遍历释放全部已按下未抬起的按键。

---

## 四、关键技术决策（直接按最佳实践落地）

1. **键码规范化**：线缆上永远只传 **Linux `evdev` 键码（`u16`）**。Linux 端零转换，仅在 Windows 端做一次硬件扫描码查表转换，避开输入法和键盘布局差异。
2. **紧凑二进制帧**：4 字节大端帧头（`1B 类型 + 1B 标志 + 2B 长度`）+ 极短定长负载（鼠标相对移动帧总长仅 20 字节），不使用 JSON。
   - 控制帧：`Hello` / `Enter(serial)` / `Leave(serial)` / `Ack(serial)` / `Ping` / `Pong`
   - 输入帧：`MouseMotion(seq, ts_us, dx, dy)` / `MouseButton` / `MouseScroll` / `KeyEvent`
3. **传输层演进（双模式可切换）**：
   - **模式 A（先跑通）**：`TCP + TLS 1.3`，强制开启 `TCP_NODELAY`（关闭 Nagle 算法消除合并等待）。
   - **模式 B（进阶对比）**：`QUIC`（`quinn`），控制帧与按键走**可靠双向 Stream**（保证 `KeyUp` 绝对不丢），高频鼠标移动走**不可靠 Datagram（RFC 9221）**（丢了旧帧直接过，不阻塞新光标），并通过 `seq` 丢弃乱序旧包。
4. **安全认证**：首次启动自动生成自签名证书（权限 `0600`），打印 SHA-256 指纹；双方握手时必须校验对端证书指纹在本地白名单中（mTLS），拒绝局域网内任何未授权设备控制键鼠。
5. **平台后端实现顺序**：
   - **优先实现 — Linux 内核直通（`evdev` + `uinput`）**：一期走 `/dev/input/event*`（`EVIOCGRAB` 独占抓取）+ `/dev/uinput` 虚拟设备注入 + 全局热键切换。无视 X11/Wayland 差异，在两台 Ubuntu 上可直接真机联调。
   - **二期可选 A — Linux Wayland 原生（`xdg-desktop-portal` + `libei`）**：适配 Ubuntu 26.04 默认 GNOME Wayland，无需 `input` 组特权，并支持真正的屏幕边缘 Barrier 穿越。
   - **二期可选 B — Windows（`SetWindowsHookExW` + `SendInput`）**：在 Ubuntu 上通过 `x86_64-pc-windows-gnu` 做静态编译检查和键码映射单测；真实钩子与注入行为待后续通过 KVM Windows 虚拟机或实体机验证。
