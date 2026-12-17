#Requires -Version 5.1
#Requires -RunAsAdministrator
[CmdletBinding(DefaultParameterSetName='Install')]
param(
    [ValidatePattern('^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$')]
    [string]$Name = 'wodenbase',
    [Parameter(ParameterSetName='Install')]
    [string]$Binary = (Join-Path $PSScriptRoot 'wodenbase.exe'),
    [Parameter(ParameterSetName='Install')]
    [ValidateRange(1,65535)][int]$Port = 8738,
    [Parameter(ParameterSetName='Install')][switch]$Automatic,
    [Parameter(ParameterSetName='Install')][switch]$Start,
    [Parameter(Mandatory,ParameterSetName='Remove')][switch]$Uninstall
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not [Environment]::Is64BitProcess -or $env:OS -ne 'Windows_NT') {
    throw 'Use 64-bit Windows PowerShell.'
}
$install = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) "Wodenbase-$Name"
$state = Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) "Wodenbase-$Name"
$exe = Join-Path $install 'wodenbase.exe'
$config = Join-Path $install 'wodenbase.cnf'
$marker = Join-Path $install 'installed.sha256'
$data = Join-Path $state 'data'
$account = "NT SERVICE\$Name"
# Both paths are fixed file names. No caller-supplied argument list is serialized.
$command = '"{0}" --windows-service {1} --config "{2}"' -f $exe,$Name,$config
$sc = Join-Path ([Environment]::SystemDirectory) 'sc.exe'

function Get-Instance {
    Get-CimInstance -ClassName Win32_Service -Filter "Name='$Name'"
}

function Invoke-ServiceControl([string[]]$Arguments) {
    & $sc @Arguments | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "sc.exe $($Arguments[0]) failed ($LASTEXITCODE)" }
}

function Assert-ManagedPath([string]$Path, [bool]$Directory) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    $item = Get-Item -Force -LiteralPath $Path
    if ($item.PSIsContainer -ne $Directory -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Unexpected file type or reparse point at $Path"
    }
    $owner = (Get-Acl -LiteralPath $Path).GetOwner([Security.Principal.SecurityIdentifier]).Value
    if ($owner -notin @('S-1-5-18','S-1-5-32-544',[Security.Principal.WindowsIdentity]::GetCurrent().User.Value)) {
        throw "Unexpected owner at $Path"
    }
}

function New-PrivateDirectory([string]$Path) {
    if (Test-Path -LiteralPath $Path) { return }
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetAccessRuleProtection($true,$false)
    foreach ($id in 'S-1-5-18','S-1-5-32-544') {
        $sid = [Security.Principal.SecurityIdentifier]::new($id)
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            $sid,'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
    }
    $directory = [IO.DirectoryInfo]::new($Path)
    if ($PSVersionTable.PSEdition -eq 'Desktop') {
        $directory.Create($acl)
    } else {
        [IO.FileSystemAclExtensions]::Create($directory,$acl)
    }
    Assert-ManagedPath $Path $true
}

function Grant-InstanceAccess([string]$Path,[string]$Rights,[string]$Inheritance) {
    $acl = Get-Acl -LiteralPath $Path
    $acl.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
        $account,$Rights,$Inheritance,'None','Allow'))
    Set-Acl -LiteralPath $Path -AclObject $acl
}

# Server 2016 sc.exe cannot configure the preshutdown timeout.
function Set-InstancePolicy {
    if (-not ('Wodenbase.ServicePolicy' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
namespace Wodenbase {
    public static class ServicePolicy {
        [StructLayout(LayoutKind.Sequential)]
        struct Failures {
            public uint reset;
            public IntPtr message, command;
            public uint count;
            public IntPtr actions;
        }
        [DllImport("advapi32.dll", EntryPoint="ChangeServiceConfig2W", SetLastError=true)]
        static extern bool Configure(IntPtr service, uint level, ref uint timeout);
        [DllImport("advapi32.dll", EntryPoint="ChangeServiceConfig2W", SetLastError=true)]
        static extern bool Configure(IntPtr service, uint level, ref Failures policy);
        public static void Apply(IntPtr service) {
            uint timeout = 300000;
            if (!Configure(service, 7, ref timeout)) throw new Win32Exception();
            // SC_ACTION_RESTART once after 5 s, then SC_ACTION_NONE.
            var actions = new int[] {1, 5000, 0, 0};
            var pin = GCHandle.Alloc(actions, GCHandleType.Pinned);
            try {
                var policy = new Failures {reset=86400, count=2, actions=pin.AddrOfPinnedObject()};
                if (!Configure(service, 2, ref policy)) throw new Win32Exception();
            } finally { pin.Free(); }
        }
    }
}
'@
    }
    $controller = Get-Service -Name $Name
    try {
        $handle = $controller.ServiceHandle
        try { [Wodenbase.ServicePolicy]::Apply($handle.DangerousGetHandle()) }
        finally { $handle.Dispose() }
    } finally { $controller.Dispose() }
}

function Wait-Instance([string]$Status) {
    $controller = Get-Service -Name $Name
    try {
        $deadline = [DateTime]::UtcNow.AddMinutes(5)
        while ($controller.Status -ne $Status) {
            if ($Status -eq 'Running' -and $controller.Status -eq 'Stopped') {
                $code = (Get-Instance).ExitCode
                throw "Service $Name stopped during startup ($code). Check the Application event log."
            }
            if ([DateTime]::UtcNow -ge $deadline) { throw "Timeout waiting for $Name to be $Status" }
            Start-Sleep -Milliseconds 500
            $controller.Refresh()
        }
    } finally { $controller.Dispose() }
}

$existing = Get-Instance
if ($existing -and ($existing.PathName -cne $command -or $existing.StartName -ne $account)) {
    throw "Service $Name has a different command or identity. Manage it manually."
}
if ($Uninstall -and -not $existing) {
    Write-Output "Service $Name is already absent."
    return
}
Assert-ManagedPath $install $true
Assert-ManagedPath $state $true
foreach ($file in $exe,$config,$marker) { Assert-ManagedPath $file $false }
$known = Test-Path -LiteralPath $marker
if (-not $known -and ($existing -or (Test-Path -LiteralPath $install) -or (Test-Path -LiteralPath $state))) {
    throw 'Existing installation or data directory has no installer record. Review manually.'
}
if ($known) {
    $hash = [IO.File]::ReadAllText($marker).Trim()
    if (-not (Test-Path -LiteralPath $config) -or -not (Test-Path -LiteralPath $state)) {
        throw 'Preserved configuration or data location is missing. Review manually.'
    }
    if ((Test-Path -LiteralPath $exe) -and (Get-FileHash -LiteralPath $exe).Hash -ne $hash) {
        throw 'Installed executable changed. Review manually.'
    }
}

if ($Uninstall) {
    if ($existing.State -notin 'Stopped','Stop Pending') {
        Invoke-ServiceControl @('stop',$Name)
    }
    Wait-Instance 'Stopped'
    if ($existing.State -ne 'Stopped' -and (Get-Instance).ExitCode -ne 0) {
        throw 'Shutdown failed. Registration and executable retained for inspection.'
    }
    Invoke-ServiceControl @('delete',$Name)
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    while (Get-Instance) {
        if ([DateTime]::UtcNow -gt $deadline) { throw 'Service deletion pending. Close service handles and retry.' }
        Start-Sleep -Milliseconds 500
    }
    if (Test-Path -LiteralPath $exe) { Remove-Item -LiteralPath $exe -Force }
    Write-Output "Removed $Name. Preserved $config and all data."
    return
}

$source = (Get-Item -LiteralPath $Binary).FullName
$sourceHash = (Get-FileHash -LiteralPath $source).Hash
if ($known -and $sourceHash -ne $hash) { throw 'Different binary. Upgrade manually.' }
if ($known -and $PSBoundParameters.ContainsKey('Port')) { throw "Edit the preserved port in $config." }
if (-not $existing) {
    if (-not $known) {
        New-PrivateDirectory $install
        New-PrivateDirectory $state
        [void][IO.Directory]::CreateDirectory($data)
        $bytes = New-Object byte[] 24
        $generator = [Security.Cryptography.RandomNumberGenerator]::Create()
        try { $generator.GetBytes($bytes) } finally { $generator.Dispose() }
        $password = [BitConverter]::ToString($bytes).Replace('-','')
        $path = $data.Replace('\','/')
        $lines = @('[wodenbase]','host = 127.0.0.1',"port = $Port","data_dir = '$path'",
                   'durability = strict', "root_password = $password")
        [IO.File]::WriteAllLines($config,$lines,[Text.UTF8Encoding]::new($false))
        [IO.File]::WriteAllText($marker,$sourceHash)
    }
    if (-not (Test-Path -LiteralPath $exe)) { [IO.File]::Copy($source,$exe,$false) }
    $result = Invoke-CimMethod -ClassName Win32_Service -MethodName Create -Arguments @{
        Name=$Name; DisplayName="Wodenbase ($Name)"; PathName=$command
        ServiceType=[byte]16; ErrorControl=[byte]1; StartMode='Manual'; StartName=$account
    }
    if ($result.ReturnValue -ne 0) { throw "Service registration failed ($($result.ReturnValue))" }
    try {
        Grant-InstanceAccess $install 'ReadAndExecute' 'ContainerInherit,ObjectInherit'
        # Storage control syncs both data_dir and its parent on initialization.
        Grant-InstanceAccess $state 'ReadAndExecute,Write' 'None'
        Assert-ManagedPath $data $true
        Grant-InstanceAccess $data 'Modify' 'ContainerInherit,ObjectInherit'
        Set-InstancePolicy
    } catch {
        Invoke-ServiceControl @('delete',$Name)
        throw
    }
}
if ($Automatic) { Set-Service -Name $Name -StartupType Automatic }
if ($Start) {
    if ((Get-Instance).State -eq 'Stopped') { Invoke-ServiceControl @('start',$Name) }
    Wait-Instance 'Running'
}
Write-Output "Service $Name installed. Review $config and use Start-Service $Name."
