$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

function Initialize-LauncherDirectory($path) {
    $directory = [IO.Directory]::CreateDirectory($path)
    if ($directory.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "开发启动器目录不能是重解析点：$path"
    }
}

function Open-LauncherLock($path) {
    # 构建与发布副本互斥；进入交互菜单前释放，允许从其他终端启动。
    while ($true) {
        try {
            return [IO.File]::Open($path, 'OpenOrCreate', 'ReadWrite', 'None')
        } catch [IO.IOException] {
            $code = $_.Exception.GetBaseException().HResult -band 0xffff
            if ($code -ne 32 -and $code -ne 33) { throw }
            Start-Sleep -Milliseconds 150
        }
    }
}

function Get-Sha256($path) {
    $sha256 = [Security.Cryptography.SHA256]::Create()
    try {
        $stream = [IO.File]::OpenRead($path)
        try {
            return [BitConverter]::ToString($sha256.ComputeHash($stream)).Replace('-', '').ToLowerInvariant()
        } finally { $stream.Dispose() }
    } finally { $sha256.Dispose() }
}

function Get-LauncherSnapshot($artifact, $directory) {
    $digest = Get-Sha256 $artifact
    $snapshot = Join-Path $directory "gsm-dev-run-$digest.exe"
    if ([IO.File]::Exists($snapshot)) {
        if ((Get-Sha256 $snapshot) -ne $digest) {
            throw "开发启动器副本与其摘要不符：$snapshot"
        }
        return $snapshot
    }

    $temporary = Join-Path $directory ('.pending-' + [Guid]::NewGuid().ToString('N'))
    $output = [IO.File]::Open($temporary, 'CreateNew', 'Write', 'None')
    try {
        try {
            $inputFile = [IO.File]::OpenRead($artifact)
            try { $inputFile.CopyTo($output) } finally { $inputFile.Dispose() }
        } finally {
            $output.Dispose()
        }
        if ((Get-Sha256 $temporary) -ne $digest) {
            throw "复制期间启动器构建发生变化：$artifact"
        }
        [IO.File]::Move($temporary, $snapshot)
    } finally {
        [IO.File]::Delete($temporary)
    }
    return $snapshot
}

$agentRoot = $PSScriptRoot
$manifest = Join-Path $agentRoot 'Cargo.toml'
$devHome = Join-Path $agentRoot '.gsm-dev'
$targetDir = Join-Path $devHome 'launcher-target'
$snapshotDir = Join-Path $devHome 'launchers'
Initialize-LauncherDirectory $devHome
Initialize-LauncherDirectory $targetDir
Initialize-LauncherDirectory $snapshotDir

$lock = Open-LauncherLock (Join-Path $devHome 'launcher-build.lock')
try {
    Push-Location -LiteralPath $agentRoot
    $previousEncoding = [Console]::OutputEncoding
    $previousBuildDir = $env:CARGO_BUILD_BUILD_DIR
    try {
        # Cargo 输出 UTF-8 JSON；诊断保留在标准错误流。
        [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
        $env:CARGO_BUILD_BUILD_DIR = $targetDir
        $artifact = $null
        & cargo build --locked --manifest-path $manifest --package gsm-dev-run --bin gsm-dev-run `
            --target-dir $targetDir --target host-tuple --message-format=json-render-diagnostics |
            ForEach-Object {
                $message = $null
                if ($_.StartsWith('{')) {
                    try { $message = ConvertFrom-Json -InputObject $_ } catch { }
                }
                if ($null -eq $message) {
                    [Console]::WriteLine($_)
                } elseif ($message.reason -eq 'compiler-artifact' -and $message.target.name -eq 'gsm-dev-run' `
                    -and $message.target.kind -contains 'bin' -and $message.executable) {
                    $artifact = $message.executable
                }
            }
        $buildExit = $LASTEXITCODE
    } finally {
        $env:CARGO_BUILD_BUILD_DIR = $previousBuildDir
        [Console]::OutputEncoding = $previousEncoding
        Pop-Location
    }
    if ($buildExit -ne 0) { exit $buildExit }
    if (-not $artifact) { throw 'Cargo 没有返回开发菜单的可执行文件路径。' }
    $launcher = Get-LauncherSnapshot $artifact $snapshotDir
} finally {
    $lock.Dispose()
}

& $launcher --workspace $agentRoot
exit $LASTEXITCODE
