!macro NSIS_HOOK_PREUNINSTALL
  ; In-place updater runs keep the task and the existing management ledger.
  ${If} $UpdateMode <> 1
  ${AndIf} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    ClearErrors
    ExecWait '"$INSTDIR\${MAINBINARYNAME}.exe" detach-schedule' $0
    ${If} ${Errors}
    ${OrIf} $0 != 0
      MessageBox MB_ICONSTOP|MB_OK "FontFerry: unable to stop the daily task. Close FontFerry, disable daily checks and retry." /SD IDOK
      SetErrorLevel 1
      Abort
    ${EndIf}
  ${EndIf}
!macroend
