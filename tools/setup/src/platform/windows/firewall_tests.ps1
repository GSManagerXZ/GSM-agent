[Console]::OutputEncoding = [Text.Encoding]::UTF8
if (Get-Module NetSecurity) { throw '测试环境不能包含真实 NetSecurity 模块' }
$writes = 0
$profile = @(
    @{ Name='Public'; Enabled='False'; AllowInboundRules='True'; AllowLocalFirewallRules='True' }
    @{ Name='Domain'; Enabled='False'; AllowInboundRules='True'; AllowLocalFirewallRules='True' }
    @{ Name='Private'; Enabled='False'; AllowInboundRules='True'; AllowLocalFirewallRules='NotConfigured' }
)
function Get-NetFirewallProfile($PolicyStore) {
    if ($PolicyStore -ne 'ActiveStore') { throw '未检查有效配置' }
    $script:profile
}
function Get-NetFirewallRule($PolicyStore, $Name, [switch]$TracePolicyStore) {
    if (($PolicyStore -eq 'ActiveStore') -ne $TracePolicyStore.IsPresent) { throw '策略来源追踪范围错误' }
    if ($PolicyStore -eq 'ActiveStore' -and $script:hidden) { return }
    @{ Name = $env:GSM_RULE + '-other' }
    if ($script:stored) {
        $result = $script:stored.Clone()
        if ($TracePolicyStore) { $result.PolicyStoreSourceType = $script:sourceType }
        $result
    }
}
function Get-NetFirewallApplicationFilter($AssociatedNetFirewallRule) { $AssociatedNetFirewallRule }
function Get-NetFirewallPortFilter($AssociatedNetFirewallRule) { $AssociatedNetFirewallRule }
function Get-NetFirewallAddressFilter($AssociatedNetFirewallRule) { $AssociatedNetFirewallRule }
function Get-NetFirewallInterfaceFilter($AssociatedNetFirewallRule) { $AssociatedNetFirewallRule }
function Get-NetFirewallInterfaceTypeFilter($AssociatedNetFirewallRule) { $AssociatedNetFirewallRule }
function Get-NetFirewallServiceFilter($AssociatedNetFirewallRule) { $AssociatedNetFirewallRule }
function New-NetFirewallRule($Name,$DisplayName,$Description,$PolicyStore,$Program,$Protocol,$Profile,$Enabled,$Direction,$Action,$LocalAddress,$LocalPort,$EdgeTraversalPolicy,$Confirm) {
    if ($PolicyStore -ne 'PersistentStore' -or $Name -cne $env:GSM_RULE -or $script:stored) { throw '新增目标错误' }
    $script:writes++
    $script:stored = @{
        Name=$Name; DisplayName=$DisplayName; Description=$Description; Program=$Program; Protocol=$Protocol
        Profile=$Profile; Enabled=$Enabled; Direction=$Direction; Action=$Action; EdgeTraversalPolicy=$EdgeTraversalPolicy
        LocalAddress=$LocalAddress; LocalPort=$LocalPort; RemoteAddress='Any'; RemotePort='Any'; InterfaceAlias='Any'
        EnforcementStatus='Enforced'; PrimaryStatus='OK'; Service='Any'; InterfaceType='Any'
    }
    if ($script:race) {
        $script:race.Written.Set()
        if (!$script:race.Changed.Wait(5000)) { throw '未等到策略变化' }
    }
}
function Set-NetFirewallRule($Name,$Description,$PolicyStore,$Profile,$LocalAddress,$LocalPort,$Confirm) {
    if ($PolicyStore -ne 'PersistentStore' -or $Name -cne $env:GSM_RULE -or !$script:stored) { throw '更新目标错误' }
    $script:writes++
    $script:stored.Description = $Description
    $script:stored.Profile = $Profile
    $script:stored.LocalAddress = $LocalAddress
    $script:stored.LocalPort = $LocalPort
}
function Remove-NetFirewallRule($Name,$PolicyStore,$Confirm) {
    if ($PolicyStore -ne 'PersistentStore' -or $Name -cne $env:GSM_RULE -or !$script:stored) { throw '撤销目标错误' }
    $script:writes++
    $script:stored = $null
}
function Check($code,$count) {
    $actual = Invoke-GsmFirewall
    if ($actual -ne $code -or $writes -ne $count) { throw ('预期 {0}/{1}，收到 {2}/{3}' -f $code,$count,$actual,$writes) }
}
$sourceType = 'Local'
Check 13 0
$profile[2].Enabled = 'True'
Check 10 0
$env:GSM_WRITE = '1'
Check 11 1
Check 11 1
if ($stored.Profile -ne 2 -or $stored.LocalAddress -ne '192.0.2.4' -or $stored.LocalPort -ne '7822') { throw '新规则范围错误' }
$sourceType = 'GroupPolicy'
Check 22 1
$sourceType = $null
Check 22 1
$sourceType = 'Local'
$stored.Package = 'other'
Check 22 1
$stored.Package = 'Any'
$stored.Service = 'other'
Check 22 1
$stored.Service = 'Any'
$stored.EnforcementStatus = 'ProfileInactive'
Check 15 1
$stored.EnforcementStatus = @('ProfileInactive','Enforced')
Check 11 1
$stored.EnforcementStatus = @('Enforced','ProfileInactive')
Check 11 1
$stored.EnforcementStatus = @('Full','InactiveProfile')
Check 11 1
$stored.EnforcementStatus = @('ProfileInactive','InactiveProfile')
Check 15 1
$stored.EnforcementStatus = @('Enforced','DisabledInProfile','ProfileInactive')
Check 24 1
$stored.EnforcementStatus = @('Unknown','Full')
Check 24 1
$stored.EnforcementStatus = @('Enforced','')
Check 24 1
$stored.EnforcementStatus = @('Enforced',$null)
Check 24 1
$stored.EnforcementStatus = @()
Check 24 1
$stored.EnforcementStatus = $null
Check 24 1
$stored.EnforcementStatus = 'DisabledInProfile'
Check 24 1
$stored.EnforcementStatus = 'Full'
$stored.Program = 'other.exe'
Check 22 1
$stored.Program = $env:GSM_PROGRAM
$stored.InterfaceAlias = 'Ethernet'
Check 22 1
$stored.InterfaceAlias = 'Any'
$profile[0].Enabled = 'True'
$env:GSM_PORT = '7823'
$env:GSM_ADDRESS = 'Any'
$env:GSM_SYNC = '1'
Check 11 2
if ($stored.Profile -ne 6 -or $stored.LocalPort -ne '7823') { throw '旧规则未更新' }
$hidden = $true
Check 24 2
$hidden = $false
$profile[0].AllowLocalFirewallRules = 'False'
Check 25 3
if ($stored.Profile -ne 2) { throw '未排除策略禁止的配置' }
$profile[0].Enabled = $profile[2].Enabled = 'False'
Check 13 4
$profile[2].Enabled = 'True'
Check 14 4
$env:GSM_SYNC = '0'
Check 11 5
$env:GSM_PORT = $null
$stored.Description = '管理员规则'
Check 22 5
$stored.Description = $env:GSM_RULE + ';TCP;Any;7823;2'
Check 12 6
Check 12 6
# 另一运行空间在写入和读回之间变更有效策略，不能把旧范围报为已生效。
$env:GSM_PORT = '7823'
$race = @{ Written=[Threading.ManualResetEventSlim]::new(); Changed=[Threading.ManualResetEventSlim]::new(); Profile=$profile[2] }
$worker = [powershell]::Create()
try {
    $null = $worker.AddScript({ param($r)
        if (!$r.Written.Wait(5000)) { throw '未等到新增规则' }
        $r.Profile.Enabled = 'False'
        $r.Changed.Set()
    }).AddArgument($race)
    $task = $worker.BeginInvoke()
    Check 24 7
    $null = $worker.EndInvoke($task)
    if ($worker.HadErrors -or $profile[2].Enabled -ne 'False') { throw '交错测试未执行' }
} finally {
    $worker.Dispose()
    $race.Changed.Dispose()
    $race.Written.Dispose()
}
[Console]::WriteLine('OK')
