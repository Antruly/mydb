# Windows service

Use the installer included in Windows packages built with service support.
Older packages, including 1.1.1, do not have the service entry point. Keep
the script and server from the same build. For a source build, use
[scripts/install-windows-service.ps1](../scripts/install-windows-service.ps1)
with `-Binary` pointing to the built server.

## Install

Verify the archive, extract it to a local NTFS volume and open an elevated
64-bit Windows PowerShell 5.1 prompt in the extracted directory.

```powershell
.\install-windows-service.ps1
Get-Service wodenbase
```

Or double-click `install-wodenbase-service.bat` (it requests elevation) for the
guided installer. The guided flow prompts for the service instance name,
installation/config/data directories, listen address, port, root password and
whether to enable service auto-start, shows an installation summary for
confirmation, displays progress, verifies the result and can start the service
when installation completes. Enter `0` at any interactive question to return to
the previous step. Defaults are the current Program Files/ProgramData paths,
`127.0.0.1:8738` and a generated 48-hex root password. A separate
`uninstall-wodenbase-service.bat` guides removal: it lists installed Wodenbase
service instances, asks which instance to remove, keeps configuration and data,
stops the service, removes it with a progress bar and reports the preserved
paths.

Installation leaves the service stopped with manual startup unless `-Start` or
the guided flow starts it. Review the configuration before starting it. Default
locations on a standard installation are shown below. The installer uses the
Windows Program Files and ProgramData known folders unless custom paths are
supplied.

| Item | Default |
| --- | --- |
| Service and virtual account | `wodenbase` and `NT SERVICE\wodenbase` |
| Server copy | `C:\Program Files\Wodenbase-wodenbase\wodenbase.exe` |
| Configuration | `C:\Program Files\Wodenbase-wodenbase\wodenbase.cnf` |
| Data | `C:\ProgramData\Wodenbase-wodenbase\data` |
| Error log | `system\logs\wodenbase.err` under the data directory |
| Listener | `127.0.0.1:8738` |
| Durability | `strict` |

Administrators and SYSTEM manage the installation. The virtual account has
read and execute access to the installation and Modify access to its database.
It also needs write access to the instance-specific parent of the data
directory to flush directory metadata during initialization.
Read the random initial `root_password` from the private configuration as an
administrator. It initializes new accounts only. The installer never migrates
the quick-start database or resets existing credentials.

```powershell
Start-Service wodenbase
.\wodenbase-cli.exe --no-config -h127.0.0.1 -P8738 -uroot -p -e 'SELECT 1' test
Set-Service -Name wodenbase -StartupType Automatic
Restart-Service wodenbase
Stop-Service wodenbase
```

For another instance, specify an unused service name and port. The two
activation switches are independent. This example enables boot startup and
starts the newly installed service immediately.

```powershell
.\install-windows-service.ps1 -Name analytics -Port 8740 -Automatic -Start
```

Use 1–64 ASCII letters, digits, hyphens or underscores, starting with a letter
or digit. Each instance has its own account and directories (replace the
last `wodenbase` in each directory name with the instance name). Use the
same spelling for all operations. Repeat installation with the same binary
and name preserves configuration, data and activation state unless activation
is requested. Use `-Port` only when creating a new configuration. Name,
installation or binary conflicts require manual review.

### Custom paths and defaults

The installer accepts optional parameters for non-default locations and
configuration values. Each path must be an absolute local-drive path (UNC,
network and drive-root paths are rejected). Directories created by the
installer receive private ACLs and the `NT SERVICE\<Name>` account receives
access as described above. Existing installation and configuration directories
without an installer record are rejected unless they are the dedicated parent of
a custom data directory. If the selected data directory already exists, nothing
is deleted: an empty directory is used as-is, a non-empty directory asks for
confirmation in the guided installer (or requires `-AllowExistingDataDir` in
unattended mode), and the service account is granted access to the existing
files. This supports reusing an existing Wodenbase data directory or retrying
after an interrupted installation. The data directory must be separate from the
installation and configuration directories and must be inside a dedicated
parent directory (for example `D:\Wodenbase\data`, not `D:\data`).

| Parameter | Default | Description |
| --- | --- | --- |
| `-InstallDir` | `C:\Program Files\Wodenbase-<Name>` | Server binary, installer marker and default configuration directory |
| `-ConfigDir` | `-InstallDir` | Directory for `wodenbase.cnf` |
| `-DataDir` | `C:\ProgramData\Wodenbase-<Name>\data` | Database data directory; its parent gets the virtual-account directory-flush permission |
| `-BindAddress` | `127.0.0.1` | IPv4 or IPv6 listen address written to `host` |
| `-Port` | `8738` | TCP listen port |
| `-RootPassword` | random 48-hex value | Initial root password, 8–128 printable characters without whitespace, quotes or backslashes; the guided installer asks for it twice and masks it in summaries |
| `-AllowExistingDataDir` | off | Unattended install: reuse an existing data directory without prompting (guided installer asks interactively instead) |

```powershell
.\install-windows-service.ps1 -Name wodenbase `
  -InstallDir 'D:\Wodenbase\app' `
  -ConfigDir 'D:\Wodenbase\config' `
  -DataDir 'D:\Wodenbase\data' `
  -BindAddress 127.0.0.1 -Port 8740 -RootPassword 'ChangeMe-2026' -Automatic -Start
```

Custom paths are recorded in the service command (`--config`) and the
configuration (`data_dir`). `-Uninstall` and repeat installation derive the
existing paths from the registered service, so `-Name` alone is sufficient
once the service exists. When the service is absent after a data-preserving
uninstall, pass the same custom path parameters to reuse the preserved
instance. In the guided installer, if an installer record exists without its
configuration at the new configuration directory, or the selected data
directory differs from the preserved configuration, the installer asks before
creating or rewriting the configuration; existing data files are left untouched. Changing `-Port`, `-BindAddress` or `-RootPassword` after the initial
installation still requires editing the preserved configuration.

### Guided uninstall

`uninstall-wodenbase-service.bat` (or `install-wodenbase-service.bat` menu `[2]`)
first lists installed Wodenbase instances and asks which one to uninstall. It
keeps configuration and data, stops the service, removes the registration and
server copy with a progress bar, and reports the preserved paths. The
non-interactive form is
`./install-windows-service.ps1 -Name <instance> -Uninstall`.

## Configuration and lifecycle

Use [startup configuration](configuration.md) for database settings. Supply
an absolute `data_dir`. Other relative paths resolve against the directory
containing the service configuration. Check machine-wide `WB_*` environment
variables, which take precedence over file settings. To adopt existing data,
stop the original server, verify format compatibility and grant the instance
account the required access before changing the configuration. Changes take
effect on restart.

SCM starts the installed executable with the internal `--windows-service`
entry point and an absolute configuration file. Service startup completes
after recovery, listener setup and TLS initialization. Verify access with SQL.
For failures check `sc.exe query wodenbase`, the Windows Application event log
under the service name (event 1, see the event data), and the database error log.
If activation fails, the registration is retained for repair and retry.

Windows stop, preshutdown and shutdown requests use normal connection drain,
rollback and checkpoint processing. The preshutdown budget is five minutes.
OS shutdown deadlines can interrupt long operations. The next start then
uses normal crash recovery. SCM retries an unexpected process exit once after
five seconds, with the failure count reset after a day without failures.
A controlled SQL `SHUTDOWN` leaves the service stopped. Use `Restart-Service`
for process replacement. SQL `RESTART` and `FORCE_RESYNC` operations requiring
self-restart return error 3707 before stopping the service. Foreground Windows
execution retains its normal restart behavior.

## Uninstall

```powershell
.\install-windows-service.ps1 -Uninstall
.\install-windows-service.ps1 -Name analytics -Uninstall
```

Uninstall verifies the installed instance, waits for it to stop, removes its
registration and server copy, and keeps the configuration, installer record
and data. Close outstanding service management handles if deletion is pending.
To reuse the preserved instance, reinstall the same binary using the same
name without `-Port`. This script does not perform upgrades or migrations.
