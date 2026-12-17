@echo off
rem Runs once, at the end of Windows' unattended install (dockur/windows
rem copies this folder to C:\OEM). Turns on the OpenSSH server, so
rem scripts/windows-vm.sh drives the VM over SSH, and admits the key that
rem script made (C:\OEM\authorized_keys), as Windows wants for
rem administrators. The time zone is UTC: QEMU's clock is, and Windows
rem reads it as local time (Pacific, by default, put the clock 8 hours out
rem and every build's outputs after any source synced, so none rebuilt).
tzutil /s UTC
sc config w32time start= auto
net start w32time
w32tm /resync /force
powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0;" ^
  "Set-Service sshd -StartupType Automatic; Start-Service sshd;" ^
  "if (-not (Get-NetFirewallRule -Name sshd -ErrorAction SilentlyContinue)) { New-NetFirewallRule -Name sshd -DisplayName 'OpenSSH Server' -Enabled True -Direction Inbound -Protocol TCP -Action Allow -LocalPort 22 };" ^
  "Copy-Item C:\OEM\authorized_keys C:\ProgramData\ssh\administrators_authorized_keys -Force;" ^
  "icacls C:\ProgramData\ssh\administrators_authorized_keys /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F';" ^
  "New-ItemProperty -Path 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell -Value 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe' -PropertyType String -Force"
