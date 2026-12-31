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

!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!define MUI_UNCONFIRMPAGE_TEXT_TOP "卸载将关闭本目录的 Flint，取消其运行中的任务并停止服务。请先保存工作。所有对话历史、设置和项目文件均保留。"
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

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

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "Flint requires 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}
  ; Do not accept a command-line directory override.
  StrCpy $INSTDIR "${APP_DIR}"
  !insertmacro SetupContext
  !insertmacro CheckPayloadDirectories
  ReadRegStr $0 HKCU "${ARP}" "InstallLocation"
  ${If} $0 != ""
  ${OrIf} ${FileExists} "$INSTDIR\*.*"
    MessageBox MB_ICONSTOP "请先卸载旧版本，或移走安装目录中原有的文件。用户数据会保留。" /SD IDOK
    Abort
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
  SetOutPath "$INSTDIR"
  File /r "${BUNDLE_DIR}\*"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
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

Section /o "桌面快捷方式 / Desktop shortcut"
  IfFileExists "$DESKTOP\Flint.lnk" done
  CreateShortcut "$DESKTOP\Flint.lnk" "$INSTDIR\flint.exe"
  IfErrors done
  WriteRegDWORD HKCU "${ARP}" "DesktopShortcut" 1
  done:
SectionEnd

Section "开始菜单 / Start menu"
  IfFileExists "$SMPROGRAMS\Flint.lnk" done
  CreateShortcut "$SMPROGRAMS\Flint.lnk" "$INSTDIR\flint.exe"
  IfErrors done
  WriteRegDWORD HKCU "${ARP}" "StartShortcut" 1
  done:
SectionEnd

Section /o "命令行 / Add bin to user PATH"
  nsExec::Exec /TIMEOUT=15000 `${PS} "${PATH_READ} if ($$bin.Contains(';')) {exit 1}; if ([string]$$v -split ';' -contains $$bin) {exit 10}; if ($$v) {$$v+=';'}; $$k.SetValue('Path', $$v+$$bin, $$kind)"`
  Pop $0
  ${If} $0 == "0"
    WriteRegDWORD HKCU "${ARP}" "PathAdded" 1
    !insertmacro NotifyPath
  ${ElseIf} $0 != "10"
    MessageBox MB_ICONEXCLAMATION "Flint 已安装，但无法更新当前用户的 PATH。" /SD IDOK
  ${EndIf}
SectionEnd

Function un.onInit
  !insertmacro SetupContext
  ReadRegStr $0 HKCU "${ARP}" "InstallLocation"
  ${If} $0 != "${APP_DIR}"
  ${OrIf} $INSTDIR != "${APP_DIR}"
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
  ReadRegDWORD $0 HKCU "${ARP}" "PathAdded"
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
  ReadRegDWORD $0 HKCU "${ARP}" "DesktopShortcut"
  ${If} $0 == 1
    Delete "$DESKTOP\Flint.lnk"
  ${EndIf}
  ReadRegDWORD $0 HKCU "${ARP}" "StartShortcut"
  ${If} $0 == 1
    Delete "$SMPROGRAMS\Flint.lnk"
  ${EndIf}
  !insertmacro RemovePayload
  Delete "$INSTDIR\Uninstall.exe"
  DeleteRegKey HKCU "${ARP}"
  ; Non-recursive by design. Leave any files not shipped by Flint in place.
  RMDir "$INSTDIR"
SectionEnd
