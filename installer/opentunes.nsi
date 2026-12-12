; OpenTunes Desktop NSIS Installer Script (currentUser per-user mode, silent /S upgrade)
; Permanent Identity Lock:
;   productName          = OpenTunes
;   identifier           = com.opentunes.desktop
;   installMode          = currentUser
;   windows_upgrade_guid = 8F4B9A2E-7C31-4D8E-9A5B-2C6F1E8D4B01

Unicode True

!define PRODUCT_NAME "OpenTunes"
!define PRODUCT_ID "com.opentunes.desktop"
!define PRODUCT_VERSION "1.0.0"
!define UPGRADE_GUID "8F4B9A2E-7C31-4D8E-9A5B-2C6F1E8D4B01"
!define EXECUTABLE_NAME "OpenTunes.exe"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_ID}"

!ifndef SOURCE_EXE
  !define SOURCE_EXE "..\..\target\x86_64-pc-windows-msvc\release\OpenTunes.exe"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\..\target\OpenTunes-Setup.exe"
!endif

Name "${PRODUCT_NAME}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\${PRODUCT_NAME}"
InstallDirRegKey HKCU "Software\${PRODUCT_ID}" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma
ShowInstDetails show
ShowUnInstDetails show
!ifdef ICON_FILE
  !if /fileexists "${ICON_FILE}"
    Icon "${ICON_FILE}"
    UninstallIcon "${ICON_FILE}"
  !endif
!endif

Page directory
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

Section "OpenTunes Desktop" SecMain
  SectionIn RO
  SetShellVarContext current
  SetOutPath "$INSTDIR"

  ; Gracefully close any running OpenTunes.exe before overwriting during /S silent upgrade.
  IfFileExists "$INSTDIR\${EXECUTABLE_NAME}" 0 +2
    nsExec::ExecToStack 'taskkill /IM "${EXECUTABLE_NAME}" /F'

  File "/oname=${EXECUTABLE_NAME}" "${SOURCE_EXE}"
  !ifdef ICON_FILE
    !if /fileexists "${ICON_FILE}"
      File "/oname=icon.ico" "${ICON_FILE}"
    !endif
  !endif

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; Start Menu shortcut
  CreateDirectory "$SMPROGRAMS\${PRODUCT_NAME}"
  CreateShortCut "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk" "$INSTDIR\${EXECUTABLE_NAME}" "" "$INSTDIR\${EXECUTABLE_NAME}" 0
  CreateShortCut "$SMPROGRAMS\${PRODUCT_NAME}\Uninstall ${PRODUCT_NAME}.lnk" "$INSTDIR\Uninstall.exe"

  ; Registry keys preserving permanent upgrade identity without UAC elevation
  WriteRegStr HKCU "Software\${PRODUCT_ID}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\${PRODUCT_ID}" "UpgradeGuid" "${UPGRADE_GUID}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${PRODUCT_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "${PRODUCT_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${EXECUTABLE_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UpgradeGuid" "${UPGRADE_GUID}"
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1

  ; Passive updater finish launch if run interactively
  IfSilent +2 0
    Exec '"$INSTDIR\${EXECUTABLE_NAME}"'
SectionEnd

Section "Uninstall"
  SetShellVarContext current

  Delete "$INSTDIR\${EXECUTABLE_NAME}"
  Delete "$INSTDIR\icon.ico"
  Delete "$INSTDIR\Uninstall.exe"

  Delete "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk"
  Delete "$SMPROGRAMS\${PRODUCT_NAME}\Uninstall ${PRODUCT_NAME}.lnk"
  RMDir "$SMPROGRAMS\${PRODUCT_NAME}"

  ; Keep user music files & library.db untouched unless the directory is completely empty.
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  DeleteRegKey HKCU "Software\${PRODUCT_ID}"
SectionEnd
