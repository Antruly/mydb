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
    [Parameter(ParameterSetName='Install')][switch]$AllowExistingDataDir,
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
$script:AllowExistingDataDir = [bool]$AllowExistingDataDir
$script:ApprovedExistingDataDir = ''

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

function Assert-DataDirectoryAvailable([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return }
    Assert-ManagedPath $Path $true
    if ($script:AllowExistingDataDir -or
        ($script:ApprovedExistingDataDir -and $Path -ieq $script:ApprovedExistingDataDir)) {
        return
    }
    $count = @((Get-Item -Force -LiteralPath $Path).EnumerateFileSystemInfos()).Count
    if ($script:InteractiveMode -and $count -eq 0) {
        Write-Host "Data directory exists and is empty: $Path (using it as-is)."
        $script:ApprovedExistingDataDir = $Path
        return
    }
    if ($script:InteractiveMode) {
        Write-Host ''
        Write-Host "Data directory already exists: $Path ($count entries)."
        Write-Host 'Existing files will be preserved and used by the service; nothing will be deleted.'
        $answer = Read-ConfirmationWithBack 'Use this existing data directory?' $false
        if ($answer -eq 'yes') {
            $script:ApprovedExistingDataDir = $Path
            return
        }
    }
    throw "Data directory already exists: $Path. Choose a new directory or review it manually, or pass -AllowExistingDataDir."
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
    $values = @{ host = '127.0.0.1'; port = '8738'; data_dir = $null; root_password = $null }
    foreach ($line in [IO.File]::ReadAllLines($Path)) {
        if ($line -match '^\s*(host|port|data_dir|root_password)\s*=\s*(.+?)\s*$') {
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
        $value = (Read-Host ("{0}{1} (0=back)" -f $Prompt, $hint)).Trim()
        if ($value -eq '0') { return $null }
        if ($value -eq '' -and -not [string]::IsNullOrEmpty($Default)) { $value = $Default }
        try {
            & $Validator $value
            return $value
        } catch {
            Write-Host $_.Exception.Message
        }
    }
}

function Read-ConfirmationWithBack([string]$Prompt, [bool]$DefaultYes) {
    $hint = if ($DefaultYes) { 'Y/n' } else { 'y/N' }
    while ($true) {
        $answer = (Read-Host ("{0} [{1}] (0=back)" -f $Prompt, $hint)).Trim().ToLowerInvariant()
        if ($answer -eq '0') { return 'back' }
        if ($answer -eq '') { return $(if ($DefaultYes) { 'yes' } else { 'no' }) }
        if ($answer -in @('y','yes')) { return 'yes' }
        if ($answer -in @('n','no')) { return 'no' }
        Write-Host 'Please answer y or n, or 0 to go back.'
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
        $selection = (Read-Host ("Select instance number or name [1] (0=exit)")).Trim()
        if ($selection -eq '0') { return $null }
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
            while ($true) {
                $chosen = Select-InstalledInstance
                if ([string]::IsNullOrEmpty($chosen)) { return }
                $Name = $chosen
                $mode = ''
                while ($mode -notin @('0','1','2')) {
                    Write-Host ''
                    Write-Host "Selected instance: $Name"
                    Write-Host 'Uninstall mode:'
                    Write-Host '  [1] Keep configuration and data, stop the service and uninstall'
                    Write-Host '  [2] Cancel'
                    $mode = (Read-Host 'Select [1] (0=back to instance selection)').Trim()
                    if ($mode -eq '') { $mode = '1' }
                }
                if ($mode -eq '1') { break }
                if ($mode -eq '2') { return }
            }
            $Uninstall = $true
        } else {
            $Name = Read-ValidatedLine 'Service instance name' $Name {
                param($v)
                if ($v -notmatch '^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$') {
                    throw 'Use 1-64 ASCII letters, digits, hyphens or underscores, starting with a letter or digit.'
                }
            }
            if ([string]::IsNullOrEmpty($Name)) { return }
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
        $existingStep = 0
        while ($existingStep -lt 3) {
            switch ($existingStep) {
                0 {
                    $answer = Read-ConfirmationWithBack 'Keep the existing configuration and data?' $true
                    if ($answer -eq 'back') { return }
                    if ($answer -eq 'no') { Write-Host 'Operation cancelled.'; return }
                    $existingStep = 1
                }
                1 {
                    $answer = Read-ConfirmationWithBack 'Enable service auto-start (Automatic at boot)?' $false
                    if ($answer -eq 'back') { $existingStep = 0; break }
                    $Automatic = ($answer -eq 'yes')
                    $existingStep = 2
                }
                2 {
                    $answer = Read-ConfirmationWithBack 'Start the service now?' $true
                    if ($answer -eq 'back') { $existingStep = 1; break }
                    $Start = ($answer -eq 'yes')
                    $existingStep = 3
                }
            }
        }
    }
    if ($Uninstall -and $script:InteractiveMode) {
        Write-Host ''
        Write-Host 'Selected instance:'
        Write-Host "  Service name  : $Name"
        Write-Host "  Server copy   : $($existingPaths.Exe)"
        Write-Host "  Configuration : $config"
        Write-Host "  Data directory: $data"
    }
} elseif ($Interactive -and -not $Uninstall) {
    $defaultData = Join-Path $defaultState 'data'
    $wInstall = $defaultInstall
    $wConfig = $null
    $wData = $defaultData
    $wBind = '127.0.0.1'
    $wPort = '8738'
    $wAuto = $false
    $wStart = $true
    $passwordCandidate = ''
    $step = 1
    while ($step -lt 11) {
        switch ($step) {
            1 {
                $v = Read-ValidatedLine 'Install directory' $wInstall {
                    param($x)
                    Convert-ToAbsolutePath $x 'Install directory' | Out-Null
                }
                if ($null -eq $v) { return }
                $wInstall = $v
                $step = 2
            }
            2 {
                $defaultConfig = if ($null -ne $wConfig) { $wConfig } else { $wInstall }
                $v = Read-ValidatedLine 'Configuration directory' $defaultConfig {
                    param($x)
                    Convert-ToAbsolutePath $x 'Configuration directory' | Out-Null
                }
                if ($null -eq $v) { $step = 1; break }
                $wConfig = $v
                $step = 3
            }
            3 {
                $script:ApprovedExistingDataDir = ''
                $v = Read-ValidatedLine 'Data directory' $wData {
                    param($x)
                    $p = Convert-ToAbsolutePath $x 'Data directory'
                    $parent = Split-Path -Parent $p
                    if ([string]::IsNullOrEmpty($parent) -or
                        [IO.Path]::GetPathRoot($parent).TrimEnd([char]'\') -ieq $parent.TrimEnd([char]'\')) {
                        throw 'Data directory must be inside a dedicated directory, for example D:\Wodenbase\data.'
                    }
                }
                if ($null -eq $v) { $step = 2; break }
                try { Assert-DataDirectoryAvailable $v }
                catch { Write-Host $_.Exception.Message; break }
                $wData = $v
                $step = 4
            }
            4 {
                $v = Read-ValidatedLine 'Listen address' $wBind {
                    param($x)
                    Assert-SafeBindAddress $x
                }
                if ($null -eq $v) { $step = 3; break }
                $wBind = $v
                $step = 5
            }
            5 {
                $v = Read-ValidatedLine 'Listen port' $wPort {
                    param($x)
                    $parsedPort = 0
                    if (-not [int]::TryParse($x, [ref]$parsedPort) -or $parsedPort -lt 1 -or $parsedPort -gt 65535) {
                        throw 'Port must be an integer between 1 and 65535.'
                    }
                }
                if ($null -eq $v) { $step = 4; break }
                $wPort = $v
                $step = 6
            }
            6 {
                $candidate = Read-PlainSecret 'Root password (leave blank to generate a random 48-hex password; 0=back)'
                if ($candidate -eq '0') { $step = 5; break }
                if ([string]::IsNullOrEmpty($candidate)) {
                    $RootPassword = ''
                    $passwordCandidate = ''
                    $step = 8
                    break
                }
                try { Assert-SafeRootPassword $candidate }
                catch { Write-Host $_.Exception.Message; break }
                $passwordCandidate = $candidate
                $step = 7
            }
            7 {
                $confirmation = Read-PlainSecret 'Confirm root password (0=back)'
                if ($confirmation -eq '0') { $passwordCandidate = ''; $step = 6; break }
                if ($passwordCandidate -cne $confirmation) {
                    Write-Host 'Passwords do not match. Please enter the root password again.'
                    $passwordCandidate = ''
                    $step = 6
                    break
                }
                $RootPassword = $passwordCandidate
                $passwordCandidate = ''
                $step = 8
            }
            8 {
                $answer = Read-ConfirmationWithBack 'Enable service auto-start (Automatic at boot)?' $false
                if ($answer -eq 'back') { $step = 6; break }
                $wAuto = ($answer -eq 'yes')
                $step = 9
            }
            9 {
                $answer = Read-ConfirmationWithBack 'Start the service after installation?' $true
                if ($answer -eq 'back') { $step = 8; break }
                $wStart = ($answer -eq 'yes')
                $step = 10
            }
            10 {
                Write-Host ''
                Write-Host 'Installation summary:'
                Write-Host "  Service name       : $Name"
                Write-Host "  Install directory  : $wInstall"
                Write-Host "  Configuration dir  : $wConfig"
                Write-Host "  Configuration file : $(Join-Path $wConfig 'wodenbase.cnf')"
                Write-Host "  Data directory     : $wData"
                Write-Host "  Listen address     : ${wBind}:$wPort"
                if ([string]::IsNullOrEmpty($RootPassword)) {
                    Write-Host '  Root password      : ******** (generated, stored in config)'
                } else {
                    Write-Host '  Root password      : ********'
                }
                Write-Host "  Service auto-start : $(if ($wAuto) { 'yes' } else { 'no' })"
                Write-Host "  Start after install: $(if ($wStart) { 'yes' } else { 'no' })"
                Write-Host ''
                $answer = Read-ConfirmationWithBack 'Proceed with installation?' $true
                if ($answer -eq 'back') { $step = 9; break }
                if ($answer -ne 'yes') {
                    Write-Host 'Installation cancelled.'
                    return
                }
                $step = 11
            }
        }
    }
    $install = $wInstall
    $configDir = $wConfig
    $data = $wData
    $BindAddress = $wBind
    $Port = [int]$wPort
    $Automatic = $wAuto
    $Start = $wStart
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
    Assert-DataDirectoryAvailable $data
    $defaultDataPath = Join-Path $defaultState 'data'
    if (($data -ieq $defaultDataPath) -and (Test-Path -LiteralPath $state)) {
        throw 'Existing installation or data directory has no installer record. Review manually.'
    }
}
$replaceExe = $false
$rewriteConfig = $false
$preserved = $null
$dataChanged = $false
if ($known) {
    $hash = [IO.File]::ReadAllText($marker).Trim()
    $configExists = Test-Path -LiteralPath $config
    if ($configExists) { $preserved = Read-ConfigValues $config }
    $preservedData = if ($preserved -and -not [string]::IsNullOrWhiteSpace($preserved.data_dir)) {
        $preserved.data_dir.Replace('/','\').TrimEnd([char]'\')
    } else { $null }
    $dataChanged = [string]::IsNullOrWhiteSpace($preservedData) -or
                   ($preservedData -ine $data.TrimEnd([char]'\'))
    if (-not $configExists) {
        if ($script:InteractiveMode -and -not $existing) {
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
    } elseif (-not (Test-Path -LiteralPath $state)) {
        if ($script:InteractiveMode -and -not $existing -and $dataChanged) {
            Write-Host ''
            Write-Host "Preserved configuration uses data directory $($preserved.data_dir), which is missing."
            Write-Host "A new configuration will be written to use $data; existing files are left untouched."
            if (-not (Read-Confirmation 'Rewrite the configuration for the new data directory?' $true)) {
                Write-Host 'Installation cancelled.'
                return
            }
            $rewriteConfig = $true
        } else {
            throw 'Preserved configuration or data location is missing. Review manually.'
        }
    }
    if ($script:InteractiveMode -and -not $existing -and $configExists -and
        -not $freshConfig -and -not $rewriteConfig) {
        $hostMatches = ($BindAddress -ieq $preserved.host)
        $portMatches = ([string]$Port -eq [string]$preserved.port)
        $passwordChanged = -not [string]::IsNullOrEmpty($RootPassword)
        if ($dataChanged -or -not $hostMatches -or -not $portMatches -or $passwordChanged) {
            Write-Host ''
            Write-Host 'Existing configuration differs from the selected values:'
            Write-Host "  Listener : $($preserved.host):$($preserved.port) -> ${BindAddress}:$Port"
            Write-Host "  Data dir : $($preserved.data_dir) -> $($data.Replace('\','/'))"
            Write-Host 'The new configuration will overwrite the preserved configuration file; existing data files are left untouched.'
            $answer = Read-ConfirmationWithBack 'Rewrite the configuration with the new values?' $true
            if ($answer -eq 'back') { return }
            if ($answer -ne 'yes') {
                Write-Host 'Installation cancelled.'
                return
            }
            $rewriteConfig = $true
        }
    }
    if ($rewriteConfig -and $dataChanged) { Assert-DataDirectoryAvailable $data }
    if (Test-Path -LiteralPath $exe) {
        $installedExeHash = (Get-FileHash -LiteralPath $exe).Hash
        if ($installedExeHash -ne $hash) {
            if ($freshConfig -or $rewriteConfig) {
                $replaceExe = $true
            } else {
                throw 'Installed executable changed. Review manually.'
            }
        }
    }
} else {
    $dataChanged = $true
}
if ($freshConfig) {
    if (Test-Path -LiteralPath $config) {
        throw "Configuration file already exists: $config. Review it manually."
    }
    Assert-DataDirectoryAvailable $data
}
if ($rewriteConfig -and $dataChanged) { Assert-DataDirectoryAvailable $data }
if ($known -and -not $freshConfig -and -not $rewriteConfig) {
    $displayHost = $preserved.host
    $displayPort = $preserved.port
} else {
    $displayHost = $BindAddress
    $displayPort = [string]$Port
}

$source = (Get-Item -LiteralPath $Binary).FullName
$sourceHash = (Get-FileHash -LiteralPath $source).Hash
if ($known -and -not $freshConfig -and -not $rewriteConfig -and
    $sourceHash -ne $hash) {
    throw 'Different binary. Upgrade manually.'
}
if ($known -and -not $freshConfig -and -not $rewriteConfig -and
    ($script:ExplicitPort -or $script:ExplicitBindAddress -or
     $script:ExplicitRootPassword)) {
    throw "Edit the preserved configuration ($config) instead of passing different install values."
}
$password = $RootPassword
if ([string]::IsNullOrEmpty($password) -and $rewriteConfig -and
    -not $dataChanged -and $preserved -and
    -not [string]::IsNullOrEmpty($preserved.root_password)) {
    $password = $preserved.root_password
}
if ([string]::IsNullOrEmpty($password)) {
    $bytes = New-Object byte[] 24
    $generator = [Security.Cryptography.RandomNumberGenerator]::Create()
    try { $generator.GetBytes($bytes) } finally { $generator.Dispose() }
    $password = [BitConverter]::ToString($bytes).Replace('-','')
}
if (-not $existing) {
    if (-not $known -or $freshConfig -or $rewriteConfig) {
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
if ($script:InteractiveMode -and -not $existing -and (-not $known -or $freshConfig -or $rewriteConfig)) {
    Write-Output "  Root password : ******** (stored in $config)"
}
if ($Start) {
    Write-Output "Installation complete. Service $Name is running."
} else {
    Write-Output "Installation complete. Service $Name is installed."
}
