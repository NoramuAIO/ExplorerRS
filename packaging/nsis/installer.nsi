; ExplorerRS NSIS Installer Script (Unicode, Modern UI 2, English + Turkish)
; Builds a per-user x64 Windows 10/11 installer packaging ExplorerRS.exe and explorer-shell-helper.exe.

Unicode True
ManifestDPIAware true
ManifestSupportedOS all
SetCompressor /SOLID lzma
RequestExecutionLevel user

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "x64.nsh"
!include "LogicLib.nsh"

!define PRODUCT_NAME "ExplorerRS"
!define PRODUCT_PUBLISHER "NoramuAIO"
!define PRODUCT_WEB_SITE "https://github.com/NoramuAIO/ExplorerRS"
!define PRODUCT_UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT_NAME}"

!ifndef PRODUCT_VERSION
  !define PRODUCT_VERSION "0.1.0"
!endif
!ifndef SOURCE_DIR
  !define SOURCE_DIR "..\..\target\release"
!endif
!ifndef ASSETS_DIR
  !define ASSETS_DIR "..\..\assets"
!endif
!ifndef LICENSE_FILE
  !define LICENSE_FILE "..\..\LICENSE"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\..\dist\ExplorerRS_${PRODUCT_VERSION}_x64-setup.exe"
!endif

Name "${PRODUCT_NAME} ${PRODUCT_VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\${PRODUCT_NAME}"
InstallDirRegKey HKCU "Software\${PRODUCT_NAME}" "InstallDir"
BrandingText "${PRODUCT_NAME} ${PRODUCT_VERSION} — ${PRODUCT_PUBLISHER}"
ShowInstDetails show
ShowUnInstDetails show

VIProductVersion "${PRODUCT_VERSION}.0"
VIAddVersionKey /LANG=1033 "ProductName" "${PRODUCT_NAME}"
VIAddVersionKey /LANG=1033 "CompanyName" "${PRODUCT_PUBLISHER}"
VIAddVersionKey /LANG=1033 "FileDescription" "${PRODUCT_NAME} Setup Installer"
VIAddVersionKey /LANG=1033 "FileVersion" "${PRODUCT_VERSION}.0"
VIAddVersionKey /LANG=1033 "ProductVersion" "${PRODUCT_VERSION}"
VIAddVersionKey /LANG=1033 "LegalCopyright" "Copyright (c) 2026 ${PRODUCT_PUBLISHER}"

; Modern UI 2 settings
!define MUI_ICON "${ASSETS_DIR}\logo.ico"
!define MUI_UNICON "${ASSETS_DIR}\logo.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\ExplorerRS.exe"
!define MUI_FINISHPAGE_RUN_TEXT "$(LaunchAppText)"

; Installer pages
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "${LICENSE_FILE}"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

; Uninstaller pages
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

; Supported languages (auto-selected from Windows UI language)
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Turkish"

; Localized strings
LangString LaunchAppText ${LANG_ENGLISH} "Launch ${PRODUCT_NAME}"
LangString LaunchAppText ${LANG_TURKISH} "${PRODUCT_NAME}'yi Başlat"

LangString SecCoreName ${LANG_ENGLISH} "${PRODUCT_NAME} (Required)"
LangString SecCoreName ${LANG_TURKISH} "${PRODUCT_NAME} (Gerekli)"

LangString SecCoreDesc ${LANG_ENGLISH} "Core ${PRODUCT_NAME} file explorer, dark-mode Windows Shell helper, and Start Menu shortcuts."
LangString SecCoreDesc ${LANG_TURKISH} "Ana ${PRODUCT_NAME} dosya gezgini, koyu tema Windows Shell yardımcısı ve Başlat Menüsü kısayolları."

LangString SecDesktopName ${LANG_ENGLISH} "Desktop Shortcut"
LangString SecDesktopName ${LANG_TURKISH} "Masaüstü Kısayolu"

LangString SecDesktopDesc ${LANG_ENGLISH} "Create a shortcut to ${PRODUCT_NAME} on the Desktop."
LangString SecDesktopDesc ${LANG_TURKISH} "Masaüstünde ${PRODUCT_NAME} kısayolu oluşturur."

LangString Err64BitOnly ${LANG_ENGLISH} "${PRODUCT_NAME} requires 64-bit Windows 10 or Windows 11."
LangString Err64BitOnly ${LANG_TURKISH} "${PRODUCT_NAME} 64-bit Windows 10 veya Windows 11 gerektirir."

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "$(Err64BitOnly)"
    Abort
  ${EndIf}
FunctionEnd

Section "$(SecCoreName)" SecCore
  SectionIn RO

  ; Gracefully close running instances before upgrading files.
  nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM ExplorerRS.exe'
  nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM explorer-shell-helper.exe'
  Sleep 300

  SetOutPath "$INSTDIR"
  File "${SOURCE_DIR}\ExplorerRS.exe"
  File "${SOURCE_DIR}\explorer-shell-helper.exe"
  File "${LICENSE_FILE}"

  ; Start Menu shortcuts
  CreateDirectory "$SMPROGRAMS\${PRODUCT_NAME}"
  CreateShortcut "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk" "$INSTDIR\ExplorerRS.exe" "" "$INSTDIR\ExplorerRS.exe" 0
  CreateShortcut "$SMPROGRAMS\${PRODUCT_NAME}\Uninstall ${PRODUCT_NAME}.lnk" "$INSTDIR\Uninstall.exe" "" "$INSTDIR\Uninstall.exe" 0

  ; Write uninstaller
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; Persist install directory and App Paths (enables Win+R -> ExplorerRS)
  WriteRegStr HKCU "Software\${PRODUCT_NAME}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\App Paths\ExplorerRS.exe" "" "$INSTDIR\ExplorerRS.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\App Paths\ExplorerRS.exe" "Path" "$INSTDIR"

  ; Compute installed size in KB for Windows Apps & Features
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0

  ; Add/Remove Programs registration
  WriteRegStr HKCU "${PRODUCT_UNINST_KEY}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKCU "${PRODUCT_UNINST_KEY}" "DisplayVersion" "${PRODUCT_VERSION}"
  WriteRegStr HKCU "${PRODUCT_UNINST_KEY}" "Publisher" "${PRODUCT_PUBLISHER}"
  WriteRegStr HKCU "${PRODUCT_UNINST_KEY}" "URLInfoAbout" "${PRODUCT_WEB_SITE}"
  WriteRegStr HKCU "${PRODUCT_UNINST_KEY}" "DisplayIcon" "$INSTDIR\ExplorerRS.exe,0"
  WriteRegStr HKCU "${PRODUCT_UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${PRODUCT_UNINST_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "${PRODUCT_UNINST_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "${PRODUCT_UNINST_KEY}" "EstimatedSize" "$0"
  WriteRegDWORD HKCU "${PRODUCT_UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${PRODUCT_UNINST_KEY}" "NoRepair" 1
SectionEnd

Section "$(SecDesktopName)" SecDesktop
  CreateShortcut "$DESKTOP\${PRODUCT_NAME}.lnk" "$INSTDIR\ExplorerRS.exe" "" "$INSTDIR\ExplorerRS.exe" 0
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} "$(SecCoreDesc)"
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "$(SecDesktopDesc)"
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM ExplorerRS.exe'
  nsExec::ExecToLog '"$SYSDIR\taskkill.exe" /F /IM explorer-shell-helper.exe'
  Sleep 300

  Delete "$INSTDIR\ExplorerRS.exe"
  Delete "$INSTDIR\explorer-shell-helper.exe"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk"
  Delete "$SMPROGRAMS\${PRODUCT_NAME}\Uninstall ${PRODUCT_NAME}.lnk"
  RMDir "$SMPROGRAMS\${PRODUCT_NAME}"
  Delete "$DESKTOP\${PRODUCT_NAME}.lnk"

  DeleteRegKey HKCU "${PRODUCT_UNINST_KEY}"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\App Paths\ExplorerRS.exe"
  DeleteRegKey HKCU "Software\${PRODUCT_NAME}"
  DeleteRegValue HKCU "Software\RegisteredApplications" "${PRODUCT_NAME}"
  DeleteRegKey HKCU "Software\Classes\ExplorerRS.Folder"
SectionEnd
