# EdgeKVM

Linux ↔ Linux 低延迟软件 KVM（一期 Demo）：单二进制守护进程、双向 mTLS 指纹鉴权、热键切机、`evdev`/`uinput` 捕获与注入、防卡键守卫与断线恢复。

- 工程设计见 [DESIGN.md](./DESIGN.md)
- 底层知识点与坑点见 [LEARNING_MAP.md](./LEARNING_MAP.md)

## 模块结构

```text
crates/
├── kvm-event/      # 规范化输入事件（Linux evdev 键码）+ 组合热键解析
├── kvm-proto/      # 4B 帧头紧凑二进制编解码（纯计算，零 IO）
├── kvm-transport/  # 自签名证书 + SHA-256 指纹白名单 mTLS + TCP(TCP_NODELAY)
├── kvm-platform/   # InputCapture/InputEmulation Trait + Linux evdev/uinput + Mock
└── kvm-daemon/     # 单事件循环、三态状态机、KeyGuard 防卡键、edgekvm CLI
```

## 快速构建与自动化测试

```bash
cargo test --workspace
cargo build --release
```

不依赖真实键鼠硬件的自检与回环延迟基准：

```bash
./target/release/edgekvm check
./target/release/edgekvm bench --count 500
```

## Linux 权限准备（每台真机只需一次）

`edgekvm` 需要读取 `/dev/input/event*` 并写入 `/dev/uinput`：

```bash
# 1. 把当前用户加入 input 组（加入后需重新登录，或在当前终端执行 newgrp input）
sudo usermod -aG input "$USER"

# 2. 如果 `edgekvm check` 提示 /dev/uinput 无权限，添加 udev 规则：
echo 'KERNEL=="uinput", GROUP="input", MODE="0660"' | sudo tee /etc/udev/rules.d/99-edgekvm-uinput.rules
sudo udevadm control --reload-rules && sudo udevadm trigger /dev/uinput
```

临时试用也可以直接用 `sudo` 运行（注意 `sudo` 下默认配置目录在 `/root/.config/edgekvm`，可用 `--config-dir` 指定）。

## Windows 权限边界提示（UIPI）

Windows 10/11 常规使用同样只需当前用户权限。受系统 UIPI 限制，普通完整性进程无法向管理员提权窗口（如任务管理器、管理员 PowerShell）注入键鼠，也无法捕获 UAC 安全桌面与 `Win+L` 锁屏界面上的输入。此时 `SendInput` 返回 0，EdgeKVM 只做有界重试（最多重试一次，绝不死循环），并返回 `PlatformError::PermissionDenied` 与提权窗口权限边界提示；如确需控制提权窗口，可显式以管理员权限启动 EdgeKVM（UAC 安全桌面与锁屏界面仍无法触达）。

## 手动真机联调（两台 Ubuntu）

1. **两台机器各自生成身份证书并记下指纹**：
   ```bash
   ./target/release/edgekvm id
   ```
   假设机器 A 指纹为 `<FP_A>`，IP 为 `192.168.1.10`；机器 B 指纹为 `<FP_B>`。

2. **机器 A 启动监听**（只信任 B）：
   ```bash
   ./target/release/edgekvm listen --bind 0.0.0.0:24800 --peer-fp <FP_B>
   ```

3. **机器 B 发起连接**（只信任 A）：
   ```bash
   ./target/release/edgekvm connect 192.168.1.10:24800 --peer-fp <FP_A>
   ```

4. **切换与逃生**：
   - 默认切换热键：`LeftCtrl + LeftAlt + Space`（按下并**松开所有键**后才切换，避免桌面卡修饰键；可用 `--hotkey` 修改）。
   - 建连后是**完全双向**的：在 A 按热键控制 B，在 B 按热键可踢回或反控 A。
   - **硬编码紧急逃生热键**：`LeftCtrl + LeftAlt + Backspace`。它在最底层的设备读取任务里直接触发，哪怕上层或网络卡死也会立刻解除 `EVIOCGRAB` 并安全退出。

## 单机硬件链路验证（只有一台电脑时）

用两个终端 + 两个临时配置目录，一端只接收注入（`--no-capture`），另一端只抓取物理键鼠（`--no-emulate`），可以单独验证 `evdev → mTLS TCP → uinput` 全链路：

```bash
# 生成两份独立身份
FP_A=$(./target/release/edgekvm --config-dir /tmp/ekvm-a id | awk '/Fingerprint:/ {print $2}')
FP_B=$(./target/release/edgekvm --config-dir /tmp/ekvm-b id | awk '/Fingerprint:/ {print $2}')

# 终端 1：仅注入端（收到什么就通过 uinput 注入回本机）
./target/release/edgekvm --config-dir /tmp/ekvm-a listen \
  --bind 127.0.0.1:24800 --peer-fp "$FP_B" --no-capture

# 终端 2：仅捕获端（按 LeftCtrl+LeftAlt+Space 切换后，键鼠会绕经 mTLS 再注回本机）
./target/release/edgekvm --config-dir /tmp/ekvm-b connect \
  127.0.0.1:24800 --peer-fp "$FP_A" --no-emulate
```

> 切过去以后，本机依然能正常打字和移动鼠标，但事件实际已经走完了 `evdev 抓取 → 编码 → mTLS → 解码 → uinput 注入` 整条链路；可开 `RUST_LOG=debug` 观察日志确认。再按一次热键（或按 `LeftCtrl+LeftAlt+Backspace`）即可退回本地直连。
