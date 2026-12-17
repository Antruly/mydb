#Requires -Version 5.1
#Requires -RunAsAdministrator
[CmdletBinding(DefaultParameterSetName='Install')]
param(
    [ValidatePattern('^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$')]
    [string]$Name = 'wodenbase',
    [Parameter(ParameterSetName='Install')]
    [string]$Binary,
    [Parameter(ParameterSetName='Install')]
    [string]$InstallDir,
    [Parameter(ParameterSetName='Install')]
    [string]$ConfigDir,
    [Parameter(ParameterSetName='Install')]
    [string]$DataDir,
    [Parameter(ParameterSetName='Install')]
    [string]$BindAddress = '127.0.0.1',
    [Parameter(ParameterSetName='Install')]
    [ValidateRange(1,65535)][int]$Port = 8738,
    [Parameter(ParameterSetName='Install')]
    [string]$RootPassword,
    [Parameter(ParameterSetName='Install')][switch]$Automatic,
    [Parameter(ParameterSetName='Install')][switch]$Start,
    [Parameter(Mandatory,ParameterSetName='Remove')][switch]$Uninstall,
    [Parameter(Mandatory,ParameterSetName='Interactive')][switch]$Interactive,
    [Parameter(Mandatory,ParameterSetName='InteractiveUninstall')][switch]$InteractiveUninstall
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not [Environment]::Is64BitProcess -or $env:OS -ne 'Windows_NT') {
    throw 'Use 64-bit Windows PowerShell.'
}
if ([string]::IsNullOrEmpty($Binary)) {
    $scriptRoot = if (-not [string]::IsNullOrEmpty($PSScriptRoot)) {
        $PSScriptRoot
    } else {
        Split-Path -Parent $MyInvocation.MyCommand.Path
    }
    $Binary = Join-Path $scriptRoot 'wodenbase.exe'
}

$account = "NT SERVICE\$Name"
$sc = Join-Path ([Environment]::SystemDirectory) 'sc.exe'
$script:InteractiveMode = [bool]$Interactive -or [bool]$InteractiveUninstall
$script:ExplicitInstallDir = $PSBoundParameters.ContainsKey('InstallDir')
$script:ExplicitConfigDir = $PSBoundParameters.ContainsKey('ConfigDir')
$script:ExplicitDataDir = $PSBoundParameters.ContainsKey('DataDir')
$script:ExplicitBindAddress = $PSBoundParameters.ContainsKey('BindAddress')
$script:ExplicitPort = $PSBoundParameters.ContainsKey('Port')
$script:ExplicitRootPassword = -not [string]::IsNullOrEmpty($RootPassword)

function Get-Instance {
    Get-CimInstance -ClassName Win32_Service -Filter "Name='$Name'"
}

function Invoke-ServiceControl([string[]]$Arguments) {
    & $sc @Arguments | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "sc.exe $($Arguments[0]) failed ($LASTEXITCODE)" }
}

function Show-Progress([int]$Percent, [string]$Step) {
    $width = 30
    $filled = [int][Math]::Round($width * $Percent / 100.0)
    $bar = ''.PadRight($filled, [char]'#').PadRight($width, [char]'-')
    Write-Host ("[{0}] {1,3}% {2}" -f $bar, $Percent, $Step)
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

function Convert-ToAbsolutePath([string]$Path, [string]$Label) {
    if ([string]::IsNullOrWhiteSpace($Path)) { throw "$Label is required." }
    if ($Path.IndexOfAny([char[]]"'`"`r`n") -ge 0) {
        throw "$Label cannot contain quotes or line breaks."
    }
    if (-not [IO.Path]::IsPathRooted($Path)) {
        throw "$Label must be an absolute path (for example D:\Wodenbase\data)."
    }
    $full = [IO.Path]::GetFullPath($Path).TrimEnd([char]'\')
    if ($full -notmatch '^[A-Za-z]:\\') {
        throw "$Label must be a local drive path like D:\Wodenbase\data (UNC and network paths are not supported)."
    }
    $root = [IO.Path]::GetPathRoot($full).TrimEnd([char]'\')
    if ($full -ieq $root) {
        throw "$Label must not be a drive root."
    }
    $windows = [IO.Path]::GetFullPath($env:SystemRoot).TrimEnd([char]'\')
    if ($full -ieq $windows -or $full.StartsWith($windows + '\', [StringComparison]::OrdinalIgnoreCase)) {
        throw "$Label must not be inside the Windows directory."
    }
    $protected = @()
    foreach ($candidate in @($env:ProgramFiles, ${env:ProgramFiles(x86)}, $env:ProgramData, $env:USERPROFILE)) {
        if (-not [string]::IsNullOrEmpty($candidate)) {
            $protected += [IO.Path]::GetFullPath($candidate).TrimEnd([char]'\')
        }
    }
    foreach ($candidate in $protected) {
        if ($full -ieq $candidate) {
            throw "$Label must be a dedicated subdirectory, not $candidate itself."
        }
    }
    return $full
}

function Assert-SafeBindAddress([string]$Address) {
    $parsed = $null
    if (-not [System.Net.IPAddress]::TryParse($Address, [ref]$parsed)) {
        throw "BindAddress must be a valid IPv4 or IPv6 address (for example 127.0.0.1 or 0.0.0.0)."
    }
}

function Assert-SafeRootPassword([string]$Password) {
    if ($Password.Length -lt 8 -or $Password.Length -gt 128 -or
        $Password -notmatch '^[A-Za-z0-9!@#$%^&*()_\-+=\[\]{}:;,.?/|~]+$') {
        throw 'RootPassword must be 8-128 printable characters without whitespace, quotes, or backslashes.'
    }
}

function Read-ConfigValues([string]$Path) {
    $values = @{ host = '127.0.0.1'; port = '8738'; data_dir = $null }
    foreach ($line in [IO.File]::ReadAllLines($Path)) {
        if ($line -match '^\s*(host|port|data_dir)\s*=\s*(.+?)\s*$') {
            $key = $Matches[1].ToLowerInvariant()
            $value = $Matches[2]
            if ($value.Length -ge 2 -and
                (($value.StartsWith("'") -and $value.EndsWith("'")) -or
                 ($value.StartsWith('"') -and $value.EndsWith('"')))) {
                $value = $value.Substring(1, $value.Length - 2)
            }
            $values[$key] = $value
        }
    }
    return $values
}

function Format-ConfigPassword([string]$Password) {
    if ($Password -match '^[A-Za-z0-9]+$') { return $Password }
    return "'" + $Password + "'"
}

function Read-PlainSecret([string]$Prompt) {
    $secure = Read-Host -Prompt $Prompt -AsSecureString
    $ptr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure)
    try { return [Runtime.InteropServices.Marshal]::PtrToStringBSTR($ptr) }
    finally { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($ptr) }
}

function Read-Confirmation([string]$Prompt, [bool]$DefaultYes) {
    $hint = if ($DefaultYes) { 'Y/n' } else { 'y/N' }
    while ($true) {
        $answer = (Read-Host ("{0} [{1}]" -f $Prompt, $hint)).Trim().ToLowerInvariant()
        if ($answer -eq '') { return $DefaultYes }
        if ($answer -in @('y','yes')) { return $true }
        if ($answer -in @('n','no')) { return $false }
        Write-Host 'Please answer y or n.'
    }
}

function Read-ValidatedLine([string]$Prompt, [string]$Default, [scriptblock]$Validator) {
    while ($true) {
        $hint = if ([string]::IsNullOrEmpty($Default)) { '' } else { " [$Default]" }
        $value = (Read-Host ($Prompt + $hint)).Trim()
        if ($value -eq '' -and -not [string]::IsNullOrEmpty($Default)) { $value = $Default }
        try {
            & $Validator $value
            return $value
        } catch {
            Write-Host $_.Exception.Message
        }
    }
}

function Get-ExistingServicePaths($Service) {
    if ($Service.StartName -ne $account) {
        throw "Service $Name has a different command or identity. Manage it manually."
    }
    if ($Service.PathName -notmatch '^"([^"]+\\wodenbase\.exe)"\s+--windows-service\s+(\S+)\s+--config\s+"([^"]+)"$') {
        throw "Service $Name has a different command or identity. Manage it manually."
    }
    $commandExe = $Matches[1]
    $commandName = $Matches[2]
    $commandConfig = $Matches[3]
    if ($commandName -cne $Name) {
        throw "Service $Name has a different command or identity. Manage it manually."
    }
    if (-not (Test-Path -LiteralPath $commandConfig)) {
        throw 'Preserved configuration or data location is missing. Review manually.'
    }
    $values = Read-ConfigValues $commandConfig
    if ([string]::IsNullOrWhiteSpace($values.data_dir)) {
        throw 'Preserved configuration has no data_dir. Review manually.'
    }
    return @{
        Exe = $commandExe
        InstallDir = Split-Path -Parent $commandExe
        Config = $commandConfig
        ConfigDir = Split-Path -Parent $commandConfig
        DataDir = $values.data_dir.Replace('/','\')
        Host = $values.host
        Port = $values.port
    }
}

function Select-InstalledInstance {
    $instances = @(Get-CimInstance -ClassName Win32_Service | Where-Object {
        $_.PathName -match '(?i)\\wodenbase\.exe"\s+--windows-service\s+'
    } | Sort-Object Name)
    if ($instances.Count -eq 0) {
        Write-Host 'No Wodenbase Windows service instances were found.'
        return $null
    }
    Write-Host ''
    Write-Host 'Installed Wodenbase service instances:'
    for ($i = 0; $i -lt $instances.Count; $i++) {
        $svc = $instances[$i]
        Write-Host ("  [{0}] {1}  ({2}, {3})" -f ($i + 1), $svc.Name, $svc.State, $svc.StartName)
    }
    while ($true) {
        $selection = (Read-Host ("Select instance number or name [1]")).Trim()
        if ($selection -eq '') { $selection = '1' }
        $index = 0
        if ([int]::TryParse($selection, [ref]$index)) {
            if ($index -ge 1 -and $index -le $instances.Count) {
                return $instances[$index - 1].Name
            }
        } elseif ($selection -match '^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$') {
            return $selection
        }
        Write-Host 'Invalid selection. Enter a listed number or a valid instance name.'
    }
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

if ($Interactive -or $InteractiveUninstall) {
    if ($InteractiveUninstall) {
        $chosen = Select-InstalledInstance
        if ([string]::IsNullOrEmpty($chosen)) { return }
        $Name = $chosen
        $Uninstall = $true
    } else {
        Write-Host 'Wodenbase Windows service installer'
        Write-Host ''
        Write-Host '  [1] Install or update a Windows service'
        Write-Host '  [2] Uninstall a Windows service'
        Write-Host '  [3] Exit'
        $menu = ''
        while ($menu -notin @('1','2','3')) {
            $menu = (Read-Host 'Select an action [1]').Trim()
            if ($menu -eq '') { $menu = '1' }
        }
        if ($menu -eq '3') { return }
        if ($menu -eq '2') {
            $chosen = Select-InstalledInstance
            if ([string]::IsNullOrEmpty($chosen)) { return }
            $Name = $chosen
            $Uninstall = $true
        } else {
            $Name = Read-ValidatedLine 'Service instance name' $Name {
                param($v)
                if ($v -notmatch '^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$') {
                    throw 'Use 1-64 ASCII letters, digits, hyphens or underscores, starting with a letter or digit.'
                }
            }
        }
    }
    $account = "NT SERVICE\$Name"
}

$existing = Get-Instance
if ($Uninstall -and -not $existing) {
    Write-Output "Service $Name is already absent."
    return
}

$defaultInstall = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) "Wodenbase-$Name"
$defaultState = Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) "Wodenbase-$Name"

if ($existing) {
    $existingPaths = Get-ExistingServicePaths $existing
    if ($script:ExplicitInstallDir) {
        $requested = Convert-ToAbsolutePath $InstallDir 'Install directory'
        if ($requested -ine $existingPaths.InstallDir.TrimEnd([char]'\')) {
            throw "Service $Name is installed at $($existingPaths.InstallDir); specify the same path or manage it manually."
        }
    }
    $install = $existingPaths.InstallDir
    if ($script:ExplicitConfigDir) {
        $requested = Convert-ToAbsolutePath $ConfigDir 'Configuration directory'
        if ($requested -ine $existingPaths.ConfigDir.TrimEnd([char]'\')) {
            throw "Service $Name uses configuration directory $($existingPaths.ConfigDir); specify the same path or manage it manually."
        }
    }
    $configDir = $existingPaths.ConfigDir
    $config = $existingPaths.Config
    if ($script:ExplicitDataDir) {
        $requested = Convert-ToAbsolutePath $DataDir 'Data directory'
        if ($requested -ine $existingPaths.DataDir.TrimEnd([char]'\')) {
            throw "Service $Name uses data directory $($existingPaths.DataDir); specify the same path or manage it manually."
        }
    }
    $data = $existingPaths.DataDir
    $state = Split-Path -Parent $data
    $displayHost = $existingPaths.Host
    $displayPort = $existingPaths.Port
    if ($script:InteractiveMode -and -not $Uninstall) {
        Write-Host ''
        Write-Host 'Existing installation:'
        Write-Host "  Service name  : $Name"
        Write-Host "  Server copy   : $($existingPaths.Exe)"
        Write-Host "  Configuration : $config"
        Write-Host "  Data directory: $data"
        Write-Host "  Listener      : ${displayHost}:$displayPort"
        Write-Host ''
        if (-not (Read-Confirmation 'Keep the existing configuration and data?' $true)) {
            Write-Host 'Operation cancelled.'
            return
        }
        $Automatic = Read-Confirmation 'Enable service auto-start (Automatic at boot)?' $false
        $Start = Read-Confirmation 'Start the service now?' $true
    }
    if ($Uninstall -and $script:InteractiveMode) {
        Write-Host ''
        Write-Host 'Selected instance:'
        Write-Host "  Service name  : $Name"
        Write-Host "  Server copy   : $($existingPaths.Exe)"
        Write-Host "  Configuration : $config"
        Write-Host "  Data directory: $data"
        $mode = ''
        while ($mode -notin @('1','2')) {
            Write-Host ''
            Write-Host 'Uninstall mode:'
            Write-Host '  [1] Keep configuration and data, stop the service and uninstall'
            Write-Host '  [2] Cancel'
            $mode = (Read-Host 'Select [1]').Trim()
            if ($mode -eq '') { $mode = '1' }
        }
        if ($mode -ne '1') {
            Write-Host 'Uninstall cancelled.'
            return
        }
    }
} elseif ($Interactive -and -not $Uninstall) {
    $defaultData = Join-Path $defaultState 'data'
    $install = Read-ValidatedLine 'Install directory' $defaultInstall {
        param($v)
        Convert-ToAbsolutePath $v 'Install directory' | Out-Null
    }
    $configDir = Read-ValidatedLine 'Configuration directory' $install {
        param($v)
        Convert-ToAbsolutePath $v 'Configuration directory' | Out-Null
    }
    $data = Read-ValidatedLine 'Data directory' $defaultData {
        param($v)
        $p = Convert-ToAbsolutePath $v 'Data directory'
        $parent = Split-Path -Parent $p
        if ([string]::IsNullOrEmpty($parent) -or
            [IO.Path]::GetPathRoot($parent).TrimEnd([char]'\') -ieq $parent.TrimEnd([char]'\')) {
            throw 'Data directory must be inside a dedicated directory, for example D:\Wodenbase\data.'
        }
    }
    $BindAddress = Read-ValidatedLine 'Listen address' '127.0.0.1' {
        param($v)
        Assert-SafeBindAddress $v
    }
    $Port = [int](Read-ValidatedLine 'Listen port' '8738' {
        param($v)
        $parsedPort = 0
        if (-not [int]::TryParse($v, [ref]$parsedPort) -or $parsedPort -lt 1 -or $parsedPort -gt 65535) {
            throw 'Port must be an integer between 1 and 65535.'
        }
    })
    $customPassword = ''
    while ($true) {
        $candidate = Read-PlainSecret 'Root password (leave blank to generate a random 48-hex password)'
        if ([string]::IsNullOrEmpty($candidate)) { break }
        try { Assert-SafeRootPassword $candidate }
        catch { Write-Host $_.Exception.Message; continue }
        $confirmation = Read-PlainSecret 'Confirm root password'
        if ($candidate -cne $confirmation) {
            Write-Host 'Passwords do not match. Please enter the root password again.'
            continue
        }
        $customPassword = $candidate
        break
    }
    if (-not [string]::IsNullOrEmpty($customPassword)) { $RootPassword = $customPassword }
    else { $RootPassword = '' }
    $Automatic = Read-Confirmation 'Enable service auto-start (Automatic at boot)?' $false
    $Start = Read-Confirmation 'Start the service after installation?' $true
    Write-Host ''
    Write-Host 'Installation summary:'
    Write-Host "  Service name       : $Name"
    Write-Host "  Install directory  : $install"
    Write-Host "  Configuration dir  : $configDir"
    Write-Host "  Configuration file : $(Join-Path $configDir 'wodenbase.cnf')"
    Write-Host "  Data directory     : $data"
    Write-Host "  Listen address     : ${BindAddress}:$Port"
    if ([string]::IsNullOrEmpty($RootPassword)) {
        Write-Host '  Root password      : ******** (generated, stored in config)'
    } else {
        Write-Host '  Root password      : ********'
    }
    Write-Host "  Service auto-start : $(if ($Automatic) { 'yes' } else { 'no' })"
    Write-Host "  Start after install: $(if ($Start) { 'yes' } else { 'no' })"
    Write-Host ''
    if (-not (Read-Confirmation 'Proceed with installation?' $true)) {
        Write-Host 'Installation cancelled.'
        return
    }
    $config = Join-Path $configDir 'wodenbase.cnf'
    $state = Split-Path -Parent $data
    $displayHost = $BindAddress
    $displayPort = [string]$Port
} else {
    $install = if ($script:ExplicitInstallDir) {
        Convert-ToAbsolutePath $InstallDir 'Install directory'
    } else {
        $defaultInstall
    }
    $configDir = if ($script:ExplicitConfigDir) {
        Convert-ToAbsolutePath $ConfigDir 'Configuration directory'
    } else {
        $install
    }
    $config = Join-Path $configDir 'wodenbase.cnf'
    $data = if ($script:ExplicitDataDir) {
        Convert-ToAbsolutePath $DataDir 'Data directory'
    } else {
        Join-Path $defaultState 'data'
    }
    $state = Split-Path -Parent $data
    $displayHost = $BindAddress
    $displayPort = [string]$Port
    if ($script:ExplicitDataDir -and
        ([string]::IsNullOrEmpty($state) -or
         [IO.Path]::GetPathRoot($state).TrimEnd([char]'\') -ieq $state.TrimEnd([char]'\'))) {
        throw 'Data directory must be inside a dedicated directory, for example D:\Wodenbase\data.'
    }
}
if (-not $Uninstall -and -not $existing) {
    Assert-SafeBindAddress $BindAddress
    if (-not [string]::IsNullOrEmpty($RootPassword)) { Assert-SafeRootPassword $RootPassword }
    if ($install -ieq $data -or $configDir -ieq $data) {
        throw 'Data directory must be separate from the program and configuration directories.'
    }
}

if ($Uninstall -and $existing) {
    $configValues = Read-ConfigValues $existingPaths.Config
    Show-Progress 10 "Validating instance $Name"
    Show-Progress 20 "Stopping service $Name"
    if ($existing.State -notin 'Stopped','Stop Pending') {
        Invoke-ServiceControl @('stop',$Name)
    }
    Wait-Instance 'Stopped'
    Show-Progress 50 "Service stopped"
    if ($existing.State -ne 'Stopped' -and (Get-Instance).ExitCode -ne 0) {
        throw 'Shutdown failed. Registration and executable retained for inspection.'
    }
    Show-Progress 65 "Removing service registration"
    Invoke-ServiceControl @('delete',$Name)
    $deadline = [DateTime]::UtcNow.AddSeconds(30)
    while (Get-Instance) {
        if ([DateTime]::UtcNow -gt $deadline) { throw 'Service deletion pending. Close service handles and retry.' }
        Start-Sleep -Milliseconds 500
    }
    Show-Progress 85 "Removing installed server copy"
    if (Test-Path -LiteralPath $existingPaths.Exe) {
        $item = Get-Item -Force -LiteralPath $existingPaths.Exe
        if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Unexpected file type or reparse point at $($existingPaths.Exe)"
        }
        Remove-Item -LiteralPath $existingPaths.Exe -Force
    }
    Show-Progress 100 "Uninstall complete"
    Write-Output "Removed $Name. Preserved $($existingPaths.Config) and all data."
    Write-Output "Uninstall complete."
    Write-Output "  Configuration : $($existingPaths.Config)"
    Write-Output "  Data directory: $existingPaths.DataDir"
    return
}

$exe = Join-Path $install 'wodenbase.exe'
$config = Join-Path $configDir 'wodenbase.cnf'
$marker = Join-Path $install 'installed.sha256'
$command = '"{0}" --windows-service {1} --config "{2}"' -f $exe,$Name,$config

$normalizedExisting = if ($existing) { ($existing.PathName -replace '\s+',' ').Trim() } else { '' }
$normalizedCommand = ($command -replace '\s+',' ').Trim()
if ($existing -and ($normalizedExisting -ine $normalizedCommand -or $existing.StartName -ne $account)) {
    throw "Service $Name has a different command or identity. Manage it manually."
}

Assert-ManagedPath $install $true
if ($configDir -ine $install) { Assert-ManagedPath $configDir $true }
Assert-ManagedPath $state $true
foreach ($file in $exe,$config,$marker) { Assert-ManagedPath $file $false }
$known = Test-Path -LiteralPath $marker
$freshConfig = $false
if (-not $known) {
    if ($existing) {
        throw 'Existing installation or data directory has no installer record. Review manually.'
    }
    if (Test-Path -LiteralPath $install) {
        throw 'Existing installation or data directory has no installer record. Review manually.'
    }
    if (Test-Path -LiteralPath $config) {
        throw 'Existing installation or data directory has no installer record. Review manually.'
    }
    if (Test-Path -LiteralPath $data) {
        throw "Data directory already exists: $data. Choose a new directory or review it manually."
    }
    $defaultDataPath = Join-Path $defaultState 'data'
    if (($data -ieq $defaultDataPath) -and (Test-Path -LiteralPath $state)) {
        throw 'Existing installation or data directory has no installer record. Review manually.'
    }
}
$replaceExe = $false
if ($known) {
    $hash = [IO.File]::ReadAllText($marker).Trim()
    if (-not (Test-Path -LiteralPath $config) -or -not (Test-Path -LiteralPath $state)) {
        if ($script:InteractiveMode -and -not $existing -and -not (Test-Path -LiteralPath $config)) {
            Write-Host ''
            Write-Host "Installer record found at $install, but no configuration exists at $config."
            Write-Host 'A new configuration and data directory can be created there; existing files are left untouched.'
            if (-not (Read-Confirmation 'Create a new configuration for this installation?' $true)) {
                Write-Host 'Installation cancelled.'
                return
            }
            $freshConfig = $true
        } else {
            throw 'Preserved configuration or data location is missing. Review manually.'
        }
    }
    if (Test-Path -LiteralPath $exe) {
        $installedExeHash = (Get-FileHash -LiteralPath $exe).Hash
        if ($installedExeHash -ne $hash) {
            if ($freshConfig) {
                $replaceExe = $true
            } else {
                throw 'Installed executable changed. Review manually.'
            }
        }
    }
}
if ($freshConfig) {
    if (Test-Path -LiteralPath $config) {
        throw "Configuration file already exists: $config. Review it manually."
    }
    if (Test-Path -LiteralPath $data) {
        throw "Data directory already exists: $data. Choose a new directory or review it manually."
    }
}

$source = (Get-Item -LiteralPath $Binary).FullName
$sourceHash = (Get-FileHash -LiteralPath $source).Hash
if ($known -and -not $freshConfig -and $sourceHash -ne $hash) { throw 'Different binary. Upgrade manually.' }
if ($known -and -not $freshConfig -and
    ($script:ExplicitPort -or $script:ExplicitBindAddress -or
     $script:ExplicitRootPassword)) {
    throw "Edit the preserved configuration ($config) instead of passing different install values."
}
if ($known -and -not $freshConfig) {
    $preserved = Read-ConfigValues $config
    if (-not [string]::IsNullOrWhiteSpace($preserved.data_dir) -and
        $preserved.data_dir.Replace('/','\').TrimEnd([char]'\') -ine $data.TrimEnd([char]'\')) {
        throw "Preserved configuration uses data directory $($preserved.data_dir); pass the same -DataDir or edit the configuration."
    }
    if ($script:InteractiveMode -and -not $existing) {
        if ($BindAddress -ine $preserved.host -or ([string]$Port) -ne $preserved.port) {
            throw "Preserved configuration uses ${($preserved.host)}:$($preserved.port); enter the same values to reuse it or edit $config."
        }
        if (-not [string]::IsNullOrEmpty($RootPassword)) {
            throw "Preserved configuration already has a root password; leave it blank or edit $config."
        }
    }
    $displayHost = $preserved.host
    $displayPort = $preserved.port
}
$password = $RootPassword
if ([string]::IsNullOrEmpty($password)) {
    $bytes = New-Object byte[] 24
    $generator = [Security.Cryptography.RandomNumberGenerator]::Create()
    try { $generator.GetBytes($bytes) } finally { $generator.Dispose() }
    $password = [BitConverter]::ToString($bytes).Replace('-','')
}
if (-not $existing) {
    if (-not $known -or $freshConfig) {
        Show-Progress 10 "Preparing directories"
        New-PrivateDirectory $install
        if ($configDir -ine $install) { New-PrivateDirectory $configDir }
        New-PrivateDirectory $state
        [void][IO.Directory]::CreateDirectory($data)
        Show-Progress 25 "Writing private configuration"
        $path = $data.Replace('\','/')
        $configPassword = Format-ConfigPassword $password
        $lines = @('[wodenbase]',"host = $BindAddress","port = $Port","data_dir = '$path'",
                   'durability = strict',
                   "root_password=$configPassword")
        [IO.File]::WriteAllLines($config,$lines,[Text.UTF8Encoding]::new($false))
        [IO.File]::WriteAllText($marker,$sourceHash)
    }
    Show-Progress 40 "Copying server binary"
    if (-not (Test-Path -LiteralPath $exe) -or $replaceExe) { [IO.File]::Copy($source,$exe,$true) }
    Show-Progress 55 "Registering Windows service"
    $result = Invoke-CimMethod -ClassName Win32_Service -MethodName Create -Arguments @{
        Name=$Name; DisplayName="Wodenbase ($Name)"; PathName=$command
        ServiceType=[byte]16; ErrorControl=[byte]1; StartMode='Manual'; StartName=$account
    }
    if ($result.ReturnValue -ne 0) { throw "Service registration failed ($($result.ReturnValue))" }
    try {
        Show-Progress 70 "Configuring service account and permissions"
        Grant-InstanceAccess $install 'ReadAndExecute' 'ContainerInherit,ObjectInherit'
        if ($configDir -ine $install) {
            Grant-InstanceAccess $configDir 'ReadAndExecute' 'ContainerInherit,ObjectInherit'
        }
        # Storage control syncs both data_dir and its parent on initialization.
        Grant-InstanceAccess $state 'ReadAndExecute,Write' 'None'
        Assert-ManagedPath $data $true
        Grant-InstanceAccess $data 'Modify' 'ContainerInherit,ObjectInherit'
        Show-Progress 85 "Applying service recovery policy"
        Set-InstancePolicy
    } catch {
        Invoke-ServiceControl @('delete',$Name)
        throw
    }
}
if ($Automatic) { Set-Service -Name $Name -StartupType Automatic }
$service = Get-Instance
if (-not $service -or -not (Test-Path -LiteralPath $config) -or
    -not (Test-Path -LiteralPath $exe) -or -not (Test-Path -LiteralPath $data)) {
    throw 'Post-install verification failed.'
}
if ($Start) {
    Show-Progress 92 "Starting service $Name"
    if ((Get-Instance).State -eq 'Stopped') { Invoke-ServiceControl @('start',$Name) }
    Wait-Instance 'Running'
    Show-Progress 100 "Service running"
} else {
    Show-Progress 100 "Installation complete (service is stopped)"
}
Write-Output "Service $Name installed. Review $config and use Start-Service $Name."
Write-Output "  Service name  : $Name"
Write-Output "  Server copy   : $exe"
Write-Output "  Configuration : $config"
Write-Output "  Data directory: $data"
Write-Output "  Listen address: ${displayHost}:$displayPort"
$finalService = Get-Instance
Write-Output "  Service auto-start: $(if ($finalService.StartMode -eq 'Auto') { 'Automatic' } else { $finalService.StartMode })"
Write-Output "  Service state : $($finalService.State)"
if ($script:InteractiveMode -and -not $existing -and (-not $known -or $freshConfig)) {
    Write-Output "  Root password : ******** (stored in $config)"
}
if ($Start) {
    Write-Output "Installation complete. Service $Name is running."
} else {
    Write-Output "Installation complete. Service $Name is installed."
}
