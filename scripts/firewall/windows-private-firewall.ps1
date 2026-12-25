# EdgeKVM LAN firewall rules for Windows Defender Firewall.
# Both rules are inbound allow rules scoped strictly to the Private network
# profile and LocalSubnet; never widen them to other network profiles.
$ErrorActionPreference = 'Stop'

$ruleNames = @('EdgeKVM TCP 24800', 'EdgeKVM UDP 42421')
foreach ($name in $ruleNames) {
  if (Get-NetFirewallRule -DisplayName $name -ErrorAction SilentlyContinue) {
    Remove-NetFirewallRule -DisplayName $name
  }
}

New-NetFirewallRule -DisplayName 'EdgeKVM TCP 24800' -Direction Inbound -Action Allow -Profile Private -Protocol TCP -LocalPort 24800 -RemoteAddress LocalSubnet
New-NetFirewallRule -DisplayName 'EdgeKVM UDP 42421' -Direction Inbound -Action Allow -Profile Private -Protocol UDP -LocalPort 42421 -RemoteAddress LocalSubnet

Get-NetFirewallRule -DisplayName $ruleNames | Get-NetFirewallPortFilter
