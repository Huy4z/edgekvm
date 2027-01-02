//! Ubuntu GNOME Wayland 免特权平台适配（门户 + libei）与 Linux 兜底自动选择。
//!
//! 纯逻辑部分（外轮廓共享边规划、Mutter 屏组解析、抓取恢复/输入翻译、剪贴板防回环）
//! 在所有平台编译并可直接单元测试；依赖 D-Bus / EIS 的适配器仅在 Linux 上编译。

pub mod capture_logic;
pub mod clipboard_logic;
pub mod edge_portal_planner;
pub mod injector_logic;
pub mod mutter;

#[cfg(target_os = "linux")]
pub mod auto;
#[cfg(target_os = "linux")]
pub mod capture;
#[cfg(target_os = "linux")]
mod capture_actor;
#[cfg(target_os = "linux")]
pub mod clipboard;
#[cfg(target_os = "linux")]
pub mod display;
#[cfg(target_os = "linux")]
pub mod eis;
#[cfg(target_os = "linux")]
pub mod eis_sender;
#[cfg(target_os = "linux")]
pub mod injector;
#[cfg(target_os = "linux")]
pub mod input_capture;
#[cfg(target_os = "linux")]
pub mod portal;
#[cfg(target_os = "linux")]
pub mod session;
