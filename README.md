# EdgeKVM

局域网多**设备**键鼠与纯**文本剪贴板**互联工具（Windows / Linux）。每台**设备**运行一个常驻**后台引擎**，通过本机回环**控制界面**在桌面上把各**设备**的**本机屏组**自由排布，鼠标沿**共享边**跨屏，键盘输入留在**焦点屏幕**，复制文本在**信任设备群**内按需同步。

工程设计见 [DESIGN.md](./DESIGN.md)、[GLOSSARY.md](./GLOSSARY.md) 与 `docs/adr/0001..0004`；双平台真机验收见 [docs/RELEASE_CHECKLIST.md](./docs/RELEASE_CHECKLIST.md)。

## 模块结构（7 个 Rust 模块 + 内嵌控制界面）

```text
crates/
├── kvm-event/      # 统一输入事件与 Linux evdev 键码基准
├── kvm-layout/     # 本机屏组几何、全局排布、共享边、磁吸与防重叠（纯逻辑）
├── kvm-proto/      # 快/慢通道协议、配对码协议与版本快照（纯逻辑）
├── kvm-core/       # 信任设备群状态机、正交路由、防卡键与剪贴板通知（纯逻辑）
├── kvm-transport/  # 逐网卡 UDP 发现、6 位配对码握手、PeerPool mTLS 双通道与重连
├── kvm-platform/   # 4 个平台接口：本机屏组 / 共享边捕获 / 键鼠注入 / 文本剪贴板
└── kvm-daemon/     # 后台引擎装配、本机回环控制接口、CLI 与自启/防火墙
ui/                 # 内嵌静态控制界面（灰黑极简工具风）
scripts/firewall/   # Linux ufw、firewalld 与 Windows Private 防火墙模板
```

## 快速开始

```bash
cargo build --release
./target/release/edgekvm run
```

`edgekvm run` 启动多**设备****信任设备群**的**后台引擎**（默认监听 `0.0.0.0:24800`，UDP 发现端口 `42421`），并在 `127.0.0.1` 上启动带一次性口令的**控制界面**；默认自动用本机浏览器打开该地址（无头环境可加 `--no-open-ui`，绑定地址可用 `--bind` / `--control-bind` 调整）。

常用命令：

```bash
./target/release/edgekvm id                 # 查看本机设备证书指纹（设备身份）
./target/release/edgekvm check              # Linux：检查 /dev/input 与 /dev/uinput 权限
./target/release/edgekvm autostart install  # 安装当前用户最小权限开机自启
./target/release/edgekvm autostart status   # 查看自启是否安装及目标路径
./target/release/edgekvm firewall --print   # 打印 ufw/firewalld/Windows Private 放行模板
./target/release/edgekvm uninstall          # 移除自启并清理本机身份/信任/状态文件
./target/release/edgekvm bench --count 500  # 可选：本机回环 mTLS TCP 往返时延基准
```

## 使用流程

1. 在每台**设备**上启动 `edgekvm run`，打开**控制界面**。
2. 在「添加设备」中「扫描附近设备」；若自动发现不可用，可手动输入局域网 IP、`IP:端口` 或 `.local` 名称。
3. 双方**控制界面**同时弹出 6 位**配对码**（60 秒内有效）；逐位核对一致后各自确认，配对一次即加入整个**信任设备群**。
4. 在画布上拖动整台**设备**的**本机屏组**完成**全局排布**（磁吸贴边、禁止重叠，支持倒 T 形/L 形外轮廓凹槽）。
5. 鼠标滑过**共享边**进入对面**屏幕**；默认**鼠标所在屏**与**焦点屏幕**分离（点击目标屏幕切换键盘焦点），也可切换「跟随**鼠标所在屏**」、快捷键直切、**焦点锁定**与边缘缓冲。
6. 任意时刻按 `左Ctrl + 左Alt + 退格键`（不可关闭的逃生热键）立即释放全部抓取并把键鼠归还本机；断线、超时或抢占也会自动释放已按下按键，绝不卡键。

**文本剪贴板**只同步纯文本（不含文件、图片、富文本），默认上限 4 MB；快通道只广播轻量通知，正文在目标**设备**粘贴时经独立慢通道按需拉取，并带本机写入标记与内容指纹两层防回环。

## 防火墙（仅放行专用网络）

自动发现依赖 UDP `42421`，设备间加密直连依赖 TCP `24800`。请只在专用/局域网侧放行，不要把端口暴露到公用网络：

```bash
./target/release/edgekvm firewall --print
```

也可直接运行仓库内模板（均只作用于专用网络/私网网段）：

- Linux ufw：`scripts/firewall/linux-ufw.sh`（默认仅允许 `10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`，可传自定义私网段）
- Linux firewalld：`scripts/firewall/linux-firewalld.sh`（默认 `--zone=home`，显式拒绝 `public`、`external`、`dmz` 等暴露 zone）
- Windows PowerShell：`scripts/firewall/windows-private-firewall.ps1`（`New-NetFirewallRule` 严格限定 `-Profile Private` 且 `-RemoteAddress LocalSubnet`）

**控制界面**扫描自检失败时会提示本机防火墙可能阻止发现，并指向专用网络放行规则与 `edgekvm firewall --print`。

## 一键自启与最小权限

默认只安装当前登录用户的自启项，不需要 root 或管理员权限：

```bash
./target/release/edgekvm autostart install            # Linux 默认写 ~/.config/autostart/edgekvm.desktop
./target/release/edgekvm autostart install --systemd  # Linux 可选写 ~/.config/systemd/user/edgekvm.service
./target/release/edgekvm autostart status
./target/release/edgekvm autostart uninstall          # 只移除自启项，保留身份文件
./target/release/edgekvm autostart uninstall --purge-identity
./target/release/edgekvm uninstall                    # 等价于移除自启项并清理本机身份/配置/状态
```

- **Linux**：默认通过 XDG autostart 桌面项启动 `edgekvm run`，也可用 `--systemd` 安装 `systemd --user` 单元；现代桌面（含 Ubuntu GNOME Wayland `xdg-desktop-portal` + `libei` 路径）工作不需要 root。`edgekvm autostart install --elevated` 在 Linux 上会被明确拒绝，不修改任何文件。
- **Windows**：默认写入当前用户 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`；只有确需控制管理员提权窗口时，才用 `edgekvm autostart install --elevated` 注册 `RunLevel=HighestAvailable` 的管理员级计划任务。
- `--purge-identity` / `edgekvm uninstall` 会精确清理 `cert.pem`、`key.pem`、`trusted_peers.json`、`daemon_state.json` 以及门户恢复令牌等本地文件，不触碰配置目录中的其他未知文件。

## Linux 权限准备（仅 evdev 兜底路径需要）

Ubuntu GNOME Wayland 优先通过用户会话的 `xdg-desktop-portal`（`RemoteDesktop` + `InputCapture` + `Clipboard` + `libei`）免特权工作。仅当门户不可用、回退到 `evdev`/`uinput` 兜底路径时，需要读取 `/dev/input/event*` 与写入 `/dev/uinput`：

```bash
sudo usermod -aG input "$USER"
# 重新登录或 newgrp input 后，用 edgekvm check 检查；若 /dev/uinput 仍无权限：
echo 'KERNEL=="uinput", GROUP="input", MODE="0660"' | sudo tee /etc/udev/rules.d/99-edgekvm-uinput.rules
sudo udevadm control --reload-rules && sudo udevadm trigger /dev/uinput
```

兜底路径支持快捷键切屏、键鼠分流与逃生热键，但不支持操作系统**共享边捕获**与**文本剪贴板**（会明确上报不支持，不会静默卡死）。

## Windows UIPI 权限边界

Windows 10/11 常规使用同样只需当前用户权限。受 UIPI 限制，普通完整性进程无法向管理员提权窗口（如任务管理器、管理员 PowerShell）注入键鼠，也无法触达 UAC 安全桌面与 `Win+L` 锁屏；此时 `SendInput` 返回 0，注入层只做有界重试并返回 `PlatformError::PermissionDenied` 与提权窗口边界提示，绝不死循环。如确需控制提权窗口，可显式以管理员权限运行 EdgeKVM，或使用上述 `edgekvm autostart install --elevated`；UAC 安全桌面与锁屏界面仍无法触达。

## 自动化门禁

```bash
./scripts/check.sh
```

依次执行格式检查、`cargo clippy --workspace --all-targets -- -D warnings`、全工作区单测与多**后台引擎**模拟群测、Windows 交叉编译检查（`x86_64-pc-windows-gnu`）以及 Windows 目标的 clippy 检查。第四层门禁为真机双平台核对，见 [docs/RELEASE_CHECKLIST.md](./docs/RELEASE_CHECKLIST.md)。
