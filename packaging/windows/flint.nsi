; Compile via scripts/build-installer.ps1 using Unicode NSIS 3.
Unicode true
RequestExecutionLevel user
ManifestDPIAware true
!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"

!ifndef FLINT_VERSION
  !error "Missing FLINT_VERSION"
!endif
!ifndef BUNDLE_DIR
  !error "Missing BUNDLE_DIR"
!endif
!ifndef OUTPUT_FILE
  !error "Missing OUTPUT_FILE"
!endif
!ifndef PAYLOAD_LIST
  !error "Missing PAYLOAD_LIST"
!endif
!include "${PAYLOAD_LIST}"

!define APP_DIR "$LOCALAPPDATA\Programs\Flint"
!define ARP "Software\Microsoft\Windows\CurrentVersion\Uninstall\Flint"
!define PS '"$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -Command'
Name "Flint ${FLINT_VERSION}"
OutFile "${OUTPUT_FILE}"
InstallDir "${APP_DIR}"
SetCompressor /SOLID lzma
ShowInstDetails show
ShowUninstDetails show

!define MUI_PAGE_CUSTOMFUNCTION_LEAVE DirLeave
!define MUI_DIRECTORYPAGE_TEXT_TOP "$(DIR_PAGE_TEXT)"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!define MUI_UNCONFIRMPAGE_TEXT_TOP "卸载将关闭本目录的 Flint，取消其运行中的任务并停止服务。请先保存工作。所有对话历史、设置和项目文件均保留。"
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

LangString DIR_PAGE_TEXT ${LANG_SIMPCHINESE} "请选择 Flint 的安装位置（默认安装到当前用户目录，无需管理员权限）。请指定空目录或新建子目录。"
LangString DIR_PAGE_TEXT ${LANG_ENGLISH} "Choose where to install Flint (per-user by default, no admin required). Select an empty or new folder."

!macro SetupContext
  SetShellVarContext current
  SetRegView 64
  ; Pass the path as data, never as interpolated PowerShell source.
  System::Call 'kernel32::SetEnvironmentVariableW(w "FlintSetupRoot", w "$INSTDIR") i.r0'
  ${If} $0 == 0
    Abort "Cannot initialize the installation directory."
  ${EndIf}
!macroend

!macro CheckDirectory PATH
  System::Call 'kernel32::GetFileAttributesW(w "${PATH}") i.r0'
  ${If} $0 != -1
    IntOp $0 $0 & 0x400
    ${If} $0 != 0
      Abort "A linked directory was found. No files will be removed through a link."
    ${EndIf}
  ${EndIf}
!macroend

; Sets $R0 = 1 if $INSTDIR is a local non-root drive path without unsafe
; characters or traversal segments, otherwise 0.
!macro CheckInstallDirSyntax
  StrCpy $R0 0
  StrLen $1 $INSTDIR
  ${If} $1 > 3
    StrCpy $R9 $INSTDIR
    System::Call 'shlwapi::PathGetDriveNumberW(w R9) i.r2'
    StrCpy $3 $INSTDIR 2 1
    System::Call 'shlwapi::StrStrW(w R9, w ";") p.r4'
    System::Call `shlwapi::StrStrW(w R9, w '"') p.r5`
    System::Call 'shlwapi::StrStrW(w R9, w "\..\") p.r6'
    System::Call 'shlwapi::StrStrW(w R9, w "\.\") p.r7'
    StrCpy $8 $INSTDIR "" -3
    StrCpy $9 $INSTDIR "" -2
    ${If} $2 >= 0
    ${AndIf} $3 == ":\"
    ${AndIf} $4 == 0
    ${AndIf} $5 == 0
    ${AndIf} $6 == 0
    ${AndIf} $7 == 0
    ${AndIf} $8 != "\.."
    ${AndIf} $9 != "\."
      StrCpy $R8 $INSTDIR 3
      System::Call 'kernel32::GetDriveTypeW(w R8) i.R7'
      ; Allow DRIVE_REMOVABLE (2), DRIVE_FIXED (3), DRIVE_RAMDISK (6).
      ; Reject DRIVE_UNKNOWN (0), DRIVE_NO_ROOT_DIR (1), DRIVE_REMOTE (4), DRIVE_CDROM (5).
      ${If} $R7 == 2
      ${OrIf} $R7 == 3
      ${OrIf} $R7 == 6
        StrCpy $R0 1
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

; Sets $R0 = 0 if $INSTDIR is empty, 1 if non-empty, or 2 if unreadable.
Function CheckDirNonEmpty
  StrCpy $R0 0
  ClearErrors
  FindFirst $R1 $R2 "$INSTDIR\*.*"
  IfErrors unreadable
loop:
  ${If} $R2 == ""
    Goto close_find
  ${EndIf}
  ${If} $R2 != "."
  ${AndIf} $R2 != ".."
    StrCpy $R0 1
    Goto close_find
  ${EndIf}
  ClearErrors
  FindNext $R1 $R2
  IfErrors close_find loop
close_find:
  FindClose $R1
  Goto done
unreadable:
  StrCpy $R0 2
done:
  ClearErrors
FunctionEnd

Function ValidateInstallDir
  !insertmacro CheckInstallDirSyntax
  ${If} $R0 == 0
    ${If} ${Silent}
      SetErrorLevel 2
    ${EndIf}
    MessageBox MB_ICONSTOP "请选择有效的本地磁盘子目录（不可为磁盘根目录、网络映射盘、只读光驱或包含分号、引号、相对路径段）。" /SD IDOK
    Abort
  ${EndIf}
  StrCpy $R9 $INSTDIR
  System::Call 'kernel32::GetFileAttributesW(w R9) i.r4'
  ${If} $4 != -1
    IntOp $5 $4 & 0x400
    ${If} $5 != 0
      ${If} ${Silent}
        SetErrorLevel 2
      ${EndIf}
      MessageBox MB_ICONSTOP "安装目录不能是符号链接或目录联接，请重新选择。" /SD IDOK
      Abort
    ${EndIf}
    IntOp $5 $4 & 0x10
    ${If} $5 == 0
      ${If} ${Silent}
        SetErrorLevel 2
      ${EndIf}
      MessageBox MB_ICONSTOP "所选路径已存在同名文件，请选择空目录或新建子目录。" /SD IDOK
      Abort
    ${EndIf}
    Call CheckDirNonEmpty
    ${If} $R0 == 1
      ${If} ${Silent}
        SetErrorLevel 2
      ${EndIf}
      MessageBox MB_ICONSTOP "所选安装目录非空。请选择空目录或新建子目录，以免影响原有文件。" /SD IDOK
      Abort
    ${ElseIf} $R0 != 0
      ${If} ${Silent}
        SetErrorLevel 2
      ${EndIf}
      MessageBox MB_ICONSTOP "无法读取所选安装目录，请确认访问权限或更换其他目录。" /SD IDOK
      Abort
    ${EndIf}
  ${EndIf}
  ClearErrors
FunctionEnd

Function DirLeave
  Call ValidateInstallDir
FunctionEnd

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "Flint requires 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}
  SetShellVarContext current
  SetRegView 64
  ; If the caller explicitly passed /D=<path>, NSIS's startup parser strips /D=
  ; from $CMDLINE and silently falls back to the default InstallDir when the
  ; path is invalid (e.g. non-existent drive). Inspect the unmodified OS
  ; command line via GetCommandLineW to detect that mismatch and fail explicitly.
  System::Call 'kernel32::GetCommandLineW() p.r8'
  System::Call 'shlwapi::StrStrIW(p r8, w " /D=") p.r0'
  ${If} $0 != 0
    System::Call 'kernel32::lstrcpynW(t .r1, p r0, i ${NSIS_MAX_STRLEN})'
    StrCpy $1 $1 "" 4
    StrLen $2 $1
    ${If} $2 > 3
      StrCpy $3 $1 1 -1
      ${If} $3 == "\"
        StrCpy $1 $1 -1
      ${EndIf}
    ${EndIf}
    ${If} $1 != $INSTDIR
      ${If} ${Silent}
        SetErrorLevel 2
      ${EndIf}
      MessageBox MB_ICONSTOP "所选安装目录无效（驱动器不存在或路径不合法），请重新指定本地磁盘子目录。" /SD IDOK
      Abort
    ${EndIf}
  ${EndIf}
  ${If} $INSTDIR == ""
    StrCpy $INSTDIR "${APP_DIR}"
  ${EndIf}
  ClearErrors
  ReadRegStr $0 HKCU "${ARP}" "InstallLocation"
  ClearErrors
  ${If} $0 != ""
    ${If} ${Silent}
      SetErrorLevel 2
    ${EndIf}
    MessageBox MB_ICONSTOP "请先卸载旧版本后再安装。所有用户数据、对话历史和项目文件均会保留。" /SD IDOK
    Abort
  ${EndIf}
  ; In silent mode (/S), validate $INSTDIR before NSIS skips sections on an
  ; invalid /D= path (which would otherwise exit silently with code 0).
  ${If} ${Silent}
    Call ValidateInstallDir
  ${EndIf}
FunctionEnd

; Use the registry's unexpanded string and original kind. NSIS string buffers
; are too small for long PATH values. Exit 10 means no change was necessary.
!define PATH_READ `$$ErrorActionPreference='Stop'; $$k=[Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment'); $$v=$$k.GetValue('Path', $$null, 'DoNotExpandEnvironmentNames'); $$bin=$$env:FlintSetupRoot+'\bin'; $$kind=if ($$null -eq $$v) {'ExpandString'} else {$$k.GetValueKind('Path')}; if ($$kind -notin 'String','ExpandString') {exit 1};`

!macro NotifyPath
  SendMessage ${HWND_BROADCAST} ${WM_SETTINGCHANGE} 0 "STR:Environment" /TIMEOUT=3000
!macroend

Section "Flint Desktop + Daemon + CLI" Main
  SectionIn RO
  Call ValidateInstallDir
  !insertmacro SetupContext
  !insertmacro CheckPayloadDirectories
  ClearErrors
  SetOutPath "$INSTDIR"
  File /r "${BUNDLE_DIR}\*"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  IfErrors 0 +2
    Abort "无法写入所选安装目录，请确认当前用户具有写入权限或关闭占用程序后重试。"
  ClearErrors
  WriteRegStr HKCU "${ARP}" "DisplayName" "Flint"
  WriteRegStr HKCU "${ARP}" "DisplayVersion" "${FLINT_VERSION}"
  WriteRegStr HKCU "${ARP}" "Publisher" "Flint"
  WriteRegStr HKCU "${ARP}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${ARP}" "DisplayIcon" '"$INSTDIR\flint.exe",0'
  WriteRegStr HKCU "${ARP}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${ARP}" "NoModify" 1
  WriteRegDWORD HKCU "${ARP}" "NoRepair" 1
  IfErrors 0 +2
    Abort "Unable to register Flint for this account."
SectionEnd

Section "桌面快捷方式 / Desktop shortcut"
  SetOutPath "$INSTDIR"
  ClearErrors
  IfFileExists "$DESKTOP\Flint.lnk" done
  CreateShortcut "$DESKTOP\Flint.lnk" "$INSTDIR\flint.exe"
  IfErrors done
  WriteRegDWORD HKCU "${ARP}" "DesktopShortcut" 1
  done:
  ClearErrors
SectionEnd

Section "开始菜单 / Start menu"
  SetOutPath "$INSTDIR"
  ClearErrors
  IfFileExists "$SMPROGRAMS\Flint.lnk" done
  CreateShortcut "$SMPROGRAMS\Flint.lnk" "$INSTDIR\flint.exe"
  IfErrors done
  WriteRegDWORD HKCU "${ARP}" "StartShortcut" 1
  done:
  ClearErrors
SectionEnd

Section /o "命令行 / Add bin to user PATH"
  ClearErrors
  nsExec::Exec /TIMEOUT=15000 `${PS} "${PATH_READ} if ($$bin.Contains(';')) {exit 1}; if ([string]$$v -split ';' -contains $$bin) {exit 10}; if ($$v) {$$v+=';'}; $$k.SetValue('Path', $$v+$$bin, $$kind)"`
  Pop $0
  ${If} $0 == "0"
    WriteRegDWORD HKCU "${ARP}" "PathAdded" 1
    !insertmacro NotifyPath
  ${ElseIf} $0 != "10"
    MessageBox MB_ICONEXCLAMATION "Flint 已安装，但无法更新当前用户的 PATH。" /SD IDOK
  ${EndIf}
  ClearErrors
SectionEnd

Function un.onInit
  !insertmacro SetupContext
  ClearErrors
  ReadRegStr $0 HKCU "${ARP}" "InstallLocation"
  ClearErrors
  !insertmacro CheckInstallDirSyntax
  ${If} $0 == ""
  ${OrIf} $0 != $INSTDIR
  ${OrIf} $R0 == 0
    MessageBox MB_ICONSTOP "This uninstaller does not match the registered installation." /SD IDOK
    Abort
  ${EndIf}
  !insertmacro CheckPayloadDirectories
FunctionEnd

Function un.StopFlint
  ; The desktop endpoint is per user, not per installation. Check both the
  ; server's reply and the OS process image before dispatching daemon-stop --force.
  nsExec::Exec /TIMEOUT=25000 `${PS} "$$ErrorActionPreference='Stop'; $$root=$$env:FlintSetupRoot; $$cli=$$root+'\bin\flint.exe'; $$image=$$root+'\flint-daemon.exe'; $$p=@(Get-Process -Name flint-daemon -ErrorAction SilentlyContinue | Where-Object {$$_.Path -eq $$image}); if (!$$p.Count) {exit 0}; $$s=(& $$cli server-info | ConvertFrom-Json); if ($$LASTEXITCODE -ne 0 -or $$p.Count -ne 1 -or $$s.pid -ne $$p[0].Id -or $$s.executable.Replace('\\?\','') -ne $$image) {exit 1}; & $$cli daemon-stop --force | Out-Null; if ($$LASTEXITCODE -ne 0 -or !$$p[0].WaitForExit(8000)) {exit 1}"`
  Pop $0
  ${If} $0 != "0"
    Abort "无法确认或停止本目录的服务。请从托盘完全退出 Flint 后重试。"
  ${EndIf}

  ; WM_CLOSE can hide the app. Send the runner's tray Quit command (1002)
  ; only to a window owned by this exact GUI, including a hidden tray window.
  FindWindow $0 "FLUTTER_RUNNER_WIN32_WINDOW" "Flint"
  ${If} $0 != 0
    System::Call 'user32::GetWindowThreadProcessId(p r0, *i .r1)'
    nsExec::Exec /TIMEOUT=10000 `${PS} "if ((Get-Process -Id $1 -ErrorAction Stop).Path -ne ($$env:FlintSetupRoot+'\flint.exe')) {exit 1}"`
    Pop $2
    ${If} $2 == "0"
      SendMessage $0 ${WM_COMMAND} 1002 0 /TIMEOUT=3000
    ${EndIf}
  ${EndIf}
  nsExec::Exec /TIMEOUT=15000 `${PS} "Get-Process -Name flint,flint-daemon -ErrorAction SilentlyContinue | Where-Object {$$_.Path -in ($$env:FlintSetupRoot+'\flint.exe'),($$env:FlintSetupRoot+'\flint-daemon.exe')} | ForEach-Object {if (!$$_.WaitForExit(8000)) {exit 1}}; exit 0"`
  Pop $0
  ${If} $0 != "0"
    Abort "Flint 仍在运行。请从托盘完全退出后重试。"
  ${EndIf}
FunctionEnd

!macro RemoveFile PATH
  ClearErrors
  Delete "${PATH}"
  ${If} ${Errors}
    Abort "无法移除程序文件。请关闭 Flint 后重试。"
  ${EndIf}
!macroend

Section "Uninstall"
  DetailPrint "保留所有用户数据、对话历史和项目文件。"
  Call un.StopFlint
  ${If} ${FileExists} "$INSTDIR\flint-daemon.exe"
    nsExec::Exec /TIMEOUT=60000 '"$INSTDIR\flint-daemon.exe" uninstall-updates'
    Pop $0
    ${If} $0 != "0"
      Abort "无法移除升级文件，请关闭 Flint 后重试。"
    ${EndIf}
  ${EndIf}
  StrCpy $0 0
  ClearErrors
  ReadRegDWORD $0 HKCU "${ARP}" "PathAdded"
  ClearErrors
  ${If} $0 == 1
    nsExec::Exec /TIMEOUT=15000 `${PS} "${PATH_READ} $$parts=[Collections.Generic.List[string]]::new(); $$parts.AddRange([string[]]([string]$$v -split ';')); if (!$$parts.Remove($$bin)) {exit 10}; $$k.SetValue('Path', ($$parts -join ';'), $$kind)"`
    Pop $0
    ${If} $0 == "0"
      !insertmacro NotifyPath
    ${ElseIf} $0 != "10"
      Abort "无法更新当前用户的 PATH，请重试。"
    ${EndIf}
    DeleteRegValue HKCU "${ARP}" "PathAdded"
  ${EndIf}
  StrCpy $0 0
  ClearErrors
  ReadRegDWORD $0 HKCU "${ARP}" "DesktopShortcut"
  ClearErrors
  ${If} $0 == 1
    Delete "$DESKTOP\Flint.lnk"
  ${EndIf}
  StrCpy $0 0
  ClearErrors
  ReadRegDWORD $0 HKCU "${ARP}" "StartShortcut"
  ClearErrors
  ${If} $0 == 1
    Delete "$SMPROGRAMS\Flint.lnk"
  ${EndIf}
  ClearErrors
  !insertmacro RemovePayload
  Delete "$INSTDIR\Uninstall.exe"
  DeleteRegKey HKCU "${ARP}"
  ; Non-recursive by design. Leave any files not shipped by Flint in place.
  RMDir "$INSTDIR"
SectionEnd
