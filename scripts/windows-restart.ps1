[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)]
    [ValidateSet('Enable', 'Disable', 'Start', 'Status')]
    [string] $Action,
    [string] $ControllerExe
)

$ErrorActionPreference = 'Stop'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$taskName = "Codex Agent Controller ($($identity.User.Value))"
$task = Get-ScheduledTask -TaskName $taskName -TaskPath '\' -ErrorAction SilentlyContinue

switch ($Action) {
    'Enable' {
        if ([string]::IsNullOrWhiteSpace($ControllerExe)) {
            throw 'Supply the installed controller executable path.'
        }
        $installed = Get-Item -LiteralPath $ControllerExe
        if ($installed.PSIsContainer -or $installed.Name -ne 'codex-monitor.exe') {
            throw 'Select the codex-monitor.exe installed by Codex Agent Controller.'
        }
        $taskAction = New-ScheduledTaskAction -Execute $installed.FullName -WorkingDirectory $installed.DirectoryName
        $trigger = New-ScheduledTaskTrigger -AtLogOn -User $identity.Name
        $principal = New-ScheduledTaskPrincipal -UserId $identity.Name -LogonType Interactive -RunLevel Limited
        $settings = New-ScheduledTaskSettingsSet -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) `
            -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew `
            -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
        if ($PSCmdlet.ShouldProcess($taskName, 'Enable same-user launch and restart')) {
            Register-ScheduledTask -TaskName $taskName -TaskPath '\' -Action $taskAction -Trigger $trigger `
                -Principal $principal -Settings $settings -Description 'Launch Codex Agent Controller in the signed-in user session.' -Force
        }
    }
    'Start' {
        if (!$task) { throw 'Enable the controller restart task first.' }
        if ($PSCmdlet.ShouldProcess($taskName, 'Start the controller through its restart task')) {
            Start-ScheduledTask -TaskName $taskName -TaskPath '\'
        }
    }
    'Disable' {
        if ($task -and $PSCmdlet.ShouldProcess($taskName, 'Remove the controller restart task')) {
            if ($task.State -eq 'Running') {
                throw 'Quit the controller before removing its restart task.'
            }
            Unregister-ScheduledTask -TaskName $taskName -TaskPath '\' -Confirm:$false
        }
    }
    'Status' {
        if ($task) {
            $task | Select-Object TaskName, State
        } else {
            'Controller restart task is disabled.'
        }
    }
}
