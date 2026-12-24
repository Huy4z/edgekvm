//! 防火墙自检提示与 Linux ufw / firewalld、Windows 专用网络 PowerShell 放行模板。
//!
//! 所有模板只放行 LAN/专用网络上的 EdgeKVM TCP 24800 与 UDP 42421，避免把端口暴露到公用网络。

pub const TCP_PORT: u16 = 24_800;
pub const UDP_DISCOVERY_PORT: u16 = 42_421;

/// 防火墙自检失败时返回给**控制界面**的引导文案。
pub const FIREWALL_GUIDANCE: &str = "本机防火墙可能阻止发现：请仅在专用网络（Windows 专用/Private 配置文件、Linux home/private 区域）放行 EdgeKVM TCP 24800 与 UDP 42421；运行 `edgekvm firewall --print` 查看 ufw/firewalld/PowerShell 放行命令";

pub const LINUX_UFW_TEMPLATE: &str = include_str!("../../../scripts/firewall/linux-ufw.sh");
pub const LINUX_FIREWALLD_TEMPLATE: &str = include_str!("../../../scripts/firewall/linux-firewalld.sh");
pub const WINDOWS_FIREWALL_PS1: &str = include_str!("../../../scripts/firewall/windows-private-firewall.ps1");

pub const fn tcp_port() -> u16 {
    TCP_PORT
}

pub const fn udp_discovery_port() -> u16 {
    UDP_DISCOVERY_PORT
}

/// 生成 `edgekvm firewall --print` 的完整输出：三个平台模板一次给全，方便复制运行。
pub fn firewall_print_text() -> String {
    format!(
        "EdgeKVM firewall allow templates (LAN/private networks only)\n\
         Ports: TCP {tcp_port} (peer-group control/data), UDP {udp} (LAN discovery)\n\
         Never add an unrestricted/public rule.\n\n\
         === Linux ufw (scripts/firewall/linux-ufw.sh) ===\n\
         {ufw}\n\
         === Linux firewalld (scripts/firewall/linux-firewalld.sh) ===\n\
         {firewalld}\n\
         === Windows PowerShell, Private profile only (scripts/firewall/windows-private-firewall.ps1) ===\n\
         {windows}\n",
        tcp_port = TCP_PORT,
        udp = UDP_DISCOVERY_PORT,
        ufw = LINUX_UFW_TEMPLATE.trim_end(),
        firewalld = LINUX_FIREWALLD_TEMPLATE.trim_end(),
        windows = WINDOWS_FIREWALL_PS1.trim_end(),
    )
}

/// 当前平台的一行式摘要（未加 `--print` 时给用户最直接的下一步）。
pub fn firewall_summary_for(target_os: &str) -> String {
    let mut out = String::new();
    out.push_str(FIREWALL_GUIDANCE);
    out.push_str("\n\n");
    match target_os {
        "windows" => {
            out.push_str("Windows PowerShell（仅 Private 配置文件）:\n");
            out.push_str(WINDOWS_FIREWALL_PS1.trim_end());
            out.push('\n');
        }
        _ => {
            out.push_str("Linux ufw:\n");
            out.push_str(LINUX_UFW_TEMPLATE.trim_end());
            out.push_str("\n\nLinux firewalld:\n");
            out.push_str(LINUX_FIREWALLD_TEMPLATE.trim_end());
            out.push('\n');
        }
    }
    out.push_str("\nRun `edgekvm firewall --print` to print every platform template.\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_mentions_private_profile_and_print_hint() {
        let linux = firewall_summary_for("linux");
        assert!(linux.contains("ufw"));
        assert!(linux.contains("firewall-cmd"));
        assert!(linux.contains("edgekvm firewall --print"));
        let windows = firewall_summary_for("windows");
        assert!(windows.contains("New-NetFirewallRule"));
        assert!(windows.contains("-Profile Private"));
    }
}
