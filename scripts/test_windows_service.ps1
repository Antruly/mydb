#Requires -Version 5.1
#Requires -RunAsAdministrator
# Run only in a disposable Windows test VM with an extracted release package.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Package,
    [ValidatePattern('^wbTest[A-Za-z0-9_-]{1,48}$')][string]$Name = 'wbTest19837',
    [ValidateRange(1024,65535)][int]$Port = 19837,
    [ValidateSet('Full','BeforeReboot','AfterReboot')][string]$Phase = 'Full'
)
$ErrorActionPreference = 'Stop'
$installer = Join-Path $Package 'install-windows-service.ps1'
$client = Join-Path $Package 'wodenbase-cli.exe'
$base = Join-Path $env:ProgramFiles "Wodenbase-$Name"
$config = Join-Path $base 'wodenbase.cnf'
$data = Join-Path $env:ProgramData "Wodenbase-$Name\data"

function Assert-Check([bool]$Condition,[string]$Message) {
    if (-not $Condition) { throw $Message }
    Write-Output "PASS $Message"
}
function Invoke-TestSql([string]$Sql) {
    $result = & $client --no-config --host=127.0.0.1 "--port=$Port" --user=root --database=test --batch --skip-column-names "--execute=$Sql"
    if ($LASTEXITCODE -ne 0) { throw "SQL failed ($LASTEXITCODE)" }
    return $result
}
function Get-TestService {
    Get-CimInstance Win32_Service -Filter "Name='$Name'"
}
function Wait-TestStop {
    $controller = Get-Service -Name $Name
    try { $controller.WaitForStatus('Stopped',[TimeSpan]::FromMinutes(5)) }
    finally { $controller.Dispose() }
    Assert-Check ((Get-TestService).ExitCode -eq 0) 'clean SCM exit'
}
function Stop-TestProcess {
    $service = Get-TestService
    if ($service.State -ne 'Running' -or $service.ProcessId -le 0 -or
        $service.StartName -ne "NT SERVICE\$Name") { throw 'Unexpected test service' }
    $process = Get-Process -Id $service.ProcessId
    try {
        if ($process.Path -ne (Join-Path $base 'wodenbase.exe')) { throw 'Unexpected test process' }
        $process.Kill()
        if (-not $process.WaitForExit(30000)) { throw 'Test process did not exit' }
        return $service.ProcessId
    } finally { $process.Dispose() }
}
function Test-CrashRecovery {
    Invoke-TestSql 'CREATE TABLE crash_test(id INT PRIMARY KEY, v INT, KEY ix(v)); BEGIN; INSERT INTO crash_test VALUES(1,11),(2,22); COMMIT;'
    # Hold an open transaction in a separate client. The named lock signals
    # that both uncommitted writes have executed before the process exits.
    $sql = "BEGIN; UPDATE crash_test SET v=99 WHERE id=1; INSERT INTO crash_test VALUES(3,33); SELECT GET_LOCK('wb_svc_ready',0); SELECT SLEEP(180);"
    $argsLine = '--no-config --host=127.0.0.1 --port={0} --user=root --database=test --batch --execute="{1}"' -f $Port,$sql
    $writer = Start-Process -FilePath $client -ArgumentList $argsLine -PassThru -NoNewWindow
    try {
        $deadline = [DateTime]::UtcNow.AddMinutes(1)
        while ((Invoke-TestSql "SELECT IS_FREE_LOCK('wb_svc_ready')") -ne '0') {
            if ($writer.HasExited -or [DateTime]::UtcNow -ge $deadline) { throw 'Writer not ready' }
            Start-Sleep -Milliseconds 250
        }
        Assert-Check ((Invoke-TestSql 'SELECT SUM(v) FROM crash_test') -eq '33') 'pending writes isolated'
        $previous = Stop-TestProcess
        $timer = [Diagnostics.Stopwatch]::StartNew()
        do {
            Start-Sleep -Milliseconds 500
            $current = Get-TestService
            if ($timer.Elapsed.TotalMinutes -ge 5) { throw 'SCM did not restart the service' }
        } until ($current.State -eq 'Running' -and $current.ProcessId -gt 0 -and $current.ProcessId -ne $previous)
        Assert-Check ($writer.WaitForExit(30000)) 'interrupted client disconnected'
        Write-Output "PASS SCM restarted PID $previous as $($current.ProcessId) in $($timer.Elapsed.TotalSeconds) seconds"
    } finally {
        if (-not $writer.HasExited) { $writer.Kill() }
        $writer.Dispose()
    }
    Assert-Check ((Invoke-TestSql 'SELECT COUNT(*) FROM crash_test') -eq '2') 'uncommitted insert absent'
    Assert-Check ((Invoke-TestSql 'SELECT v FROM crash_test WHERE id=1') -eq '11') 'uncommitted update undone'
    Assert-Check ((Invoke-TestSql 'SELECT id FROM crash_test FORCE INDEX(ix) WHERE v=22') -eq '2') 'committed secondary key recovered'
    Assert-Check ((Invoke-TestSql 'SELECT COUNT(*) FROM crash_test FORCE INDEX(ix) WHERE v IN (33,99)') -eq '0') 'no uncommitted secondary keys'
    Invoke-TestSql 'INSERT INTO crash_test VALUES(3,44)'
    $null = Stop-TestProcess
    # Wait beyond the configured five-second retry. A second failure must
    # leave the service stopped until an operator explicitly starts it.
    Start-Sleep -Seconds 12
    $stopped = Get-TestService
    Assert-Check ($stopped.State -eq 'Stopped' -and $stopped.ExitCode -ne 0) 'no restart loop after second crash'
    Start-Service -Name $Name
    Assert-Check ((Invoke-TestSql 'SELECT SUM(v) FROM crash_test') -eq '77') 'post-recovery writes durable after second crash'
}
$original = $env:WB_CLI_PASSWORD
try {
    if ($Phase -ne 'AfterReboot') {
        if ((Get-TestService) -or (Test-Path -LiteralPath $base) -or (Test-Path -LiteralPath $data)) {
            throw 'Choose a fresh test instance name.'
        }
        & $installer -Name $Name -Port $Port
        $service = Get-TestService
        Assert-Check ($service.State -eq 'Stopped' -and $service.StartMode -eq 'Manual') 'manual idle installation'
        Assert-Check ($service.StartName -eq "NT SERVICE\$Name") 'instance virtual account'
        Assert-Check ($service.PathName -eq ('"{0}\wodenbase.exe" --windows-service {1} --config "{2}"' -f $base,$Name,$config)) 'config-only SCM command'
        $configHash = (Get-FileHash $config).Hash
        & $installer -Name $Name -Automatic -Start
        Assert-Check ((Get-FileHash $config).Hash -eq $configHash) 'repeat installation preserves config'
    }
    $service = Get-TestService
    Assert-Check ($service.StartMode -eq 'Auto' -and $service.State -eq 'Running' -and $service.StartName -eq "NT SERVICE\$Name") 'automatic service running'
    if ([IO.File]::ReadAllText($config) -notmatch '(?m)^root_password = ([0-9A-F]{48})\r?$') {
        throw 'Missing random initial password'
    }
    $env:WB_CLI_PASSWORD = $Matches[1]
    if ($Phase -ne 'AfterReboot') {
        Invoke-TestSql 'CREATE TABLE svc(id INT PRIMARY KEY, v INT, KEY(v)); INSERT INTO svc VALUES(1,17); BEGIN; INSERT INTO svc VALUES(2,42); ROLLBACK;'
        $oldPreference = $ErrorActionPreference
        try {
            $ErrorActionPreference = 'Continue'
            $reply = & $client --no-config --host=127.0.0.1 "--port=$Port" --user=root --execute=RESTART 2>&1
            $rejected = $LASTEXITCODE -ne 0 -and "$reply" -match '3707'
        } finally { $ErrorActionPreference = $oldPreference }
        Assert-Check $rejected 'RESTART rejected before shutdown with 3707'
        Assert-Check ((Invoke-TestSql 'SELECT COUNT(*) FROM svc') -eq '1') 'rollback and continued service'
        Stop-Service -Name $Name
        Wait-TestStop
        Start-Service -Name $Name
        Assert-Check ((Invoke-TestSql 'SELECT v FROM svc WHERE id=1') -eq '17') 'committed row after stop/start'
        Test-CrashRecovery
        if ($Phase -eq 'BeforeReboot') {
            Write-Output 'Reboot the test VM, then run AfterReboot with the same arguments.'
            return
        }
    }
    Assert-Check ((Invoke-TestSql 'SELECT SUM(v) FROM svc WHERE v >= 0') -eq '17') 'indexed data after restart'
    Invoke-TestSql 'SHUTDOWN'
    Wait-TestStop
    $saved = [IO.File]::ReadAllBytes($config)
    try {
        [IO.File]::AppendAllText($config,"invalid_service_option = 1" + [Environment]::NewLine)
        $failed = $false
        try { & $installer -Name $Name -Start } catch { $failed = $true }
        $service = Get-TestService
        Assert-Check ($failed -and $service.State -eq 'Stopped' -and $service.ExitCode -eq 1066) 'invalid configuration returns failure'
        $event = Get-EventLog -LogName Application -Source $Name -Newest 1
        Assert-Check ($event.ReplacementStrings[0] -match 'invalid_service_option') 'configuration error in Application log'
    } finally { [IO.File]::WriteAllBytes($config,$saved) }
    Start-Service -Name $Name
    & $installer -Name $Name -Uninstall
    Assert-Check (-not (Get-TestService) -and (Test-Path $data) -and (Test-Path $config)) 'uninstall retains configuration and data'
    & $installer -Name $Name -Start
    Assert-Check ((Invoke-TestSql 'SELECT SUM(v) FROM svc') -eq '17') 'reinstall retains database'
    & $installer -Name $Name -Uninstall
    & $installer -Name $Name -Uninstall
} finally {
    $env:WB_CLI_PASSWORD = $original
}
