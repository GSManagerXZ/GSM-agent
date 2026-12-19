# 仅随安装器编译。所有输入均为数据，不从安装目录加载代码。
function Get-GsmProfiles {
    $bits = @{ Domain = 1; Private = 2; Public = 4 }
    $seen = $allowed = $blocked = 0
    foreach ($p in (Get-NetFirewallProfile -PolicyStore ActiveStore)) {
        $bit = $bits[$p.Name]
        if (!$bit -or ($seen -band $bit)) { throw '配置文件不完整或重复' }
        $seen = $seen -bor $bit
        if ([string]$p.Enabled -eq 'False') { continue }
        if ([string]$p.Enabled -ne 'True') { throw '无法确认防火墙状态' }
        foreach ($setting in @($p.AllowLocalFirewallRules, $p.AllowInboundRules)) {
            if ([string]$setting -notin 'True','False','NotConfigured') { throw '无法确认入站策略' }
            if ([string]$setting -eq 'False') { $blocked = $blocked -bor $bit }
        }
        if (!($blocked -band $bit)) { $allowed = $allowed -bor $bit }
    }
    if ($seen -ne 7) { throw '缺少防火墙配置文件' }
    return @{ Allowed = $allowed; Blocked = $blocked }
}

function Get-GsmRule($store) {
    # 带通配符只读查询允许零结果；写入始终使用计算所得的精确名称。
    $query = @{ PolicyStore = $store; Name = $name + '*' }
    # 固定本地存储不提供来源；只在合并后的有效策略中追踪并核对来源。
    if ($store -eq 'ActiveStore') { $query.TracePolicyStore = $true }
    $found = @(Get-NetFirewallRule @query | Where-Object { $_.Name -eq $name })
    if (!$found.Count) { return }
    if ($found.Count -ne 1) { throw [IO.InvalidDataException]::new('重复的规则标识') }
    $r = $found[0]
    $app = Get-NetFirewallApplicationFilter -AssociatedNetFirewallRule $r
    $tcp = Get-NetFirewallPortFilter -AssociatedNetFirewallRule $r
    $addr = Get-NetFirewallAddressFilter -AssociatedNetFirewallRule $r
    $service = Get-NetFirewallServiceFilter -AssociatedNetFirewallRule $r
    $iface = Get-NetFirewallInterfaceFilter -AssociatedNetFirewallRule $r
    $type = Get-NetFirewallInterfaceTypeFilter -AssociatedNetFirewallRule $r
    $mask = [int]$r.Profile
    if ($mask -eq 0) { $mask = 7 }
    $ip = $addr.LocalAddress -join ','
    if ($ip -eq '0.0.0.0-255.255.255.255') { $ip = '0.0.0.0/0' }
    if ($ip -notin 'Any','0.0.0.0/0') {
        if ($ip -match '^([0-9.]+)/32$' -or $ip -match '^([0-9a-f:]*:[0-9a-f:]+)/128$') { $ip = $Matches[1] }
        $ip = ([ipaddress]$ip).ToString()
    }
    $port = $tcp.LocalPort -join ','
    $stamp = '{0};TCP;{1};{2};{3}' -f $name,$ip,$port,$mask
    if ($r.DisplayName -cne $display -or $r.Description -cne $stamp -or
        [string]$r.Enabled -ne 'True' -or [string]$r.Direction -ne 'Inbound' -or
        [string]$r.Action -ne 'Allow' -or [string]$r.EdgeTraversalPolicy -ne 'Block' -or
        ($store -eq 'ActiveStore' -and [string]$r.PolicyStoreSourceType -ne 'Local') -or $null -eq $r.Profile -or
        [string]$app.Package -notin '','Any' -or [string]$service.Service -ne 'Any' -or
        ($iface.InterfaceAlias -join ',') -ne 'Any' -or [string]$type.InterfaceType -ne 'Any' -or
        ($app.Program -join ',') -ne $env:GSM_PROGRAM -or [string]$tcp.Protocol -notin 'TCP','6' -or
        ($tcp.RemotePort -join ',') -ne 'Any' -or ($addr.RemoteAddress -join ',') -ne 'Any') {
        throw [IO.InvalidDataException]::new('非本部署规则或已被手动修改')
    }
    return $r
}

function Invoke-GsmFirewall {
    $name = $env:GSM_RULE
    $display = 'GSManager ' + $env:GSM_COMPONENT + ' TCP (' + $name.Substring($name.Length - 12) + ')'
    $failure = 21
    try {
        $desired = $null
        if ($env:GSM_PORT) {
            $profiles = Get-GsmProfiles
            if ($profiles.Allowed) {
                $desired = '{0};TCP;{1};{2};{3}' -f $name,$env:GSM_ADDRESS,$env:GSM_PORT,$profiles.Allowed
            }
        }
        $old = Get-GsmRule PersistentStore
        $active = Get-GsmRule ActiveStore
        if (!$old -and $active) { return 22 }
        if (!$old -and $env:GSM_SYNC -eq '1' -and $desired) { return 14 }
        if ($old.Description -cne $desired) {
            if ($env:GSM_WRITE -ne '1') { return 10 }
            $failure = 23
            $params = @{ Name = $name; PolicyStore = 'PersistentStore'; Confirm = $false }
            if (!$desired) {
                Remove-NetFirewallRule @params
            } else {
                $params.Description = $desired
                $params.Profile = $profiles.Allowed
                $params.LocalAddress = $env:GSM_ADDRESS
                $params.LocalPort = $env:GSM_PORT
                if ($old) {
                    Set-NetFirewallRule @params
                } else {
                    $null = New-NetFirewallRule @params -DisplayName $display -Program $env:GSM_PROGRAM -Protocol TCP -Enabled True -Direction Inbound -Action Allow -EdgeTraversalPolicy Block
                }
            }
            $failure = 24
            $old = Get-GsmRule PersistentStore
            $active = Get-GsmRule ActiveStore
        }
        $failure = 24
        if ($old.Description -cne $desired -or $active.Description -cne $desired) { return 24 }
        if (!$env:GSM_PORT) { return 12 }
        $now = Get-GsmProfiles
        if ($now.Allowed -ne $profiles.Allowed -or $now.Blocked -ne $profiles.Blocked) { return 24 }
        if ($profiles.Blocked) { return 25 }
        if (!$desired) { return 13 }
        if ([string]$active.PrimaryStatus -ne 'OK') { return 24 }
        # 同一规则在不同网络配置文件上可同时已执行和未激活；任何异常状态都不能被已执行掩盖。
        $statuses = @($active.EnforcementStatus)
        if (!$statuses.Count) { return 24 }
        $enforced = $false
        foreach ($status in $statuses) {
            if ([string]$status -in 'Enforced','Full') { $enforced = $true }
            elseif ([string]$status -notin 'ProfileInactive','InactiveProfile') { return 24 }
        }
        if (!$enforced) { return 15 }
        return 11
    } catch {
        if ($failure -eq 21 -and $_.Exception -is [IO.InvalidDataException]) { return 22 }
        if ($_.CategoryInfo.Category -eq 'PermissionDenied' -or $_.Exception -is [UnauthorizedAccessException]) {
            if ($env:GSM_WRITE -ne '1') { return 10 }
            return 26
        }
        return $failure
    }
}
