$ErrorActionPreference = 'Stop'
$PSModuleAutoLoadingPreference = 'None'
$sid = $env:GSM_SID
$name = "GSManager.Boot.v1.$($env:GSM_COMPONENT).$sid"
$enable = $env:GSM_ENABLE -eq '1'

function Read-Task {
    try { return $folder.GetTask($name) }
    catch {
        if ($_.Exception.GetBaseException().HResult -eq -2147024894) { return $null }
        throw
    }
}

function Assert-Owned($task) {
    $d = $task.Definition
    $user = $d.Principal.UserId
    if ($user -ne $sid) {
        $user = ([Security.Principal.NTAccount]::new($user)).Translate([Security.Principal.SecurityIdentifier]).Value
    }
    if ($d.RegistrationInfo.Description -cne $name -or $user -ne $sid -or
        $d.Principal.LogonType -ne 2 -or $d.Principal.RunLevel -ne 0 -or
        $d.Triggers.Count -ne 1 -or $d.Triggers.Item(1).Type -ne 8 -or
        $d.Actions.Count -ne 1 -or $d.Actions.Item(1).Type -ne 0 -or
        $d.Actions.Item(1).Path -ne $env:GSM_PATH -or $d.Actions.Item(1).Arguments -cne $env:GSM_ARGS -or
        $d.Actions.Item(1).WorkingDirectory) { exit 20 }
}

function Invoke-GsmBoot($scheduler) {
try {
    $scheduler.Connect()
    $folder = $scheduler.GetFolder('\')
    $task = Read-Task
    if ($task) { Assert-Owned $task }
    if ($enable -and (!$task -or !$task.Enabled)) {
        if ($env:GSM_WRITE -ne '1') { exit 10 }
        if ($task) { $task.Enabled = $true }
        else {
            $d = $scheduler.NewTask(0)
            $d.RegistrationInfo.Description = $name
            $d.Principal.UserId = $sid
            $d.Principal.LogonType = 2 # S4U，不保存密码
            $d.Principal.RunLevel = 0
            $d.Settings.DisallowStartIfOnBatteries = $false
            $d.Settings.StopIfGoingOnBatteries = $false
            $d.Settings.ExecutionTimeLimit = 'PT0S'
            $d.Settings.StartWhenAvailable = $true
            $trigger = $d.Triggers.Create(8)
            $trigger.Delay = 'PT15S'
            $action = $d.Actions.Create(0)
            $action.Path = $env:GSM_PATH
            $action.Arguments = $env:GSM_ARGS
            $null = $folder.RegisterTaskDefinition($name, $d, 2, $sid, $null, 2)
        }
    } elseif (!$enable -and $task) {
        if ($env:GSM_WRITE -ne '1') { exit 10 }
        $folder.DeleteTask($name, 0)
    }
    $actual = Read-Task
    if ($actual) { Assert-Owned $actual }
    if ($enable -and $actual -and $actual.Enabled -and $actual.Definition.Triggers.Item(1).Enabled) { exit 11 }
    if (!$enable -and !$actual) { exit 11 }
} catch {
    if ($env:GSM_WRITE -ne '1' -and $_.Exception.GetBaseException().HResult -eq -2147024891) { exit 10 }
    [Console]::Error.WriteLine($_.Exception.Message)
}
exit 21
}
