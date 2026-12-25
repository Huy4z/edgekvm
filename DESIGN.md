# EdgeKVM 工程设计

EdgeKVM 是面向局域网个人开发者与小型团队（少于 10 台**设备**）的跨平台键鼠与纯**文本剪贴板**互联工具。每台**设备**运行常驻**后台引擎**，通过仅绑定本机回环地址的**控制界面**完成**信任设备群**、**全局排布**与**配对码**确认。

术语以 [GLOSSARY.md](./GLOSSARY.md) 为准，关键架构决策见 `docs/adr/0001..0004`。

## 一、模块边界（7 个 Rust 模块 + 内嵌控制界面）

```text
crates/
├── kvm-event/      # 统一输入事件与 Linux evdev 键码基准
├── kvm-layout/     # 本机屏组几何、全局排布、共享边、磁吸/防重叠、屏幕组合记忆（纯逻辑）
├── kvm-proto/      # 快/慢通道协议、配对码协议与版本快照（纯逻辑）
├── kvm-core/       # 信任设备群对等状态机、鼠标所在屏/焦点屏幕路由、按来源 KeyGuard、剪贴板通知（纯逻辑）
├── kvm-transport/  # 逐网卡 UDP 发现、6 位配对码握手、PeerPool mTLS 直连、快/慢双通道、心跳与背压
├── kvm-platform/   # 4 个正交平台接口 + Ubuntu GNOME Wayland / Linux evdev 兜底 / Windows 实现 + Mock
└── kvm-daemon/     # 后台引擎装配、本机控制接口与口令、CLI、自启/卸载、防火墙模板
ui/                 # 内嵌静态控制界面（零前端构建，嵌入后台引擎单二进制）
scripts/firewall/   # Linux ufw/firewalld 与 Windows Private 配置文件放行模板
```

**分层原则**：`kvm-layout`、`kvm-proto`、`kvm-core` 无 IO、无操作系统依赖，直接做纯逻辑单测与随机压测；协议、网络、平台脏活分别收敛在 `kvm-transport` 与 `kvm-platform`；`kvm-daemon` 只做装配与本机控制接口，不承载多设备状态机或几何算法。

## 二、数据流与状态归属

1. **输入与焦点**：平台捕获层上报输入事件、**共享边**跨越或会话重置；`kvm-core` 以**信任设备群**对等状态机裁决**鼠标所在屏**、**焦点屏幕**、**焦点锁定**、抢占与 1 跳移交；`KeyGuard` 按来源记录已按下按键，任意断线、超时、抢占或逃生热键（`左Ctrl + 左Alt + 退格键`）都全量释放。
2. **几何与排布**：每台**设备**只权威发布自己的**本机屏组**；**全局排布**用带递增 `rev` 与 `author` 的整份快照按 `(rev, author)` 全序收敛。仅不同**设备**外轮廓贴紧且重合长度达标才生成**共享边**，单台**设备**内部接缝永不生成**共享边**。
3. **文本剪贴板**：快通道只广播轻量通知，不推送正文；目标**设备**粘贴时经独立慢通道按需向来源拉取，默认 4 MB 上限，并用本机写入标记与内容指纹阻止历史工具回写造成 A→B→A 循环。
4. **平台四接口**：`DisplayGroupProvider`（读**本机屏组**）、`EdgeInputCapture`（**共享边**捕获与独立鼠标/键盘抓取掩码）、`InputInjector`（注入、绝对落点与全量释放）、`TextClipboard`（读写纯文本）。测试用 `kvm-platform::mock` 四个独立假替身，不依赖真实硬件。
5. **本机控制接口**：`ControlServer` 仅允许绑定回环地址，启动生成一次性随机口令，校验请求来源与跨域边界，通过 HTTP + SSE 向**控制界面**推送快照与事件；**控制界面**不直接接触键鼠底层。

## 三、安全与权限边界

- **传输认证**：自签名证书 + SHA-256 指纹白名单 mTLS；首次通过 6 位**配对码**（绑定 TLS 1.3 握手导出密钥材料）完成双端人工核对，配对通道与业务通道按 ALPN 严格隔离。
- **Linux**：Ubuntu GNOME Wayland 主路径走 `xdg-desktop-portal`（`RemoteDesktop` + `InputCapture` + `Clipboard` + `libei`），用户会话内免特权运行；门户不可用才回退 `evdev`/`uinput` 兜底（需 `input` 组与 uinput udev 规则，且不支持**共享边捕获**与**文本剪贴板**）。
- **Windows**：常规使用只需当前用户权限；UIPI 下普通完整性进程无法控制管理员提权窗口，也无法触达 UAC 安全桌面与 `Win+L` 锁屏；`SendInput` 返回 0 时只做有界重试并返回 `PermissionDenied`，绝不死循环。
- **防火墙**：只放行专用网络（Windows `-Profile Private`、Linux 私网网段/`home` zone）上的 TCP `24800` 与 UDP `42421`；**控制界面**自检失败时引导到 `edgekvm firewall --print`。
- **自启与卸载**：默认安装当前用户最小权限自启（Linux XDG autostart / 可选 `systemd --user`，Windows `HKCU\...\Run`）；仅 Windows 为控制提权窗口提供可选 `--elevated` 计划任务 XML（`RunLevel=HighestAvailable`）。`--purge-identity` / `edgekvm uninstall` 清理自启项与已知本地身份/信任/状态/令牌文件。

## 四、自动化门禁

`./scripts/check.sh` 依次执行：格式检查 → 全工作区 clippy（`-D warnings`）→ 全工作区单测（含 400 轮多设备随机防卡键压测、畸形包测试与 4 套单机多**后台引擎**模拟群测）→ Windows `x86_64-pc-windows-gnu` 交叉编译检查与 Windows clippy。第四层为真机双平台核对表：[docs/RELEASE_CHECKLIST.md](./docs/RELEASE_CHECKLIST.md)。
