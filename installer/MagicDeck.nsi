Unicode True
!include "MUI2.nsh"
!include "x64.nsh"
!include "LogicLib.nsh"

ManifestDPIAware true

!define APP_NAME "MagicDeck"
!define APP_PUBLISHER "MagicDeck"
!define APP_VERSION "0.6.0"
!define UNINSTALL_REG_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\MagicDeck"
!ifndef BUNDLE_DIR
!define BUNDLE_DIR "..\dist\MagicDeck"
!endif
!ifndef OUT_FILE
!define OUT_FILE "..\dist\MagicDeck-Setup-win-x64.exe"
!endif

Name "${APP_NAME}"
OutFile "${OUT_FILE}"
VIProductVersion "${APP_VERSION}.0"
VIFileVersion "${APP_VERSION}.0"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "ProductVersion" "${APP_VERSION}"
VIAddVersionKey "FileVersion" "${APP_VERSION}.0"
VIAddVersionKey "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey "LegalCopyright" "Copyright (c) MagicDeck contributors"
InstallDir "$PROGRAMFILES64\MagicDeck"
InstallDirRegKey HKLM "${UNINSTALL_REG_KEY}" "InstallLocation"
RequestExecutionLevel admin
ShowInstDetails show
ShowUninstDetails show

SetCompressor /SOLID lzma

!define MUI_ICON "..\resources\magicdeck.ico"
!define MUI_UNICON "..\resources\magicdeck.ico"
!define MUI_ABORTWARNING

!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_TEXT "立即启动 ${APP_NAME}"
!define MUI_FINISHPAGE_RUN_FUNCTION LaunchAgentElevated

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Var UpdatingMutexHandle

!macro DEFINE_MAGICDECK_LIFECYCLE UN
Function ${UN}AcquireUpdatingMutex
    StrCpy $UpdatingMutexHandle "0"
    System::Call 'kernel32::CreateMutexW(p 0, i 0, w "Global\MAGICDECK_UPDATING") p.r0'
    ${If} $0 = 0
        System::Call 'kernel32::CreateMutexW(p 0, i 0, w "Local\MAGICDECK_UPDATING") p.r0'
    ${EndIf}
    StrCpy $UpdatingMutexHandle $0
FunctionEnd

Function ${UN}ReleaseUpdatingMutex
    ${If} $UpdatingMutexHandle != ""
    ${AndIf} $UpdatingMutexHandle != "0"
        System::Call 'kernel32::CloseHandle(p $UpdatingMutexHandle)'
        StrCpy $UpdatingMutexHandle "0"
    ${EndIf}
FunctionEnd

Function ${UN}StopRunningMagicDeck
    ${If} $INSTDIR == ""
        Return
    ${EndIf}

    File "/oname=$PLUGINSDIR\stop-magicdeck.ps1" "stop-magicdeck.ps1"
    System::Call 'kernel32::SetEnvironmentVariableW(w "MD_INSTDIR", w "$INSTDIR")'
    StrCpy $1 "$SYSDIR\WindowsPowerShell\v1.0\powershell.exe"
    ${If} ${RunningX64}
    ${AndIf} ${FileExists} "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
        StrCpy $1 "$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe"
    ${EndIf}

    ; Stop UI before Agent (matching $INSTDIR only) so UI self-healing cannot respawn Agent,
    ; then send graceful WM_CLOSE to Agent and wait up to 2.5s for LUT/Gamma restore before /F.
    nsExec::ExecToStack '"$1" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "$PLUGINSDIR\stop-magicdeck.ps1"'
    Pop $0
    Pop $1
    System::Call 'kernel32::SetEnvironmentVariableW(w "MD_INSTDIR", p 0)'
FunctionEnd
!macroend

!insertmacro DEFINE_MAGICDECK_LIFECYCLE ""
!insertmacro DEFINE_MAGICDECK_LIFECYCLE "un."

Function .onInit
    InitPluginsDir
    StrCpy $UpdatingMutexHandle "0"
    ${If} ${RunningX64}
        SetRegView 64
    ${EndIf}
FunctionEnd

Function .onInstSuccess
    Call ReleaseUpdatingMutex
FunctionEnd

Function .onInstFailed
    Call ReleaseUpdatingMutex
FunctionEnd

Function un.onInit
    InitPluginsDir
    StrCpy $UpdatingMutexHandle "0"
    ${If} ${RunningX64}
        SetRegView 64
    ${EndIf}
FunctionEnd

Function un.onUninstSuccess
    Call un.ReleaseUpdatingMutex
FunctionEnd

Function un.onUninstFailed
    Call un.ReleaseUpdatingMutex
FunctionEnd

Function LaunchAgentElevated
    SetOutPath "$INSTDIR"
    Exec '"$INSTDIR\MagicDeck.exe" --tray'
FunctionEnd

Section "MagicDeck Core" SecMain
    SectionIn RO
    Call AcquireUpdatingMutex
    Call StopRunningMagicDeck

    SetOutPath "$INSTDIR"
    File "${BUNDLE_DIR}\MagicDeck.exe"
    File "..\LICENSE"
    File "..\THIRD-PARTY-NOTICES.md"

    ; Clean up legacy multi-crate / WinUI directories on upgrade
    RMDir /r "$INSTDIR\ui"
    RMDir /r "$INSTDIR\profiles"
    RMDir /r "$INSTDIR\cleanup"

    ; Ensure portable config/state/diagnostics directories exist and repair any legacy permissive Users ACLs
    ; so unprivileged users cannot tamper with elevated config, diagnostics, or takeover rollback state.
    CreateDirectory "$INSTDIR\config"
    CreateDirectory "$INSTDIR\state"
    CreateDirectory "$INSTDIR\diagnostics"
    nsExec::ExecToLog '"$SYSDIR\icacls.exe" "$INSTDIR\config" /inheritance:e /remove:g *S-1-5-32-545 /T /Q'
    Pop $0
    nsExec::ExecToLog '"$SYSDIR\icacls.exe" "$INSTDIR\state" /inheritance:e /remove:g *S-1-5-32-545 /T /Q'
    Pop $0
    nsExec::ExecToLog '"$SYSDIR\icacls.exe" "$INSTDIR\diagnostics" /inheritance:e /remove:g *S-1-5-32-545 /T /Q'
    Pop $0

    ; Reset working directory right before creating Start Menu & Desktop shortcuts (WorkDir = $INSTDIR).
    ; Shortcuts launch MagicDeck.exe with empty arguments so it ensures Agent is running and opens UI.
    SetOutPath "$INSTDIR"
    RMDir /r "$SMPROGRAMS\${APP_NAME}"
    CreateDirectory "$SMPROGRAMS\${APP_NAME}"
    CreateShortCut "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk" "$INSTDIR\MagicDeck.exe" "" "$INSTDIR\MagicDeck.exe" 0
    CreateShortCut "$SMPROGRAMS\${APP_NAME}\卸载 ${APP_NAME}.lnk" "$INSTDIR\Uninstall.exe" "" "$INSTDIR\Uninstall.exe" 0
    CreateShortCut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\MagicDeck.exe" "" "$INSTDIR\MagicDeck.exe" 0
    DeleteRegValue HKCU "Software\Classes\Local Settings\Software\Microsoft\Windows\Shell\MuiCache" "$INSTDIR\MagicDeck.exe.FriendlyAppName"

    WriteUninstaller "$INSTDIR\Uninstall.exe"

    ; Detect fresh install vs upgrade before overwriting UninstallString, then clean legacy
    ; \MagicDeck\MagicDeckAgent (or HKCU Run fallback) and register elevated `--tray` autostart.
    ReadRegStr $0 HKLM "${UNINSTALL_REG_KEY}" "UninstallString"
    ${If} $0 == ""
        StrCpy $1 "fresh"
    ${Else}
        StrCpy $1 "upgrade"
    ${EndIf}

    WriteRegStr HKLM "SOFTWARE\MagicDeck" "InstallLocation" "$INSTDIR"
    WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "DisplayName" "${APP_NAME}"
    WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "Publisher" "${APP_PUBLISHER}"
    WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "DisplayVersion" "${APP_VERSION}"
    WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "DisplayIcon" "$INSTDIR\MagicDeck.exe,0"
    WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "InstallLocation" "$INSTDIR"
    WriteRegStr HKLM "${UNINSTALL_REG_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
    WriteRegDWORD HKLM "${UNINSTALL_REG_KEY}" "NoModify" 1
    WriteRegDWORD HKLM "${UNINSTALL_REG_KEY}" "NoRepair" 1

    nsExec::ExecToLog '"$INSTDIR\MagicDeck.exe" --reconcile-autostart $1'
    Pop $0
    Call ReleaseUpdatingMutex
SectionEnd

Section "Uninstall"
    ; Do not remove the only rollback tool for an installation with an automatic takeover journal.
    ${If} ${FileExists} "$INSTDIR\state\login-takeover.json"
    ${AndIf} ${FileExists} "$INSTDIR\state\takeover-backup.json"
        MessageBox MB_OK|MB_ICONEXCLAMATION "请先在 MagicDeck 设置中回退原厂，确认自动接管已关闭，然后重新运行卸载程序。" /SD IDOK
        Abort
    ${EndIf}
    Call un.AcquireUpdatingMutex
    Call un.StopRunningMagicDeck
    ${If} ${FileExists} "$INSTDIR\state\login-takeover.json"
        ${If} ${FileExists} "$INSTDIR\state\takeover-backup.json"
            MessageBox MB_OK|MB_ICONEXCLAMATION "检测到接管恢复记录。请打开 MagicDeck 回退原厂后再卸载。" /SD IDOK
            Call un.ReleaseUpdatingMutex
            Abort
        ${EndIf}
        Delete "$INSTDIR\state\login-takeover.json"
        ${If} ${FileExists} "$INSTDIR\state\login-takeover.json"
            MessageBox MB_OK|MB_ICONEXCLAMATION "未能清除自动接管授权。安装内容已保留，请重试。" /SD IDOK
            Call un.ReleaseUpdatingMutex
            Abort
        ${EndIf}
    ${EndIf}

    ; Remove MagicDeck autostart Scheduled Task and legacy HKCU Run entry (never touch HONOR tasks).
    nsExec::ExecToLog '"$SYSDIR\schtasks.exe" /Delete /TN "\MagicDeck" /F'
    Pop $0
    nsExec::ExecToLog '"$SYSDIR\schtasks.exe" /Delete /TN "\MagicDeck\MagicDeckAgent" /F'
    Pop $0
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "MagicDeck"

    Delete "$DESKTOP\${APP_NAME}.lnk"
    RMDir /r "$SMPROGRAMS\${APP_NAME}"

    Delete "$INSTDIR\MagicDeck.exe"
    Delete "$INSTDIR\LICENSE"
    Delete "$INSTDIR\THIRD-PARTY-NOTICES.md"
    Delete "$INSTDIR\Uninstall.exe"
    RMDir /r "$INSTDIR\ui"
    RMDir /r "$INSTDIR\profiles"
    RMDir /r "$INSTDIR\cleanup"
    RMDir /r "$INSTDIR\Logs"
    RMDir /r "$INSTDIR\config"
    RMDir /r "$INSTDIR\diagnostics"

    ; Preserve takeover-backup.json if an active/unresolved HONOR service takeover backup still exists.
    ${If} ${FileExists} "$INSTDIR\state\takeover-backup.json"
        DetailPrint "保留未清理的接管备份文件: $INSTDIR\state\takeover-backup.json"
        Delete "$INSTDIR\state\last-state.json"
        Delete "$INSTDIR\state\helper-generation.json"
        RMDir "$INSTDIR\state"
    ${Else}
        RMDir /r "$INSTDIR\state"
    ${EndIf}
    RMDir "$INSTDIR"

    DeleteRegKey HKLM "SOFTWARE\MagicDeck"
    DeleteRegKey HKLM "${UNINSTALL_REG_KEY}"
    DeleteRegValue HKCU "Software\Classes\Local Settings\Software\Microsoft\Windows\Shell\MuiCache" "$INSTDIR\MagicDeck.exe.FriendlyAppName"
    Call un.ReleaseUpdatingMutex
SectionEnd
