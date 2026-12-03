; Clack per-user Windows NSIS installer.
; Installs into $LOCALAPPDATA\Programs\Clack (no UAC prompt), registers Clack on user PATH
; via `clack.exe --update-user-path` (avoiding NSIS's 1024-char ReadRegStr limit), creates a
; Start Menu shortcut, and supports `/UPDATE` + `/P` passive self-update handoff.

Unicode true
ManifestDPIAware true
ManifestDPIAwareness PerMonitorV2
SetCompressor /SOLID lzma

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"
!include "WinMessages.nsh"

!ifndef VERSION
  !define VERSION "0.1.0"
!endif
!ifndef VERSION_QUAD
  !define VERSION_QUAD "0.1.0.0"
!endif
!ifndef EXE_PATH
  !define EXE_PATH "..\target\release\clack.exe"
!endif
!ifndef ICON_PATH
  !define ICON_PATH "..\dist-release\clack.ico"
!endif
!ifndef LICENSE_PATH
  !define LICENSE_PATH "..\LICENSE"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\dist-release\Clack_${VERSION}_x64-setup.exe"
!endif

!define PRODUCTNAME "Clack"
!define MANUFACTURER "Augustas Alminas"
!define HOMEPAGE "https://github.com/augustas-alminas/clack"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCTNAME}"
!define RUNKEY "Software\Microsoft\Windows\CurrentVersion\Run"
!define ERROR_SHARING_VIOLATION 32

Var UpdateMode
Var PassiveMode

Name "${PRODUCTNAME}"
BrandingText "${PRODUCTNAME} ${VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\${PRODUCTNAME}"
InstallDirRegKey HKCU "${UNINSTKEY}" "InstallLocation"
RequestExecutionLevel user

VIProductVersion "${VERSION_QUAD}"
VIAddVersionKey "ProductName" "${PRODUCTNAME}"
VIAddVersionKey "FileDescription" "${PRODUCTNAME} Setup"
VIAddVersionKey "CompanyName" "${MANUFACTURER}"
VIAddVersionKey "LegalCopyright" "Copyright (c) 2026 ${MANUFACTURER}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

!define MUI_ICON "${ICON_PATH}"
!define MUI_UNICON "${ICON_PATH}"
!define MUI_ABORTWARNING

!define MUI_WELCOMEPAGE_TEXT "Setup will install ${PRODUCTNAME} into your user folder and add clack.exe to your user PATH.$\r$\n$\r$\nClick Next to continue."
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_WELCOME

!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_LICENSE "${LICENSE_PATH}"

!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_DIRECTORY

!insertmacro MUI_PAGE_INSTFILES

!define MUI_FINISHPAGE_RUN "$INSTDIR\clack.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch ${PRODUCTNAME}"
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

; Ask any running instance of Clack to quit cleanly and wait for clack.exe to unlock.
!macro ClackStopAndWait exePath
  ${If} ${FileExists} "${exePath}"
    DetailPrint "Stopping running ${PRODUCTNAME} instance..."
    ExecWait '"${exePath}" --quit' $0
    StrCpy $R4 0
    ${Do}
      StrCpy $2 "${exePath}"
      System::Call 'kernel32::CreateFileW(w r2, i 0x40000000, i 0, p 0, i 3, i 0x80, p 0) p .r0 ?e'
      Pop $1
      ${If} $0 == "error"
        ${ExitDo}
      ${EndIf}
      ${If} $0 <> -1
        ${If} $0 <> 0
          System::Call 'kernel32::CloseHandle(p r0)'
        ${EndIf}
        ${ExitDo}
      ${EndIf}
      ${If} $1 <> ${ERROR_SHARING_VIOLATION}
        ${ExitDo}
      ${EndIf}
      ${If} $R4 >= 80
        ${ExitDo}
      ${EndIf}
      Sleep 100
      IntOp $R4 $R4 + 1
    ${Loop}
  ${EndIf}
!macroend

Function .onInit
  StrCpy $UpdateMode 0
  StrCpy $PassiveMode 0

  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/UPDATE" $R1
  ${IfNot} ${Errors}
    StrCpy $UpdateMode 1
  ${EndIf}
  ClearErrors
  ${GetOptions} $R0 "/P" $R1
  ${IfNot} ${Errors}
    StrCpy $PassiveMode 1
  ${EndIf}
FunctionEnd

Function SkipIfPassive
  ${If} $PassiveMode = 1
    Abort
  ${EndIf}
FunctionEnd

Section "Install"
  SetShellVarContext current
  SetOutPath "$INSTDIR"

  !insertmacro ClackStopAndWait "$INSTDIR\clack.exe"

  File "${EXE_PATH}"
  File "${LICENSE_PATH}"

  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Start Menu shortcut
  CreateShortCut "$SMPROGRAMS\${PRODUCTNAME}.lnk" "$INSTDIR\clack.exe" "" "$INSTDIR\clack.exe" 0

  ; Add $INSTDIR to user PATH without NSIS 1024-char truncation
  StrCpy $1 "$INSTDIR"
  System::Call 'Kernel32::SetEnvironmentVariableW(w "CLACK_INSTDIR", w r1)'
  ExecWait '"$INSTDIR\clack.exe" --update-user-path add' $0
  ${If} $0 = 0
    SendMessage ${HWND_BROADCAST} ${WM_WININICHANGE} 0 "STR:Environment" /TIMEOUT=5000
  ${EndIf}

  ; Add / Remove Programs metadata (per-user)
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayName" "${PRODUCTNAME}"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTKEY}" "Publisher" "${MANUFACTURER}"
  WriteRegStr HKCU "${UNINSTKEY}" "URLInfoAbout" "${HOMEPAGE}"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayIcon" "$INSTDIR\clack.exe,0"
  WriteRegStr HKCU "${UNINSTKEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTKEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoRepair" 1

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINSTKEY}" "EstimatedSize" "$0"

  ; In passive / update mode, relaunch Clack quietly in the tray and exit automatically.
  ${If} $UpdateMode = 1
  ${OrIf} $PassiveMode = 1
    Exec '"$INSTDIR\clack.exe" --background'
    SetAutoClose true
  ${EndIf}
SectionEnd

Section "Uninstall"
  SetShellVarContext current

  !insertmacro ClackStopAndWait "$INSTDIR\clack.exe"

  ; Remove $INSTDIR from user PATH while clack.exe is still present
  ${If} ${FileExists} "$INSTDIR\clack.exe"
    StrCpy $1 "$INSTDIR"
    System::Call 'Kernel32::SetEnvironmentVariableW(w "CLACK_INSTDIR", w r1)'
    ExecWait '"$INSTDIR\clack.exe" --update-user-path remove' $0
    ${If} $0 = 0
      SendMessage ${HWND_BROADCAST} ${WM_WININICHANGE} 0 "STR:Environment" /TIMEOUT=5000
    ${EndIf}
  ${EndIf}

  ; Clean up autostart entry if enabled
  DeleteRegValue HKCU "${RUNKEY}" "${PRODUCTNAME}"

  ; Remove the Win+Shift+S (ms-screenclip) default-app registration made from Settings
  DeleteRegValue HKCU "Software\RegisteredApplications" "${PRODUCTNAME}"
  DeleteRegKey HKCU "Software\Classes\Clack.screenclip"
  DeleteRegKey HKCU "Software\Clack"
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'

  Delete "$SMPROGRAMS\${PRODUCTNAME}.lnk"
  Delete "$INSTDIR\clack.exe"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINSTKEY}"
SectionEnd
