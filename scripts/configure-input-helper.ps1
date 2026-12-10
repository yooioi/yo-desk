[CmdletBinding()]
param([switch]$Remove, [switch]$English, [string]$Source, [string]$ExpectedHash, [string]$ExpectedSettings)

$ErrorActionPreference = 'Stop'
function Text([string]$Chinese, [string]$EnglishText) {
    if ($English) { $EnglishText } else { $Chinese }
}
Add-Type -AssemblyName System.Windows.Forms
function Confirm-Action([string]$Message) {
    [System.Windows.Forms.MessageBox]::Show(
        $Message, 'yo-desk', 'YesNo', 'Question', 'Button2'
    ) -eq 'Yes'
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if (!$principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    exit 1
}

$taskName = 'yo-desk Elevated Input'
$directory = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'yo-desk Input Helper'
$helper = Join-Path $directory 'yo-desk.exe'
$legacyHelper = Join-Path $directory 'yo-desk-input-helper.exe'
$grant = Join-Path $directory 'host-fingerprint.txt'
function Get-HelperTask {
    try { $tasks.GetTask($taskName) }
    catch {
        $detail = $_.Exception
        while ($null -ne $detail.InnerException) { $detail = $detail.InnerException }
        if ($detail.HResult -ne -2147024894) { throw }
    }
}

function Confirm-File([string]$Path) {
    if (Test-Path -LiteralPath $Path) {
        $item = Get-Item -LiteralPath $Path -Force
        if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Unexpected file type: $Path"
        }
    }
}

function Stop-Helper {
    if (Test-Path -LiteralPath $grant) { Remove-Item -LiteralPath $grant -Force }
    $registered = Get-HelperTask
    if ($null -ne $registered) {
        for ($attempt = 0; $attempt -lt 20 -and $registered.State -eq 4; $attempt++) {
            Start-Sleep -Milliseconds 100
        }
        if ($registered.State -eq 4) { $registered.Stop(0) }
        $tasks.DeleteTask($taskName, 0)
    }
}

function Remove-HelperFiles {
    foreach ($path in @($helper, $legacyHelper)) {
        if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Force }
    }
}

$installing = $false
try {
    $scheduler = New-Object -ComObject 'Schedule.Service'
    $scheduler.Connect()
    $tasks = $scheduler.GetFolder('\')
    if (Test-Path -LiteralPath $directory) {
        $item = Get-Item -LiteralPath $directory -Force
        if (!$item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'Unexpected helper installation directory.'
        }
    }
    Confirm-File $grant
    Confirm-File $helper
    Confirm-File $legacyHelper

    if ($Remove) {
        if (!(Confirm-Action (Text '撤销管理员窗口控制授权？' 'Revoke elevated window control?'))) { exit 2 }
        Stop-Helper
        Remove-HelperFiles
        return
    }

    if (![Environment]::Is64BitProcess) { throw 'Run this setup in 64-bit Windows PowerShell.' }
    if (!$Source -or !$ExpectedHash -or !$ExpectedSettings) {
        throw 'Launch setup from yo-desk Settings.'
    }
    Confirm-File $Source
    if (!(Test-Path -LiteralPath $Source -PathType Leaf)) {
        throw (Text '找不到当前运行的 yo-desk 程序。' 'Could not find the running yo-desk executable.')
    }
    $helperBytes = [IO.File]::ReadAllBytes($Source)
    $hash = [Security.Cryptography.SHA256]::Create()
    try {
        $actual = ([BitConverter]::ToString($hash.ComputeHash($helperBytes))).Replace('-', '')
    } finally {
        $hash.Dispose()
    }
    if ($actual -ine $ExpectedHash) {
        throw (Text '授权期间 yo-desk 程序已变更。请重新打开应用后再授权。' 'The yo-desk executable changed during setup. Relaunch the app and try again.')
    }
    $settings = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'local.msv.link\settings.json'
    if ($settings -ine $ExpectedSettings) {
        throw (Text '请使用当前登录账号的管理员授权。' 'Approve setup using the Windows account currently running yo-desk.')
    }
    $pair = Get-Content -LiteralPath $settings -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($pair.role -ne 'peer' -or !$pair.peer -or @($pair.peer.fingerprint).Count -ne 32) {
        throw '请先在本机选择副机并完成配对 / Pair this PC as the secondary PC first.'
    }
    $bytes = foreach ($value in $pair.peer.fingerprint) {
        if ($value -isnot [ValueType] -or $value -lt 0 -or $value -gt 255 -or [math]::Truncate($value) -ne $value) {
            throw 'Invalid paired host fingerprint.'
        }
        [byte]$value
    }
    $fingerprint = ([BitConverter]::ToString([byte[]]$bytes)).Replace('-', '')
    $displayName = [regex]::Replace([string]$pair.peer.name, '[\p{Cc}\p{Cf}]', '?')
    $groups = [regex]::Replace($fingerprint, '(.{4})(?=.)', '$1 ')
    $paragraphs = @(
        (Text '允许以下配对主机操作本机的管理员窗口？' 'Allow this paired host to control elevated windows on this PC?'),
        "$displayName$([Environment]::NewLine)$groups",
        (Text '请与主机设置中的本机设备指纹核对。' 'Compare this with the fingerprint in Settings on the host.')
    )
    if (!(Confirm-Action ($paragraphs -join ([Environment]::NewLine * 2)))) { exit 2 }

    New-Item -Path $directory -ItemType Directory -Force | Out-Null
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetAccessRuleProtection($true, $false)
    $admins = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-544')
    $system = [Security.Principal.SecurityIdentifier]::new('S-1-5-18')
    $users = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
    $acl.SetOwner($admins)
    foreach ($entry in @(
        @{ Sid = $admins; Right = 'FullControl' },
        @{ Sid = $system; Right = 'FullControl' },
        @{ Sid = $users; Right = 'ReadAndExecute' }
    )) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            $entry.Sid, $entry.Right, 'ContainerInherit,ObjectInherit', 'None', 'Allow'
        ))
    }
    Set-Acl -LiteralPath $directory -AclObject $acl
    Stop-Helper
    $installing = $true
    Remove-HelperFiles
    $binary = [IO.File]::Open($helper, 'CreateNew', 'Write', 'None')
    try {
        $binary.Write($helperBytes, 0, $helperBytes.Length)
    } finally {
        $binary.Dispose()
    }

    $fileAcl = [Security.AccessControl.FileSecurity]::new()
    $fileAcl.SetOwner($admins)
    $fileAcl.SetAccessRuleProtection($true, $false)
    $fileAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($admins, 'FullControl', 'Allow'))
    $fileAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($system, 'FullControl', 'Allow'))
    $fileAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($users, 'ReadAndExecute', 'Allow'))
    Set-Acl -LiteralPath $helper -AclObject $fileAcl

    $definition = $scheduler.NewTask(0)
    $definition.RegistrationInfo.Description = 'yo-desk input helper for the explicitly approved paired host.'
    $definition.Principal.UserId = $identity.User.Value
    $definition.Principal.LogonType = 3
    $definition.Principal.RunLevel = 1
    $definition.Settings.ExecutionTimeLimit = 'PT0S'
    $definition.Settings.RestartInterval = 'PT1M'
    $definition.Settings.RestartCount = 3
    $definition.Settings.DisallowStartIfOnBatteries = $false
    $definition.Settings.StopIfGoingOnBatteries = $false
    $trigger = $definition.Triggers.Create(9)
    $trigger.UserId = $identity.User.Value
    $action = $definition.Actions.Create(0)
    $action.Path = $helper
    $action.Arguments = '--input-helper'
    $action.WorkingDirectory = $directory
    # CREATE_OR_UPDATE | DONT_ADD_PRINCIPAL_ACE. Only SYSTEM and administrators can change the task.
    $registered = $tasks.RegisterTaskDefinition(
        $taskName, $definition, 22, $identity.User.Value, $null, 3, 'O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)'
    )
    $stream = [IO.File]::Open($grant, 'CreateNew', 'Write', 'None')
    try {
        $contents = [Text.Encoding]::ASCII.GetBytes($fingerprint)
        $stream.Write($contents, 0, $contents.Length)
    } finally {
        $stream.Dispose()
    }
    Set-Acl -LiteralPath $grant -AclObject $fileAcl
    $null = $registered.Run($null)
} catch {
    Write-Host $_.Exception.Message -ForegroundColor Red
    if ($installing) {
        try { Stop-Helper; Remove-HelperFiles }
        catch { Write-Host $_.Exception.Message -ForegroundColor Red }
    }
    $null = [System.Windows.Forms.MessageBox]::Show($_.Exception.Message, 'yo-desk', 'OK', 'Error')
    exit 1
}

