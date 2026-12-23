; What the installer does beyond copying files. Anything with logic is in
; `jve path` and `jve cleanup` (crates/cli), where it has tests.

; Something may start or hold these at any time: an editor runs `jve mcp`
; all day, and that starts the daemon. Windows lets a running program be
; renamed, but not replaced or deleted.
!macro JavalEnvMoveAway NAME
  ClearErrors
  Delete "$INSTDIR\${NAME}"
  ${If} ${Errors}
    System::Call 'kernel32::GetTickCount() i .r0'
    Rename "$INSTDIR\${NAME}" "$INSTDIR\${NAME}.$0.old"
  ${EndIf}
!macroend

!macro JavalEnvMoveAllAway
  Delete "$INSTDIR\*.old"
  !insertmacro JavalEnvMoveAway "javal-envd.exe"
  !insertmacro JavalEnvMoveAway "jve.exe"
  !insertmacro JavalEnvMoveAway "javal-env.exe"
!macroend

!macro JavalEnvStop
  ${If} ${FileExists} "$INSTDIR\javal-env.exe"
    DetailPrint "Stopping the Javal Env service..."
    nsExec::ExecToLog '"$INSTDIR\javal-env.exe" daemon stop'
    Pop $0
  ${EndIf}
!macroend

; The installer asks whether to uninstall an older version first, and suggests
; it. Nothing here needs that, so the page is passed the way `/P` does, from
; the page before it. Not with `/UPDATE`, which also leaves out WebView2.
Var JavalEnvUpdating
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE JavalEnvLeaveWelcome

; Only the place for a function that uses the installer's own variables: they
; do not exist yet where this file is included.
!macro NSIS_HOOK_PREFINISHPAGE
  Function JavalEnvLeaveWelcome
    ReadRegStr $0 SHCTX "${UNINSTKEY}" "DisplayVersion"
    ${If} $0 != ""
      nsis_tauri_utils::SemverCompare "${VERSION}" $0
      Pop $0
      ${If} $0 = 1
        StrCpy $JavalEnvUpdating 1
        StrCpy $PassiveMode 1
      ${EndIf}
    ${EndIf}
  FunctionEnd
!macroend

!macro NSIS_HOOK_PREINSTALL
  ${If} $JavalEnvUpdating = 1
    StrCpy $PassiveMode 0
  ${EndIf}

  ; Asked here and not only after this hook, because the user can cancel.
  !insertmacro CheckIfAppIsRunning "$INSTDIR\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"
  ; First, or a client that finds no service while this one stops its
  ; databases would start the old version again.
  !insertmacro JavalEnvMoveAway "javal-envd.exe"
  !insertmacro JavalEnvStop
  !insertmacro JavalEnvMoveAllAway
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Two names of one file.
  System::Call 'kernel32::CreateHardLink(t "$INSTDIR\jve.exe", t "$INSTDIR\javal-env.exe", p 0) i .r0'
  ${If} $0 = 0
    CopyFiles /SILENT "$INSTDIR\javal-env.exe" "$INSTDIR\jve.exe"
  ${EndIf}
  nsExec::ExecToLog '"$INSTDIR\javal-env.exe" path add'
  Pop $0
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro CheckIfAppIsRunning "$INSTDIR\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"

  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    MessageBox MB_YESNO|MB_ICONEXCLAMATION|MB_DEFBUTTON2 \
      "This also deletes your databases, the settings of your sites and every installed PHP, Node.js and server version. The folders of your projects stay.$\n$\nDelete them?" \
      /SD IDYES IDYES +2
    StrCpy $DeleteAppDataCheckboxState 0
  ${EndIf}

  ; An installer that finds a newer version offers to uninstall it first, and
  ; runs this program where it lies; started by the user it runs as a copy in
  ; the temporary folder. It does the same when the user picks "Uninstall"
  ; for the same version, so only the user knows which one it is.
  ${If} $EXEDIR == $INSTDIR
  ${AndIf} $DeleteAppDataCheckboxState <> 1
  ${AndIf} $UpdateMode <> 1
    MessageBox MB_YESNO|MB_ICONQUESTION \
      "Are you going to install Javal Env again now?$\n$\nYes keeps its commands on your PATH, your site names and the start with Windows." \
      /SD IDYES IDNO +2
    StrCpy $UpdateMode 1
  ${EndIf}

  ${If} $UpdateMode = 1
    !insertmacro JavalEnvStop
  ${Else}
    DetailPrint "Stopping services and cleaning up..."
    StrCpy $R0 "cleanup"
    ${If} $DeleteAppDataCheckboxState = 1
      StrCpy $R0 "cleanup --data"
    ${EndIf}
    javal_env_cleanup:
    nsExec::ExecToLog '"$INSTDIR\javal-env.exe" $R0'
    Pop $0
    ${If} $0 != "0"
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION \
        "Not everything could be cleaned up; the details say what is left. Close terminals and editors that use PHP, Node.js or a database of Javal Env and try again.$\n$\nCancel uninstalls the program anyway." \
        /SD IDCANCEL IDRETRY javal_env_cleanup
      SetErrorLevel 2
    ${EndIf}
  ${EndIf}
  !insertmacro JavalEnvMoveAllAway
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  Delete "$INSTDIR\*.old"
  RMDir "$INSTDIR"
!macroend
