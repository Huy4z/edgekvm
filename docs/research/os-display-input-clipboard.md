# Windows 10/11 与现代 Linux 本机屏组读取、边缘跨屏捕获、事件注入与纯文本剪贴板调研

> 对应工单：[`Huy4z/edgekvm#3`](https://github.com/Huy4z/edgekvm/issues/3)  
> 调研范围：Windows 10/11 + 现代 Linux（重点针对 Ubuntu 24.04/26.04 默认 GNOME Wayland，兼顾通用底层兜底），局域网少于 10 台**设备**，仅支持纯**文本剪贴板**。  
> 资料来源：全部结论回溯至一手规范与源码（Microsoft Learn Win32 文档、`xdg-desktop-portal` D-Bus XML 规范、GNOME Mutter D-Bus 接口定义、`wayland-protocols` XML、Linux 内核文档，以及 `feschber/lan-mouse`、`deskflow/deskflow`、`input-leap/input-leap` 一手源码）。

---

## 核心结论速览

| 能力领域 | Windows 10/11 推荐路线 | Ubuntu GNOME Wayland 主路线 | Linux 通用底层兜底 |
| :--- | :--- | :--- | :--- |
| **1. 读取本机屏组** | 进程声明 `Per-Monitor DPI v2`；`EnumDisplayMonitors` + `GetMonitorInfoW`（或 `EnumDisplaySettingsW`）取物理像素矩形 + `GetDpiForMonitor` 取各屏缩放倍率；不可见顶层窗听 `WM_DISPLAYCHANGE` + `WM_DPICHANGED` | 主：`org.freedesktop.portal.InputCapture.GetZones` + `ZonesChanged`（逻辑坐标，直接与边缘拦截对齐）；辅：`org.gnome.Mutter.DisplayConfig.GetCurrentState` 补物理分辨率/旋转/精确分数缩放 | X11 用 RandR；无桌面合成器时 DRM/KMS 仅能读物理面板，**无法读桌面排布** |
| **2. 共享边捕获与光标停靠** | `WH_MOUSE_LL` + `WH_KEYBOARD_LL` 负责**共享边**判定与吞掉本机事件；叠加 `RegisterRawInputDevices(RIDEV_INPUTSINK)` + `WM_INPUT` 取无加速原始位移；1×1 透明窗 + 空白光标隐藏指针（受 UAC/UIPI 约束） | `xdg-desktop-portal` `InputCapture`（v2，支持 `persist_mode=2` + `restore_token`）+ `libei`（Rust 生态 `ashpd` + `reis`），合成器原生接管边缘与光标；归还时必须向屏内偏移 `≥1px` | `evdev`（`EVIOCGRAB` 独占抓取）+ 快捷键切换；因内核只报相对位移，**无法独立感知共享边** |
| **3. 键鼠注入与防卡键** | `SendInput` + 硬件扫描码（`KEYEVENTF_SCANCODE` / `KEYEVENTF_EXTENDEDKEY`）+ 亚像素余数累加 + 自建长按连发定时器；**严禁在返回值 0 时死循环**（UIPI 会静默拦截） | `xdg-desktop-portal` `RemoteDesktop`（v2）+ `ConnectToEIS` + `libei` 发送端（带异步写背压与超时保护） | `/dev/uinput` 虚拟键鼠（内核自带连发，需按名称前缀规避本机 `evdev` 自捕获） |
| **4. 纯文本剪贴板与防回环** | `HWND_MESSAGE` 窗口 + `AddClipboardFormatListener` 监听 `WM_CLIPBOARDUPDATE`；仅读写 `CF_UNICODETEXT`；`OpenClipboard` 带短暂重试；自定义格式标记 + 序列号 + 内容哈希防回环 | **避坑：GNOME Mutter 至今不支持 `wlr-data-control` / `ext-data-control-v1`**。改用 **`org.freedesktop.portal.Clipboard` 挂在常驻 `RemoteDesktop` 会话上**（全天候有效），监听 `SelectionOwnerChanged`（自带 `session_is_owner`）并按需通过 fd 传输 `text/plain;charset=utf-8` | KDE/Sway/Hyprland 走 `ext-data-control-v1` / `zwlr_data_control_manager_v1`；X11 走 `XFixes` 监听 `CLIPBOARD` 选区（忽略 `PRIMARY`） |

---

## 一、自动读取本机屏组

**本机屏组**是单台**设备**内所有物理**屏幕**及其相对位置构成的刚体拼图。EdgeKVM 不改动单机内部排布，只从操作系统自动读取它，并把它整体放进跨设备的**全局排布**中。这里最大的工程坑点在于：**Windows 虚拟桌面用物理像素拼接，而 GNOME Wayland 合成器用逻辑坐标拼接**；混搭缩放（如 100% + 150%）和横竖屏混排（倒 T 形）会把任何坐标假设上的偷懒立刻暴露出来。

### 1.1 Windows 10/11

#### 用什么接口、怎么拿数据
1. **必须先声明 Per-Monitor DPI Awareness v2**：
   - 在程序清单或进程启动最早期调用 `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)`[MS-PMv2][MS-HighDPI]。
   - **如果不声明（默认 DPI Unaware）会发生什么**：Windows 会对当前进程开启 DPI 虚拟化——`EnumDisplayMonitors`、`GetMonitorInfoW`、`GetCursorPos` 返回的都会被缩水成“96 DPI 假坐标”，而低级鼠标钩子 `MSLLHOOKSTRUCT.pt` 却永远返回真实**物理像素**。`lan-mouse` 在源码注释中专门记录了这个坑：因未配 DPI 清单，它只能用 `GetPhysicalCursorPos()` 和 `EnumDisplaySettingsW()` 强行绕开虚拟化[LM-WinThread]。对 EdgeKVM 来说，直接开启 Per-Monitor v2 并显式区分物理像素与缩放倍率更干净。
2. **逐屏枚举（不要只读虚拟桌面外接大矩形）**：
   - 方案 A（推荐）：调用 `EnumDisplayMonitors(NULL, NULL, callback, ...)`[MS-EnumMon]，在回调里对每个 `HMONITOR` 调用 `GetMonitorInfoW` 获取 `MONITORINFOEXW.rcMonitor`（在虚拟桌面坐标系下的精确矩形，主屏左上角为 `(0, 0)`，副屏在左或上时为负坐标）[MS-MonInfo][MS-VirtScreen]，同时调用 `GetDpiForMonitor(hMonitor, MDT_EFFECTIVE_DPI, &dpiX, &dpiY)` 获取该块**屏幕**的有效 DPI（`96 = 100%`、`144 = 150%`、`192 = 200%`）[MS-GetDpi]。
   - 方案 B（`lan-mouse` 做法）：用 `EnumDisplayDevicesW` 过滤 `DISPLAY_DEVICE_ATTACHED_TO_DESKTOP`，再对每块屏调用 `EnumDisplaySettingsW(ENUM_CURRENT_SETTINGS)` 读取 `DEVMODEW.dmPosition`、`dmPelsWidth`、`dmPelsHeight`[LM-WinThread]。该接口无视进程 DPI 感知模式，永远返回物理像素，且竖屏旋转 90°/270° 后 `dmPelsWidth` 与 `dmPelsHeight` 已自动互换。
   - **为什么不能学 Deskflow 早期只读 `GetSystemMetrics(SM_XVIRTUALSCREEN / SM_CXVIRTUALSCREEN)`**[DF-WinComp]：那只能拿到所有**屏幕**的最小外接矩形（Bounding Box）。一旦出现横屏配竖屏的倒 T 形排布，外接矩形会在缺口处多出不存在的“空气区域”，导致**共享边**检测错乱或光标撞上空气墙。逐屏保留矩形列表（`Vec<ScreenRect>`）才能正确计算非矩形外轮廓。
3. **混搭 DPI（100% + 150%）时的物理像素 vs 逻辑 DIPs**：
   - Windows 虚拟桌面坐标系底层永远按**物理像素**拼接：若左侧是 `1920×1080 @ 100%`（96 DPI）、右侧是 `3840×2160 @ 150%`（144 DPI），则 `rcMonitor` 分别为 `[0, 0, 1920, 1080]` 和 `[1920, 0, 5760, 2160]`（物理尺寸）；但用户实际观感（逻辑 DIPs = 物理像素 / 缩放倍率）是 `1920×1080` 配 `2560×1440`。
   - **工程拆分建议**：
     - Windows 本机底层做**共享边**碰撞检测时，必须停留在**物理像素空间**（因为 `MSLLHOOKSTRUCT.pt` 和 `GetPhysicalCursorPos` 都是物理像素）；
     - 向上层**全局排布**同步**本机屏组**时，每块**屏幕**同时上报 `physical_rect`（或物理宽高）与 `scale = dpi / 96.0`，由布局层计算统一逻辑比例，这样 Windows 4K@150% 屏与 Ubuntu 4K@150% 屏在**全局排布**里大小才一致，跨屏落点按共享边归一化比例 `t ∈ [0.0, 1.0]` 映射也不会跳变。
4. **热插拔与配置变更通知**：
   - 监听 `WM_DISPLAYCHANGE`（分辨率、**屏幕**插拔、排布改动）[MS-DispChange] 与 `WM_DPICHANGED`（单屏缩放倍率调整）[MS-HighDPI]，触发后递增版本号并重新枚举。
   - **容易踩的坑**：`WM_DISPLAYCHANGE` 是系统向**顶层窗口**广播的消息；微软文档明确规定 `HWND_MESSAGE` 类型的纯消息窗口**收不到广播消息**[MS-MsgOnly]。因此接收 `WM_DISPLAYCHANGE` 的隐藏窗口必须像 `lan-mouse` 一样把 `hWndParent` 设为 `NULL` 创建为不可见顶层窗口[LM-WinThread]，不能复用来收剪贴板的 `HWND_MESSAGE` 窗口。

### 1.2 现代 Linux（Ubuntu GNOME Wayland 与底层对比）

Linux 下有四层接口能看到本机**屏幕**，但适用场景完全不同：

| 接口层 | 拿到的是什么坐标 | 是否含分数缩放 & 竖屏旋转 | 变更通知 | 适用定位 |
| :--- | :--- | :--- | :--- | :--- |
| **`org.freedesktop.portal.InputCapture.GetZones`** | 合成器逻辑坐标 `(w, h, x, y)` + `zone_set` 版本号[XDP-IC] | 已折算缩放与旋转后的逻辑矩形（但不暴露原始物理像素与倍率） | `ZonesChanged` 信号[XDP-IC] | **Wayland 跨屏首选**：与 `SetPointerBarriers` 坐标系 100% 一致，跨 GNOME/KDE 通用 |
| **`org.gnome.Mutter.DisplayConfig.GetCurrentState`** | 同时给物理模式 `monitors` + 逻辑排布 `logical_monitors`（含 `x, y, scale, transform`）[Mutter-DC] | 精确浮点 `scale`（如 `1.5`）、旋转枚举 `transform`（0=0°/1=90°/2=180°/3=270°）与 `layout-mode`（1=logical，2=physical）[Mutter-DC] | `MonitorsChanged` 信号[Mutter-DC] | **Ubuntu GNOME 补充元数据**：补齐屏幕型号、物理尺寸、准确缩放倍率 |
| **`wl_output` + `xdg-output-unstable-v1`** | `wl_output` 只有整数 `scale` 和未旋转物理模式；`zxdg_output_v1` 给 `logical_position` 与 `logical_size`[WL-XdgOut] | `xdg-output` 明确折算分数缩放与旋转（如 3840×2160@1.5x → `2560×1440`；1920×1080 旋 90° → `1080×1920`）[WL-XdgOut] | `wl_output.done` 原子提交[WL-XdgOut] | 非 GNOME Wayland（如 Sway/Hyprland/KDE）通用只读补全 |
| **DRM/KMS（`/dev/dri/card*`）** | 仅硬件连接口（Connector）与 CRTC 物理时序模式[Kernel-DRM] | **完全没有**桌面排布坐标、逻辑偏移或合成器分数缩放 | `udev` DRM hotplug 事件 | **不可用于读取本机屏组**；仅能判断显卡物理接了哪些面板 |

**重点说明（GNOME 分数缩放与竖屏旋转）**：
- 在 Ubuntu 24.04/26.04 GNOME Wayland 开启分数缩放（125%/150%/175%）时，Mutter 默认运行在 `layout-mode = 1 (logical)`，此时 `GetCurrentState` 返回的每个 `logical_monitors` 的逻辑宽高等于“按 `transform` 旋转交换宽高后的物理分辨率 ÷ `scale`”，这与 `InputCapture.GetZones()` 返回的逻辑矩形完全一致[Mutter-DC][XDP-IC]。
- 因此在 GNOME Wayland 上，**后台引擎**应以 `InputCapture.GetZones()` 作为**共享边**几何的唯一权威来源，可选叠加 `org.gnome.Mutter.DisplayConfig` 补齐人类可读屏幕名称（`display-name`）与精确 `scale`。

---

## 二、共享边无缝跨屏捕获与光标停靠

本模块解决的问题是：当用户把鼠标滑到**共享边**时，立刻无缝吞掉本机键鼠事件、冻结/隐藏本机光标并把控制权切到对端**设备**；切回时再把光标放回对应位置且不产生抖动或重复触发。

### 2.1 Windows 10/11

#### 黄金组合：`WH_MOUSE_LL` / `WH_KEYBOARD_LL` + Raw Input (`WM_INPUT`)
在 Windows 上，没有任何单个 API 同时具备“拦截吞掉事件”和“拿到无加速原始硬件增量”两种能力，因此 `feschber/lan-mouse` 采用了极其务实的双层组合[LM-WinThread]：

1. **低级全局钩子（`SetWindowsHookExW` 注册 `WH_MOUSE_LL` + `WH_KEYBOARD_LL`）**[MS-Hook][MS-LLMouse]：
   - **作用一（共享边检测）**：监听 `WM_MOUSEMOVE`，对比 `prev_pos` 与 `MSLLHOOKSTRUCT.pt`（物理像素），判断光标是否越过某块**屏幕**暴露的外轮廓边[LM-DispUtil]。
   - **作用二（独占吞掉输入）**：进入跨屏捕获态后，钩子回调直接返回非零值 `LRESULT(1)`（不调用 `CallNextHookEx`），从而阻止本机任何应用收到键鼠消息，也阻止 Windows 移动本机光标。
   - **作用三（防自捕获回环）**：当本机作为接收方正在用 `SendInput` 注入远端事件时，系统会把注入事件标记上 `LLKHF_INJECTED` / `LLMHF_INJECTED`；像 Deskflow `MSWindowsHook.cpp` 一样检测该标志并直接 `CallNextHookEx` 放行，即可避免注入事件被自己再次捕获[DF-WinHook]。
2. **Raw Input（`RegisterRawInputDevices` 带 `RIDEV_INPUTSINK` 标志 + 接收 `WM_INPUT`）**[MS-RawInput]：
   - **为什么不能只靠 `WH_MOUSE_LL` 算相对位移**：
     - `WH_MOUSE_LL` 给出的 `pt` 已经叠过 Windows 指针速度和“提高指针精确度”加速曲线，发到 Linux 端再叠加一次 `libinput` 加速会导致手感发飘；
     - 更隐蔽的坑：一旦钩子线程轻微抖动触发系统 `LowLevelHooksTimeout`，Windows 会无视 `LRESULT(1)` 让真实光标漏滑一段距离；若用 `pt - entry_point` 算增量，就会引入永久性的偏移漂移[LM-WinThread]。
   - **解决方案**：在同一个消息线程注册后台鼠标 Raw Input（`RIDEV_INPUTSINK` 允许窗口不在前台也能收 `WM_INPUT`），当捕获激活后直接从 `RAWINPUT.data.mouse` 读取硬件原始 `lLastX / lLastY`（仅当 `MOUSE_MOVE_ABSOLUTE == 0`）、按键和滚轮并发送，钩子只负责吞掉事件；只有在遇到触控板/绝对坐标数位板/RDP 无相对 Raw Input 时（`lan-mouse` 设置 `RAW_INPUT_GRACE_EVENTS = 32` 宽限计数），才回退用 `pt - GetPhysicalCursorPos()` 算增量[LM-WinThread]。

#### 光标隐藏、停靠与两个硬限制
- **光标隐藏与停靠**：
  - **`ShowCursor(FALSE)` 对跨进程无效**：Microsoft 文档说明 `ShowCursor` 维护的是线程/桌面内部显示计数，只对当前线程拥有的窗口生效[MS-ShowCursor]。
  - **Deskflow 的隐藏技巧**：创建一个 1×1 透明工具窗（`WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW`），给其窗口类绑定一张全透明空白光标（`CreateCursor`：AND 掩码全 `0xFF`、XOR 掩码全 `0x00`），跨屏时把光标停靠到角落或该窗口上[DF-WinComp][DF-WinDesks]。此外，当 Windows 接收端没有插物理鼠标时，系统会自动隐藏鼠标指针，Deskflow 通过开启辅助功能 MouseKeys（`SPI_SETMOUSEKEYS`）强迫系统把软件注入的光标显示出来[DF-WinComp]。
  - **`ClipCursor` 与停靠**：`ClipCursor(&rect)`[MS-ClipCursor] 可在极端情况下把光标钉在 1×1 像素矩形内，但要注意 `ClipCursor` 是全局共享状态，Alt+Tab、全屏游戏或锁屏会随时重置它，且异常退出忘记 `ClipCursor(NULL)` 会让用户鼠标被死锁在 1 像素里——因此更推荐以 `WH_MOUSE_LL` 吞掉事件为主，只在需要视觉隐藏时辅以透明窗。
- **硬限制 1 — `LowLevelHooksTimeout` 静默卸载钩子**：
  - Microsoft 文档明文指出：从 Windows 7 起，如果低级钩子回调耗时超过注册表 `LowLevelHooksTimeout`（默认约 300ms~1000ms），Windows 会直接忽略该次拦截，多次超时后甚至**无任何警告地把钩子静默摘除**[MS-Hook][MS-LLMouse]。
  - **对架构的刚性要求**：Windows 钩子线程必须独立于 Tokio 异步运行时，回调内部**零阻塞、零网络 IO、零慢锁**，只做非阻塞 `try_send` / `PostThreadMessageW` 投递；甚至可以通过定期核对 `GetPhysicalCursorPos()` 检测漏放并按需重挂钩子。
- **硬限制 2 — UAC 提权窗口与 UIPI 隔离**：
  - 在 Windows Vista+ 的用户界面特权隔离（UIPI）下，普通中等完整性（Medium Integrity）进程安装的 `WH_MOUSE_LL` / `WH_KEYBOARD_LL` **在焦点落到管理员窗口（High Integrity，如任务管理器、管理员 PowerShell）时会被系统绕过/无法拦截**，且无法向其 `SendInput`[MS-Hook][MS-SendInput]。
  - 彻底绕过 UIPI 有两种官方路径：① 以管理员权限或 Windows Service（SYSTEM）运行；② 在清单中声明 `uiAccess="true"`——但 Windows 强制要求同时满足**受信任数字证书签名**和**安装在受保护目录（如 `Program Files`）**两个条件[MS-Hook]。对于 UAC 弹出的“安全桌面（Secure Desktop）”和 `Win+L` 锁屏界面，普通用户态进程完全无法触达。EdgeKVM 一期/二期在文档和 UI 中必须向用户明确提示这一限制（普通运行即可日常使用，控制提权窗口需提权运行）。

### 2.2 现代 Linux（Ubuntu GNOME Wayland 主路线 vs `evdev` 兜底）

#### 主路线：`xdg-desktop-portal` `InputCapture` (v2) + `libei`（`ashpd` + `reis`）
在 Ubuntu 24.04 / 26.04 默认的 GNOME Wayland 下，出于安全隔离，普通进程不能直接读取全局鼠标坐标也不能全局抓键。freedesktop 为软件 KVM 专门制定了 **`org.freedesktop.portal.InputCapture`**（搭配 **`libei`** 事件通道），`lan-mouse` 和 `deskflow` 都已将它作为现代 Wayland 的一等公民实现[XDP-IC][LM-EiCap][DF-PortalIC]：

1. **完整工作流**：
   - `CreateSession2()` →（可选挂接剪贴板）→ `Start(capabilities = Keyboard | Pointer, persist_mode = 2, restore_token)`：首次会弹出 GNOME 系统授权框；授予后返回**一次性轮换 `restore_token`**，每次启动保存新 token 即可免弹窗自动恢复[XDP-IC]。
   - `ConnectToEIS()`：拿到一个 Unix Domain Socket 文件描述符，交给纯 Rust 的 `reis` 库以 `ContextType::Receiver` 握手[LM-EiCap]。
   - `GetZones()`：拿到逻辑屏幕矩形集合与 `zone_set` ID。
   - `SetPointerBarriers(barriers, zone_set)`：沿着**共享边**设置水平/垂直触发线。
   - `Enable()`：进入布防态（Enabled）。
2. **放置共享边屏障的三条协议铁律**（规范原文 + Deskflow 踩坑注释）[XDP-IC][DF-PortalIC]：
   - **只能放在所有 Zone 并集的外轮廓上**，严禁放在本机两块相邻屏幕的内接缝上；Deskflow 实测记录，只要有一条屏障误放在内接缝，Mutter 会报错拒绝，且**单条拒绝可能导致整批屏障失效、跨屏完全无法触发**[DF-PortalIC]。
   - **每条屏障必须完全属于单块 Zone**（不能一条线段横跨两块屏幕），横竖屏倒 T 形拼图必须按每块**屏幕**暴露的外边分段生成屏障。
   - **坐标约定含端点**：对于 `(x, y, w, h)` 的 Zone，左边缘为 `(x, y) → (x, y+h-1)`，右边缘为 `(x+w, y) → (x+w, y+h-1)`，上边缘为 `(x, y) → (x+w-1, y)`，下边缘为 `(x, y+h) → (x+w-1, y+h)`[XDP-IC][LM-EiCap]。
3. **跨屏激活、事件转发与归还防回弹**：
   - 当用户鼠标撞上某条屏障时，合成器**自动隐藏/冻结本机光标**，发送 `Activated(activation_id, cursor_position, barrier_id)` 信号，并通过 `libei` Socket 把鼠标相对位移、按键和滚轮直接发给**后台引擎**（注：规范注明快速移动可能让 `cursor_position` 越过边界数十像素，需自行 clamp；另外 KDE Plasma 早期版本可能返回 `barrier_id = 0`，需要像 `lan-mouse` 一样按点到线段最小距离反推触发的边[LM-EiCap]）。
   - 鼠标切回本机时调用 `Release(activation_id, cursor_position)`，**必须把归还坐标向屏内偏移至少 1px**（`lan-mouse` 偏移 `±1px`，Deskflow 偏移 `jumpZoneSize`），否则光标刚好落在屏障线上会立刻再次触发 `Activated` 形成死循环[LM-EiCap][DF-PortalIC]。
4. **GNOME Mutter 已知的 3 个现实限制与规避策略**：
   - **无法由程序主动立刻拉起捕获**：`InputCapture` 规范明确写明“只有合成器能决定何时进入 Active 态，目前没有接口允许应用立即主动激活输入捕获”[XDP-IC]。这意味着在纯 Portal 模式下，**共享边滑出**是原生体验，而“按快捷键把键盘焦点直接切去别台设备”需要靠**焦点屏幕**状态配合或借助 `evdev` 兜底（若只是键盘路由而非光标捕获，或需用户先触发一次）。
   - **`Disable` 后需重建会话**：`lan-mouse` 注释记录了 `xdg-desktop-portal-gnome` / Mutter 的历史 bug——调用 `Disable` 更新屏障后再 `Enable` 可能收不到后续事件，因此当**全局排布**或**本机屏组**发生变化时，最稳妥的做法是关闭旧会话并携带 `restore_token` 重建[LM-EiCap]。
   - **外设热插拔可能杀掉会话**：Mutter 在蓝牙鼠标休眠/断开导致 EI 设备变化（`EiEvent::DeviceRemoved`）时可能直接终止整个捕获会话，`lan-mouse` 通过检测 `XDG_CURRENT_DESKTOP` 包含 `GNOME` 时自动重建会话来兜底[LM-EiCap]。

#### 通用底层兜底：`evdev` (`EVIOCGRAB`) + `uinput`
EdgeKVM 当前已在 `crates/kvm-platform/src/linux.rs` 跑通了该路线，但必须清楚它在**共享边**场景下的硬边界：
- **根本限制**：`/dev/input/event*` 鼠标设备上报的只有硬件**相对位移增量**（`REL_X`、`REL_Y`）[Kernel-Evdev]。内核完全不知道桌面合成器当前光标停在哪个 `(x, y)` 像素，也不知道 `libinput` 的加速曲线、多屏排列和缩放倍率。因此纯 `evdev` **无法独立判断鼠标是否撞上共享边**。
- **定位**：作为无 Portal 环境（纯 TTY、老旧 X11、未实现 `InputCapture` 的精简 Wayland 合成器）或需要强制快捷键抢占时的可靠兜底通道；需要 `input` 用户组权限及 `/dev/uinput` udev 规则。

---

## 三、键鼠注入与防卡键

### 3.1 统一键码基准与跨平台映射坑点

EdgeKVM 已有设计决定在线缆上统一传递 **Linux `evdev` 物理键码（`u16`，定义于 `<linux/input-event-codes.h>`）**[Kernel-Keycodes]，这与 `lan-mouse` 一致，能彻底避开两端键盘布局（如 QWERTY vs AZERTY）和输入法状态不一致带来的乱码问题。但 Linux ↔ Windows 互转硬件扫描码时有 4 个必须显式处理的坑点（参考 Microsoft Keyboard Scan Code 文档与 `lan-mouse/input-event/src/scancode.rs`[LM-Scancode]）：

1. **扩展键前缀 `0xE0` 拆分**：Windows Set 1 扫描码中，方向键、右 Ctrl（`0xE01D`）、右 Alt（`0xE038`）、左右 Win（`0xE05B`/`0xE05C`）、Insert/Delete/Home/End/PgUp/PgDn、小键盘 Enter/斜杠都带 `0xE0` 前缀。捕获侧需检查 `KBDLLHOOKSTRUCT.flags & LLKHF_EXTENDED` 拼回 `0xE000 | scanCode`；注入侧 `SendInput` 必须把 `wScan` 截成低 8 位（`code & 0xFF`）、`wVk = 0`，并同时置位 `KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY`[MS-KeybdInput][LM-WinEmu]。
2. **畸形键特例**：`Pause/Break` 硬件上是 3 字节 `0xE1 0x1D 0x45` 序列，单字节 `wScan` 无法表达；`PrintScreen` 对应 `0xE037`（Linux 下是 `KEY_SYSRQ = 99`）；欧版 102 键（`KEY_102ND = 86` → `0x0056`）和日/韩键位需查表覆盖[LM-Scancode]。
3. **`AltGr` 幽灵 Ctrl 陷阱**：在 Windows 某些欧洲键盘布局下，按下右 Alt（`AltGr`）时系统会先伪造一个 `LeftCtrl` 按下再发 `RightAlt`；Deskflow 在 `MSWindowsKeyState.cpp` 里专门维护了 `s_controlAlt` 过滤逻辑[DF-WinKey]。若直接转发原始钩子键码，可能让对端 Linux 卡住 `Ctrl` 键；建议在 Windows 捕获侧识别扩展右 Alt 伴随的合成 `LeftCtrl`（带特殊扫描码 `0x021D` 或同时间戳虚拟注入）。
4. **锁态键（CapsLock / NumLock）**：按物理键码透传时，若两台**设备**原本 CapsLock 开关相反，按一次就会互相倒挂。一期可先仅透传按键，二期可在焦点切入时按需对比两端锁态或提供“切屏不同步锁态”选项。

### 3.2 Windows `SendInput` 注入细节与避坑

- **键盘不自动连发（极易踩坑）**：Windows `SendInput` 只注入一次按下事件，**操作系统不会像物理键盘驱动那样自动生成长按连发**！而 EdgeKVM 当前 Linux 捕获侧已经主动丢弃了 `evdev` 的 `value == 2`（repeat）事件。这意味着 Linux → Windows 场景下长按退格或方向键会只动一格！解决方案（`lan-mouse` 实战方案）：Windows 注入端维护单个活跃按键的异步连发定时器（如初始延迟 500ms、间隔 32ms，按系统参数 `SPI_GETKEYBOARDDELAY`/`SPI_GETKEYBOARDSPEED` 读取更佳），在收到任意松键、新按键、切屏或断连时立即取消[LM-WinEmu]。
- **UIPI 静默失败与死循环陷阱**：Microsoft 文档明确警告：`SendInput` 被 UIPI 拦截时返回 `0`，**且 `GetLastError()` 不会明确提示是 UIPI 导致的**[MS-SendInput]。特别注意：`lan-mouse` 的 `send_input_safe` 写成 `loop { if SendInput(...) > 0 { break; } }`[LM-WinEmu]，一旦 Windows 焦点落在管理员窗口上就会直接死循环锁死！EdgeKVM **绝对不能无限重试**，返回 `0` 最多重试 1 次或直接记 debug 日志丢弃。
- **鼠标相对位移与跨屏绝对落点**：
  - 相对移动用 `MOUSEEVENTF_MOVE`，但 `MOUSEINPUT.dx/dy` 只收 `i32` 整数，收到来自 Wayland/`libinput` 的浮点位移时必须保留亚像素余数累加器（`motion_remainder`），否则微调光标会被截断丢帧[LM-WinEmu]。
  - 鼠标跨过**共享边**进入 Windows **设备**的瞬间，要把光标精准放到对应边上的入口像素 `(x, y)`，可用 `SetCursorPos(x, y)`，或在 `SetCursorPos` 失败时用 `SendInput` 配合 **`MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`**，把坐标归一化到 `0..=65535` 映射到整个虚拟桌面（切记漏掉 `MOUSEEVENTF_VIRTUALDESK` 会只映射到主屏！）[MS-MouseInput][DF-WinComp]。
  - 滚轮方向：`MOUSEEVENTF_WHEEL` 正值向上、标准一格为 `120`；`MOUSEEVENTF_HWHEEL` 正值向右，需与 Linux `REL_WHEEL_HI_RES` / `libei` `scroll_discrete(120)` 统一符号[LM-WinEmu]。

### 3.3 Linux `libei` (`RemoteDesktop`) vs `uinput` 注入对比

| 维度 | `xdg-desktop-portal` `RemoteDesktop` + `libei` | `/dev/uinput` 虚拟设备 |
| :--- | :--- | :--- |
| **权限要求** | 普通用户态，无需 `input` 组或 root；首次授权弹窗，配 `persist_mode=2` + `restore_token` 后无感恢复[XDP-RD][LM-EiEmu] | 需 `/dev/uinput` 读写权限（udev 规则或 `root`） |
| **坐标与事件能力** | 原生支持相对移动（`motion_relative`）、绝对落点（`motion_absolute`，按 `ei_region` 精确落到共享边入口）、高精滚轮（`scroll` / `scroll_discrete`）、键盘（`key`）；每组事件必须尾随 `device.frame(serial, ts_us)`[LM-EiEmu][DF-EiComp] | 相对鼠标 + 键盘原生支持，内核自动处理键盘长按连发；精准绝对落点需额外声明 `ABS_X`/`ABS_Y` 范围且易受多屏缩放偏移 |
| **隐藏工程坑** | ① 需正确发送 `start_emulating` / `stop_emulating`（Deskflow 空闲时停用以免阻止屏幕休眠 DPMS）[DF-EiComp]；② 非阻塞 Socket 写满返 `WouldBlock` 时必须有独立异步 `flush_task` 与停滞超时（`lan-mouse` 设为 5 秒），防合成器卡死撑爆缓冲[LM-EiEmu] | 必须靠设备名称前缀（如 `"EdgeKVM "`）在 `evdev` 扫描时过滤掉自己，防止自捕获死循环 |

### 3.4 跨平台防卡键统一规则

结合 EdgeKVM 已有的 `KeyGuard` 与**焦点屏幕**切换模型，以下 **5 种事件**都会让底层停止投递后续 `KeyUp` / `ButtonUp`，必须在状态机和平台层双保险立即释放全部已按下键位（并停掉 Windows 软连发定时器）：
1. 鼠标跨出**共享边**或**焦点屏幕**切到另一台**设备**；
2. 网络断连或心跳超时；
3. Linux `libei` 收到 `DevicePaused`、`DeviceRemoved` 或 `InputCapture::Deactivated`（Deskflow 实测注释明确提醒：设备暂停或移除后不会补发松键事件[DF-EiComp]）；
4. Windows 焦点切入 UAC 提权窗口 / 安全桌面，或用户按下 `Win+L` 锁屏（系统拦截锁屏瞬间会吞掉 `L` 和 `Win` 的抬起事件）；
5. 用户触发本地逃生热键（如 `LeftCtrl+LeftAlt+Backspace`）或开启**焦点锁定**。

---

## 四、纯文本剪贴板监听与防回环

EdgeKVM 聚焦纯**文本剪贴板**同步（UTF-8 文本，统一规范换行为 `\n` 在网络上传输，写入 Windows 时再按需转为 `\r\n`），这大幅降低了跨平台复杂度，但在现代 Linux Wayland 上有一个极其关键的现实分叉点必须提前避坑。

### 4.1 Windows 10/11

- **监听机制（不要用旧的 `SetClipboardViewer`）**：
  - 创建一个 `HWND_MESSAGE` 纯消息窗口（专门用于剪贴板监听，不参与 `WM_DISPLAYCHANGE`），调用 `AddClipboardFormatListener(hwnd)` 注册监听，退出时调用 `RemoveClipboardFormatListener(hwnd)`[MS-AddClip][MS-ClipUpd]。
  - 每次系统剪贴板变动，Windows 会向该窗口投递 `WM_CLIPBOARDUPDATE`（完全避免了旧 `SetClipboardViewer` 链表断裂或 `WM_DRAWCLIPBOARD` 无限递归的历史顽疾[DF-WinComp]）。
- **读取与写入实坑**：
  - **全局锁重试**：Windows 剪贴板是系统级全局互斥资源，剪贴板历史、远程桌面或杀软随时可能短暂占用。Deskflow 借鉴 Chromium 的 `ScopedClipboard::Acquire()`，对 `OpenClipboard(hwnd)` 做 **5 次重试、每次间隔 5ms**[DF-WinClip]。
  - **仅处理 `CF_UNICODETEXT`**：读取时用 `IsClipboardFormatAvailable(CF_UNICODETEXT)` + `GetClipboardData(CF_UNICODETEXT)`，以 UTF-16LE 转 UTF-8 并剥离末尾 `\0`；写入时先 `EmptyClipboard()`，再用 `GlobalAlloc(GMEM_MOVEABLE, ...)` 写入 UTF-16LE 文本。
- **防自触发标记（Deskflow 方案）**：
  - 每次由 EdgeKVM 写入远端文本时，在同一次 `EmptyClipboard()` 事务里额外写入一个自定义 1 字节格式：`RegisterClipboardFormatW(L"EdgeKVM Ownership")`[DF-WinClip]。
  - 收到 `WM_CLIPBOARDUPDATE` 时，先调用 `GetClipboardSequenceNumber()` 对比上次已处理序号去重[MS-ClipSeq][DF-WinComp]，再检查 `IsClipboardFormatAvailable(ownership_fmt)`——若存在，说明这正是自己刚刚写入的，直接忽略！

### 4.2 现代 Linux Wayland 的关键现实与 GNOME 破局方案

- **残酷的协议现状**：
  - 标准 Wayland 核心剪贴板协议 `wl_data_device` 把读写权限严格绑定在“当前拥有键盘焦点的窗口”上，无前台窗口的**后台引擎**完全无法读、写或监听剪贴板。
  - 社区为此设计了 wlroots 的 `zwlr_data_control_manager_v1` 以及已进入 `wayland-protocols` staging 的标准协议 **`ext-data-control-v1`**[WL-ExtData]，KDE Plasma、Sway、Hyprland 等合成器均已支持。
  - **但是：GNOME Mutter 长期未实现 `wlr-data-control` 和 `ext-data-control-v1`**（GNOME GitLab 追踪单 `#524` 至今悬而未决，连 Ubuntu 26.04 搭载的 GNOME 50 仍未原生提供该协议）[Mutter-524]。如果 EdgeKVM 只实现 `ext-data-control-v1`，在目标主力环境 Ubuntu 24.04/26.04 GNOME 上剪贴板将完全不可用。
- **Ubuntu GNOME Wayland 的唯一官方可行路径：`org.freedesktop.portal.Clipboard`**：
  - 规范明确规定 `org.freedesktop.portal.Clipboard` **不能独立创建会话**，只能依附在已有的 `RemoteDesktop` 或 `InputCapture` 会话上（在调用 `Start()` 之前先调用 `Clipboard.RequestClipboard(session)`，随后从 `Start()` 返回值检查 `clipboard_enabled`）[XDP-Clip]。
  - **两种宿主会话的致命权限差异**（一定要选对！）：
    - 挂在 **`InputCapture`** 会话上：规范明文限制“仅在输入捕获处于 Active（鼠标已跨出本机）期间才允许访问剪贴板”[XDP-IC][XDP-Clip]——所以 Deskflow 只能在鼠标滑出本机触发 `Activated` 时才顺手捞一次剪贴板[DF-PortalIC]，用户在本地复制后如果不立刻把鼠标划走，剪贴板无法实时同步。
    - 挂在 **`RemoteDesktop`** 会话上：**整个会话存活期间全天候可读写剪贴板**[XDP-RD][XDP-Clip][DF-PortalRD]！由于 EdgeKVM 的每台**设备**地位对等（既要能发也要能收），每台 Ubuntu GNOME **设备**本来就会常驻一个 `RemoteDesktop` 会话用于接收远端键鼠注入——**直接把 `Clipboard` 挂在这个常驻 `RemoteDesktop` 会话上，无需额外弹窗，就能实现全天候无焦点后台纯文本剪贴板同步！**
  - **数据收发与防自触发**：
    - 监听 `SelectionOwnerChanged(session, { mime_types, session_is_owner })`：当 `session_is_owner == true` 时直接忽略（Portal 原生防自触发）[XDP-Clip][DF-PortalRD]；否则若 `mime_types` 包含 `text/plain;charset=utf-8` 或 `text/plain`，调用 `SelectionRead(session, mime)` 拿管道 fd 读出文本（带超时和最大字节上限防阻塞）[DF-PortalClip]。
    - 写入远端文本时：先把 UTF-8 文本缓存在内存，调用 `SetSelection(session, ["text/plain;charset=utf-8", "text/plain"])` 宣称拥有权；当本机有应用按 `Ctrl+V` 时，Portal 发出 `SelectionTransfer(session, mime, serial)`，此时再调用 `SelectionWrite(session, serial)` 拿管道 fd 写出文本，最后**必须**调用 `SelectionWriteDone(session, serial, true/false)` 结束事务[XDP-Clip][DF-PortalClip]。
  - **旧 `restore_token` 陷阱**（Deskflow 实测踩坑）：如果用户之前保存的 `restore_token` 是在未开启剪贴板权限时签发的，重启恢复后 `clipboard_enabled` 会持续为 `false`。Deskflow 的做法是首次检测到 `clipboard_enabled == false` 时丢弃旧 token 重新授权一次，并记录已重试标志避免无限弹窗[DF-PortalRD]。
- **非 GNOME Wayland 与 X11 兜底**：
  - **KDE / Sway / Hyprland**：优先尝试 `ext-data-control-v1`（回退 `zwlr_data_control_manager_v1`），其事件模型（`data_offer` + `selection` + `receive(mime, fd)` / `create_data_source` + `set_selection` + `send(mime, fd)`）与 Portal Clipboard 高度同构[WL-ExtData]，可共用同一套纯文本适配器。
  - **X11 兜底**：仅监听 `CLIPBOARD` 选区（明确忽略鼠标划选即覆盖的 `PRIMARY` 选区，以免划词冲掉 Windows 剪贴板）。通过 `XFixesSelectSelectionInput(display, win, CLIPBOARD, XFixesSetSelectionOwnerNotifyMask)` 接收变更通知，无需定时轮询；通过 `XSetSelectionOwner` 持有选区并响应 `SelectionRequest`（大文本需支持 ICCCM `INCR` 分块传输）[DF-XClip]。

### 4.3 跨设备防 A → B → A 无限回环设计

Deskflow / Input Leap 经过二十年实战总结出两层防回环防线[DF-Server][DF-WinComp][DF-PortalRD]，可以直接改造适配 EdgeKVM 的无中心对等**信任设备群**：

1. **第一道防线：本机平台层屏蔽“自己刚写入的变更”**
   - Windows：`EdgeKVM Ownership` 自定义剪贴板格式 + `GetClipboardSequenceNumber()`；
   - Linux Portal：`SelectionOwnerChanged` 的 `session_is_owner == true`；
   - Linux `ext-data-control` / X11：判断当前选区是否仍由本进程 `source` / `window` 持有。
2. **第二道防线：跨设备协议层内容哈希 + 来源抑制（专治第三方剪贴板工具）**
   - **为什么光靠第一道防线不够**：很多 Windows/Linux 用户开了系统剪贴板历史（Win+V）、Ditto、CopyQ 或 KDE Klipper。当 EdgeKVM 在设备 B 写入剪贴板后，这些工具可能会立刻读取并“重新写回”剪贴板以标准化格式——此时剪贴板拥有者变成了第三方工具，`EdgeKVM Ownership` / `session_is_owner` 标记全部丢失，如果没有第二道防线，设备 B 就会误以为用户新复制了内容并反推回设备 A，触发 A → B → A 风暴。
   - **彻底封死方案**：
     - 线缆消息携带 `(origin_device_id, clipboard_seq, utf8_sha256, utf8_text)`，文本统一规整为 LF（`\n`）后再算 SHA-256，并设单次最大字节限制（建议默认 `1 MiB` 或可配上限 `4 MiB`）。
     - 每台**设备**内存记住 `last_synced_hash`（最近一次发出或从远端应用成功的文本哈希）：
       - 收到远端广播时：若 `utf8_sha256 == last_synced_hash`，直接忽略，不触碰本机系统剪贴板（对齐 Deskflow `Server::onClipboardChanged` 的 `data == m_clipboardData` 检查[DF-Server]）；
       - 本地监听到变更并读出文本后：先规整换行算哈希，若 `local_hash == last_synced_hash`，直接丢弃不广播；
       - 叠加 `50ms` 本地去抖（合并连续多次复制或应用写入多格式触发的抖动事件）。

---

## 五、对 EdgeKVM `kvm-platform` 抽象层的落地建议

结合现有 [`crates/kvm-platform/src/lib.rs`](../../crates/kvm-platform/src/lib.rs) 的 `InputCapture` 与 `InputEmulation` Trait，建议后续演进时将平台能力拆为 **4 个正交 Trait**，确保纯逻辑层（**全局排布**计算、**共享边**匹配、**焦点屏幕**状态机、`KeyGuard`、剪贴板防回环）完全脱离操作系统可单测：

1. **`DisplayTopologyProvider`**：提供 `current_group() -> DeviceDisplayGroup`（每块**屏幕**含 `id`、物理/逻辑矩形、`scale`、`is_primary`）及 `changed()` 异步变更通知。
   - Windows：PMv2 + `EnumDisplayMonitors` + `GetDpiForMonitor` + 不可见顶层窗 `WM_DISPLAYCHANGE`/`WM_DPICHANGED`。
   - Linux GNOME Wayland：`InputCapture::GetZones`（主）+ `org.gnome.Mutter.DisplayConfig`（补充元数据）。
2. **`EdgeInputCapture`（升级现有 `InputCapture`）**：支持 `set_barriers(&[EdgeBarrier])`、返回“跨过某条**共享边**激活事件 + 入口归一化坐标”、输入事件流、以及 `release(exit_point)`（自动内置 `≥1px` 防回弹偏移）。
   - Windows：独立消息线程（`WH_MOUSE_LL` + `WH_KEYBOARD_LL` + `WM_INPUT` Raw Input + `LLKHF_INJECTED` 放行）。
   - Linux 主路径：`ashpd` (`InputCapture` v2) + `reis` (`libei` Receiver)；兜底路径：保留现有 `evdev`（仅快捷键切屏）。
3. **`InputEmulation`（扩展绝对落点与重置）**：在现有 `inject(InputEvent)` 外补 `move_absolute(screen_id, x, y)`（用于鼠标跨过**共享边**进入目标机时的精准入口落点）与 `release_all_held()`（防卡键复位）。
   - Windows：`SendInput` 扫描码注入 + 亚像素累加 + 软连发定时器 + UIPI 非死循环容错。
   - Linux 主路径：`ashpd` (`RemoteDesktop` v2) + `reis` (`libei` Sender + 异步写背压)；兜底路径：保留现有 `uinput`。
4. **`TextClipboardBackend`**：仅暴露 `next_local_text() -> String` 与 `set_local_text(text: &str)`，内部封装单机自触发屏蔽；防跨设备回环的 SHA-256 校验与去抖放在平台无关的 `kvm-daemon` 纯逻辑层。
   - Windows：`HWND_MESSAGE` + `AddClipboardFormatListener` + `CF_UNICODETEXT` + `OpenClipboard` 重试 + `EdgeKVM Ownership` 标记。
   - Linux GNOME Wayland：复用常驻 `RemoteDesktop` 会话挂接 `org.freedesktop.portal.Clipboard`；非 GNOME Wayland 扩展 `ext-data-control-v1` / `zwlr_data_control_manager_v1`；X11 兜底 `XFixes`。

---

## 一手参考来源

- [MS-EnumMon] Microsoft Learn — `EnumDisplayMonitors`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-enumdisplaymonitors
- [MS-MonInfo] Microsoft Learn — `GetMonitorInfoW`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getmonitorinfow
- [MS-GetDpi] Microsoft Learn — `GetDpiForMonitor`: https://learn.microsoft.com/en-us/windows/win32/api/shellscalingapi/nf-shellscalingapi-getdpiformonitor
- [MS-PMv2] Microsoft Learn — `SetProcessDpiAwarenessContext`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setprocessdpiawarenesscontext
- [MS-HighDPI] Microsoft Learn — High DPI Desktop Application Development on Windows: https://learn.microsoft.com/en-us/windows/win32/hidpi/high-dpi-desktop-application-development-on-windows
- [MS-VirtScreen] Microsoft Learn — The Virtual Screen: https://learn.microsoft.com/en-us/windows/win32/gdi/the-virtual-screen
- [MS-DispChange] Microsoft Learn — `WM_DISPLAYCHANGE`: https://learn.microsoft.com/en-us/windows/win32/gdi/wm-displaychange
- [MS-MsgOnly] Microsoft Learn — Window Features (Message-Only Windows): https://learn.microsoft.com/en-us/windows/win32/winmsg/window-features#message-only-windows
- [MS-Hook] Microsoft Learn — `SetWindowsHookExW`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowshookexw
- [MS-LLMouse] Microsoft Learn — `LowLevelMouseProc`: https://learn.microsoft.com/en-us/windows/win32/winmsg/lowlevelmouseproc
- [MS-RawInput] Microsoft Learn — `RegisterRawInputDevices`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-registerrawinputdevices
- [MS-SendInput] Microsoft Learn — `SendInput`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput
- [MS-KeybdInput] Microsoft Learn — `KEYBDINPUT`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-keybdinput
- [MS-MouseInput] Microsoft Learn — `MOUSEINPUT`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-mouseinput
- [MS-ShowCursor] Microsoft Learn — `ShowCursor`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-showcursor
- [MS-ClipCursor] Microsoft Learn — `ClipCursor`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-clipcursor
- [MS-AddClip] Microsoft Learn — `AddClipboardFormatListener`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-addclipboardformatlistener
- [MS-ClipUpd] Microsoft Learn — `WM_CLIPBOARDUPDATE`: https://learn.microsoft.com/en-us/windows/win32/dataxchg/wm-clipboardupdate
- [MS-ClipSeq] Microsoft Learn — `GetClipboardSequenceNumber`: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getclipboardsequencenumber
- [XDP-IC] freedesktop `xdg-desktop-portal` — `org.freedesktop.portal.InputCapture.xml`: https://github.com/flatpak/xdg-desktop-portal/blob/main/data/org.freedesktop.portal.InputCapture.xml
- [XDP-RD] freedesktop `xdg-desktop-portal` — `org.freedesktop.portal.RemoteDesktop.xml`: https://github.com/flatpak/xdg-desktop-portal/blob/main/data/org.freedesktop.portal.RemoteDesktop.xml
- [XDP-Clip] freedesktop `xdg-desktop-portal` — `org.freedesktop.portal.Clipboard.xml`: https://github.com/flatpak/xdg-desktop-portal/blob/main/data/org.freedesktop.portal.Clipboard.xml
- [Mutter-DC] GNOME Mutter — `org.gnome.Mutter.DisplayConfig.xml`: https://gitlab.gnome.org/GNOME/mutter/-/blob/main/data/dbus-interfaces/org.gnome.Mutter.DisplayConfig.xml
- [Mutter-524] GNOME Mutter Issue `#524` (wlr-data-control / ext-data-control): https://gitlab.gnome.org/GNOME/mutter/-/issues/524
- [WL-XdgOut] Wayland Protocols — `xdg-output-unstable-v1.xml`: https://gitlab.freedesktop.org/wayland/wayland-protocols/-/blob/main/unstable/xdg-output/xdg-output-unstable-v1.xml
- [WL-ExtData] Wayland Protocols — `ext-data-control-v1.xml`: https://gitlab.freedesktop.org/wayland/wayland-protocols/-/blob/main/staging/ext-data-control/ext-data-control-v1.xml
- [Kernel-Evdev] Linux Kernel Docs — Input Subsystem (`evdev` / `uinput`): https://docs.kernel.org/input/uinput.html
- [Kernel-Keycodes] Linux Kernel UAPI — `input-event-codes.h`: https://github.com/torvalds/linux/blob/master/include/uapi/linux/input-event-codes.h
- [Kernel-DRM] Linux Kernel Docs — DRM/KMS Internals: https://docs.kernel.org/gpu/drm-kms.html
- [LM-WinThread] `feschber/lan-mouse` — `input-capture/src/windows/event_thread.rs`: https://github.com/feschber/lan-mouse/blob/main/input-capture/src/windows/event_thread.rs
- [LM-DispUtil] `feschber/lan-mouse` — `input-capture/src/windows/display_util.rs`: https://github.com/feschber/lan-mouse/blob/main/input-capture/src/windows/display_util.rs
- [LM-WinEmu] `feschber/lan-mouse` — `input-emulation/src/windows.rs`: https://github.com/feschber/lan-mouse/blob/main/input-emulation/src/windows.rs
- [LM-EiCap] `feschber/lan-mouse` — `input-capture/src/libei.rs`: https://github.com/feschber/lan-mouse/blob/main/input-capture/src/libei.rs
- [LM-EiEmu] `feschber/lan-mouse` — `input-emulation/src/libei.rs`: https://github.com/feschber/lan-mouse/blob/main/input-emulation/src/libei.rs
- [LM-Scancode] `feschber/lan-mouse` — `input-event/src/scancode.rs`: https://github.com/feschber/lan-mouse/blob/main/input-event/src/scancode.rs
- [DF-WinComp] `deskflow/deskflow` — `src/lib/platform/MSWindowsComputer.cpp`: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/MSWindowsComputer.cpp
- [DF-WinHook] `deskflow/deskflow` — `src/lib/platform/MSWindowsHook.cpp`: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/MSWindowsHook.cpp
- [DF-WinDesks] `deskflow/deskflow` — `src/lib/platform/MSWindowsDesks.cpp`: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/MSWindowsDesks.cpp
- [DF-WinKey] `deskflow/deskflow` — `src/lib/platform/MSWindowsKeyState.cpp`: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/MSWindowsKeyState.cpp
- [DF-WinClip] `deskflow/deskflow`（承袭自 `input-leap/input-leap`）— `src/lib/platform/MSWindowsClipboard.cpp`: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/MSWindowsClipboard.cpp
- [DF-PortalIC] `deskflow/deskflow` — `src/lib/platform/PortalInputCapture.cpp`: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/PortalInputCapture.cpp
- [DF-PortalRD] `deskflow/deskflow` — `src/lib/platform/PortalRemoteDesktop.cpp`: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/PortalRemoteDesktop.cpp
- [DF-PortalClip] `deskflow/deskflow` — `src/lib/platform/PortalClipboard.cpp`: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/PortalClipboard.cpp
- [DF-EiComp] `deskflow/deskflow` — `src/lib/platform/EiComputer.cpp`: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/EiComputer.cpp
- [DF-XClip] `deskflow/deskflow` — `src/lib/platform/XWindowsClipboard.cpp`: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/XWindowsClipboard.cpp
- [DF-Server] `deskflow/deskflow` — `src/lib/server/Server.cpp`: https://github.com/deskflow/deskflow/blob/master/src/lib/server/Server.cpp

[MS-EnumMon]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-enumdisplaymonitors
[MS-MonInfo]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getmonitorinfow
[MS-GetDpi]: https://learn.microsoft.com/en-us/windows/win32/api/shellscalingapi/nf-shellscalingapi-getdpiformonitor
[MS-PMv2]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setprocessdpiawarenesscontext
[MS-HighDPI]: https://learn.microsoft.com/en-us/windows/win32/hidpi/high-dpi-desktop-application-development-on-windows
[MS-VirtScreen]: https://learn.microsoft.com/en-us/windows/win32/gdi/the-virtual-screen
[MS-DispChange]: https://learn.microsoft.com/en-us/windows/win32/gdi/wm-displaychange
[MS-MsgOnly]: https://learn.microsoft.com/en-us/windows/win32/winmsg/window-features#message-only-windows
[MS-Hook]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowshookexw
[MS-LLMouse]: https://learn.microsoft.com/en-us/windows/win32/winmsg/lowlevelmouseproc
[MS-RawInput]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-registerrawinputdevices
[MS-SendInput]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput
[MS-KeybdInput]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-keybdinput
[MS-MouseInput]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-mouseinput
[MS-ShowCursor]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-showcursor
[MS-ClipCursor]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-clipcursor
[MS-AddClip]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-addclipboardformatlistener
[MS-ClipUpd]: https://learn.microsoft.com/en-us/windows/win32/dataxchg/wm-clipboardupdate
[MS-ClipSeq]: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getclipboardsequencenumber
[XDP-IC]: https://github.com/flatpak/xdg-desktop-portal/blob/main/data/org.freedesktop.portal.InputCapture.xml
[XDP-RD]: https://github.com/flatpak/xdg-desktop-portal/blob/main/data/org.freedesktop.portal.RemoteDesktop.xml
[XDP-Clip]: https://github.com/flatpak/xdg-desktop-portal/blob/main/data/org.freedesktop.portal.Clipboard.xml
[Mutter-DC]: https://gitlab.gnome.org/GNOME/mutter/-/blob/main/data/dbus-interfaces/org.gnome.Mutter.DisplayConfig.xml
[Mutter-524]: https://gitlab.gnome.org/GNOME/mutter/-/issues/524
[WL-XdgOut]: https://gitlab.freedesktop.org/wayland/wayland-protocols/-/blob/main/unstable/xdg-output/xdg-output-unstable-v1.xml
[WL-ExtData]: https://gitlab.freedesktop.org/wayland/wayland-protocols/-/blob/main/staging/ext-data-control/ext-data-control-v1.xml
[Kernel-Evdev]: https://docs.kernel.org/input/uinput.html
[Kernel-Keycodes]: https://github.com/torvalds/linux/blob/master/include/uapi/linux/input-event-codes.h
[Kernel-DRM]: https://docs.kernel.org/gpu/drm-kms.html
[LM-WinThread]: https://github.com/feschber/lan-mouse/blob/main/input-capture/src/windows/event_thread.rs
[LM-DispUtil]: https://github.com/feschber/lan-mouse/blob/main/input-capture/src/windows/display_util.rs
[LM-WinEmu]: https://github.com/feschber/lan-mouse/blob/main/input-emulation/src/windows.rs
[LM-EiCap]: https://github.com/feschber/lan-mouse/blob/main/input-capture/src/libei.rs
[LM-EiEmu]: https://github.com/feschber/lan-mouse/blob/main/input-emulation/src/libei.rs
[LM-Scancode]: https://github.com/feschber/lan-mouse/blob/main/input-event/src/scancode.rs
[DF-WinComp]: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/MSWindowsComputer.cpp
[DF-WinHook]: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/MSWindowsHook.cpp
[DF-WinDesks]: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/MSWindowsDesks.cpp
[DF-WinKey]: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/MSWindowsKeyState.cpp
[DF-WinClip]: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/MSWindowsClipboard.cpp
[DF-PortalIC]: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/PortalInputCapture.cpp
[DF-PortalRD]: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/PortalRemoteDesktop.cpp
[DF-PortalClip]: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/PortalClipboard.cpp
[DF-EiComp]: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/EiComputer.cpp
[DF-XClip]: https://github.com/deskflow/deskflow/blob/master/src/lib/platform/XWindowsClipboard.cpp
[DF-Server]: https://github.com/deskflow/deskflow/blob/master/src/lib/server/Server.cpp
