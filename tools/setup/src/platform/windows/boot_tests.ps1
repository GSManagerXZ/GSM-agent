# 只给内存对象添加方法，不创建或连接任务计划程序。
function Method($object, $key, $body) {
    $object.PSObject.Members.Add([Management.Automation.PSScriptMethod]::new($key, $body))
}
$fake = [pscustomobject]@{ Task = $null }
Method $fake Connect {}
Method $fake GetFolder { return $this }
Method $fake GetTask { return $this.Task }
Method $fake DeleteTask { $this.Task = $null }
Method $fake NewTask {
    $triggers = [pscustomobject]@{ Count = 1; Value = [pscustomobject]@{ Type = 8; Enabled = $true; Delay = '' } }
    $actions = [pscustomobject]@{ Count = 1; Value = [pscustomobject]@{ Type = 0; Path = ''; Arguments = '' } }
    foreach ($list in @($triggers, $actions)) {
        Method $list Item { return $this.Value }
        Method $list Create { $this.Value.Type = $args[0]; return $this.Value }
    }
    return [pscustomobject]@{ RegistrationInfo = @{}; Principal = @{}; Settings = @{}; Triggers = $triggers; Actions = $actions }
}
Method $fake RegisterTaskDefinition {
    if ($args[0] -cne $name -or $args[2] -ne 2 -or $args[3] -ne $sid -or $args[4] -or $args[5] -ne 2) { throw '任务登记参数不符' }
    $this.Task = [pscustomobject]@{ Definition = $args[1]; Enabled = $true }
}
if ($env:GSM_CASE -ne 'new') {
    $d = $fake.NewTask(0)
    $d.RegistrationInfo.Description = $name
    $d.Principal.UserId = $sid
    $d.Principal.LogonType = 2
    $d.Principal.RunLevel = 0
    $d.Actions.Value.Path = $env:GSM_PATH
    $d.Actions.Value.Arguments = $env:GSM_ARGS
    if ($env:GSM_CASE -eq 'foreign') { $d.Actions.Value.Arguments += ' extra' }
    $fake.RegisterTaskDefinition($name, $d, 2, $sid, $null, 2)
}
Invoke-GsmBoot $fake
