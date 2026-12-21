; Opt-in "Add dbento to PATH" for per-user installs: the folder joins the user's Path only on
; a yes to the prompt or /ADDTOPATH, and uninstall removes only the entry a marker says it
; added. Any doubt about the Path (unreadable, near NSIS's string limit) leaves it untouched.

!if "${INSTALLMODE}" == "currentUser"

; NSIS strings hold 1023 characters; a Path that could not be reread whole is never written.
!define PATH_MAX_CHARS 1022

!define PATH_ASK "Add Dbento to your PATH so the dbento command works in new terminals? This adds $INSTDIR to your user PATH; uninstalling removes it."
!define PATH_ODD_FOLDER "Dbento's folder was not added to your PATH because its name contains a semicolon, a percent sign or a quote: $INSTDIR"
!define PATH_CANNOT_ADD "Your user PATH is too long or unreadable to change safely, so it was left alone. To run dbento from a terminal, add this folder to it by hand: $INSTDIR"
!define PATH_CANNOT_REMOVE "Your user PATH is too long or unreadable to change safely, so it was left alone. Remove this folder from it by hand: $DbentoPathMarkerDir"

Var DbentoPath
Var DbentoPathOk
Var DbentoPathAt
Var DbentoPathLen
Var DbentoPathMarker
Var DbentoPathMarkerDir
Var DbentoPathSepOurs
Var DbentoPathAdded

; The helpers both sides share, defined once per side since an uninstaller may call only
; un. functions.
!macro DBENTO_PATH_FUNCTIONS UN

; Reads the user's Path into $DbentoPath unexpanded and sets $DbentoPathOk to 1 when it is
; safe to rewrite: absent counts as empty, while an unreadable value (wrong type, too long)
; or one that may have been cut at the string limit sets 0.
Function ${UN}DbentoPathRead
  Push $0
  Push $1
  StrCpy $DbentoPathOk 0
  ClearErrors
  ReadRegStr $DbentoPath HKCU "Environment" "Path"
  ${IfNot} ${Errors}
    StrLen $0 $DbentoPath
    IntCmp $0 ${PATH_MAX_CHARS} 0 0 done
    StrCpy $DbentoPathOk 1
    Goto done
  ${EndIf}
  ; A failed read is either no Path at all or one NSIS cannot hold, so the registry is asked
  ; directly: only ERROR_FILE_NOT_FOUND (2) from the open or the query means absent.
  ; -2147483647 is HKEY_CURRENT_USER, sign-extended as Windows defines it; 0x20019 is KEY_READ.
  StrCpy $DbentoPath ""
  System::Call 'advapi32::RegOpenKeyExW(p -2147483647, w "Environment", i 0, i 0x20019, *p .r1) i .r0'
  ${If} $0 = 0
    System::Call 'advapi32::RegQueryValueExW(p r1, w "Path", p 0, p 0, p 0, p 0) i .r0'
    System::Call 'advapi32::RegCloseKey(p r1)'
  ${EndIf}
  ${If} $0 = 2
    StrCpy $DbentoPathOk 1
  ${EndIf}
  done:
  ClearErrors
  Pop $1
  Pop $0
FunctionEnd

; Takes a folder from the stack and returns it in the form entries are compared in: one
; surrounding pair of quotes and every trailing backslash dropped. Case is left to StrCmp.
Function ${UN}DbentoPathNormalize
  Exch $0
  Push $1
  Push $2
  StrLen $1 $0
  IntCmp $1 2 0 trim 0
  StrCpy $2 $0 1
  StrCmp $2 '"' 0 trim
  StrCpy $2 $0 1 -1
  StrCmp $2 '"' 0 trim
  IntOp $1 $1 - 2
  StrCpy $0 $0 $1 1
  trim:
    StrCpy $2 $0 1 -1
    StrCmp $2 "\" 0 trimmed
    StrCpy $0 $0 -1
    Goto trim
  trimmed:
  Pop $2
  Pop $1
  Exch $0
FunctionEnd

; Finds the first entry of $DbentoPath naming the folder on the stack, split on ";" only and
; compared without case. Sets $DbentoPathAt and $DbentoPathLen to its place, or -1 and 0.
Function ${UN}DbentoPathFind
  Exch $0
  Push $1
  Push $2
  Push $3
  Push $4
  Push $5
  Push $0
  Call ${UN}DbentoPathNormalize
  Pop $0
  StrCmp $0 "" missing
  StrLen $4 $DbentoPath
  StrCpy $1 0
  StrCpy $2 0
  scan:
    IntCmp $1 $4 entry_end
    StrCpy $3 $DbentoPath 1 $1
    StrCmp $3 ";" entry_end
    IntOp $1 $1 + 1
    Goto scan
  entry_end:
    IntOp $5 $1 - $2
    IntCmp $5 0 next_entry
    StrCpy $3 $DbentoPath $5 $2
    Push $3
    Call ${UN}DbentoPathNormalize
    Pop $3
    StrCmp $3 $0 found
  next_entry:
    IntCmp $1 $4 missing
    IntOp $1 $1 + 1
    StrCpy $2 $1
    Goto scan
  found:
    StrCpy $DbentoPathAt $2
    StrCpy $DbentoPathLen $5
    Goto done
  missing:
    StrCpy $DbentoPathAt -1
    StrCpy $DbentoPathLen 0
  done:
  Pop $5
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

; Cuts the entry Find located out of $DbentoPath with the separator after it, or, at the end,
; with the one before it only if $DbentoPathSepOurs says install added it. Every other byte
; stays as it was.
Function ${UN}DbentoPathCut
  Push $0
  Push $1
  Push $2
  StrLen $2 $DbentoPath
  IntOp $0 $DbentoPathAt + $DbentoPathLen
  StrCpy $1 $DbentoPathAt
  ${If} $0 < $2
    IntOp $0 $0 + 1
  ${ElseIf} $1 > 0
  ${AndIf} $DbentoPathSepOurs = 1
    IntOp $1 $1 - 1
  ${EndIf}
  ${If} $1 > 0
    StrCpy $2 $DbentoPath $1
  ${Else}
    StrCpy $2 ""
  ${EndIf}
  StrCpy $1 $DbentoPath "" $0
  StrCpy $DbentoPath "$2$1"
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

; Reads the marker, the exact text install appended, into $DbentoPathMarker and splits off a
; leading separator: $DbentoPathMarkerDir is the folder, $DbentoPathSepOurs 1 if ";" was ours.
Function ${UN}DbentoPathReadMarker
  Push $0
  ClearErrors
  ReadRegStr $DbentoPathMarker HKCU "${MANUPRODUCTKEY}" "PathEntry"
  StrCpy $DbentoPathMarkerDir $DbentoPathMarker
  StrCpy $DbentoPathSepOurs 0
  StrCpy $0 $DbentoPathMarker 1
  ${If} $0 == ";"
    StrCpy $DbentoPathMarkerDir $DbentoPathMarker "" 1
    StrCpy $DbentoPathSepOurs 1
  ${EndIf}
  ClearErrors
  Pop $0
FunctionEnd

; Tells open terminals and Explorer that the environment changed, giving up on a hung window.
Function ${UN}DbentoPathBroadcast
  System::Call 'user32::SendMessageTimeoutW(p 0xffff, i 0x1A, p 0, w "Environment", i 2, i 5000, p 0)'
FunctionEnd

; Shows the message on the stack: a dialog when interactive, a console line under /S or /P.
Function ${UN}DbentoPathReport
  Exch $0
  Push $1
  DetailPrint $0
  IfSilent quiet
  ClearErrors
  ${GetOptions} $CMDLINE "/P" $1
  IfErrors 0 quiet
  MessageBox MB_OK|MB_ICONEXCLAMATION $0 /SD IDOK
  Goto done
  quiet:
    System::Call 'kernel32::AttachConsole(i -1)i.r1'
    ${If} $1 != 0
      System::Call 'kernel32::GetStdHandle(i -11)i.r1'
      FileWrite $1 $0
      ; The line feed is built at run time, since the packager rewrites its escape.
      IntFmt $0 "%c" 10
      FileWrite $1 $0
    ${EndIf}
  done:
  Pop $1
  Pop $0
FunctionEnd

!macroend

!insertmacro DBENTO_PATH_FUNCTIONS ""
!insertmacro DBENTO_PATH_FUNCTIONS "un."

; Sets $DbentoPathOk to 0 when the install folder holds ";", "%" or a quote: as a Path entry
; those would split into extra entries or expand as a variable.
Function DbentoPathCheckFolder
  Push $0
  Push $1
  Push $2
  StrCpy $DbentoPathOk 1
  StrLen $2 $INSTDIR
  StrCpy $0 0
  next_char:
    IntCmp $0 $2 done
    StrCpy $1 $INSTDIR 1 $0
    StrCmp $1 ";" odd
    StrCmp $1 "%" odd
    StrCmp $1 '"' odd
    IntOp $0 $0 + 1
    Goto next_char
  odd:
    StrCpy $DbentoPathOk 0
  done:
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

; Appends the install folder to $DbentoPath, with a separator unless the Path is empty or
; already ends in one, and keeps the appended text in $DbentoPathAdded. Sets $DbentoPathOk to
; 0, changing nothing, if the result would not fit.
Function DbentoPathAppend
  Push $0
  Push $1
  Push $2
  StrLen $0 $DbentoPath
  StrLen $1 $INSTDIR
  StrCpy $2 $DbentoPath 1 -1
  ${If} $0 = 0
  ${OrIf} $2 == ";"
    StrCpy $2 ""
  ${Else}
    StrCpy $2 ";"
  ${EndIf}
  StrLen $0 "$DbentoPath$2"
  IntOp $0 $0 + $1
  ${If} $0 > ${PATH_MAX_CHARS}
    StrCpy $DbentoPathOk 0
  ${Else}
    StrCpy $DbentoPathAdded "$2$INSTDIR"
    StrCpy $DbentoPath "$DbentoPath$DbentoPathAdded"
    StrCpy $DbentoPathOk 1
  ${EndIf}
  Pop $2
  Pop $1
  Pop $0
FunctionEnd

; The decision runs in a fixed order: refuse an odd folder, read the Path or fail closed, stop
; if the folder is already on it, then add on /ADDTOPATH, stay out of the way of /S and /P,
; and otherwise ask, defaulting to no. $0 holds whether the user asked for the entry.
Section "-AddToPath"
  Push $0
  ; $0 becomes 1 for the switch, -1 for an unattended install without it, 0 to ask.
  StrCpy $0 0
  ClearErrors
  ${GetOptions} $CMDLINE "/ADDTOPATH" $DbentoPathAdded
  IfErrors +2
    StrCpy $0 1
  ${If} $0 = 0
    ${If} ${Silent}
    ${OrIf} $PassiveMode == 1
      StrCpy $0 -1
    ${EndIf}
  ${EndIf}

  Call DbentoPathCheckFolder
  ${If} $DbentoPathOk = 0
    ${If} $0 <> -1
      Push "${PATH_ODD_FOLDER}"
      Call DbentoPathReport
    ${EndIf}
    Goto done
  ${EndIf}

  Call DbentoPathRead
  ${If} $DbentoPathOk = 0
    ${If} $0 <> -1
      Push "${PATH_CANNOT_ADD}"
      Call DbentoPathReport
    ${EndIf}
    Goto done
  ${EndIf}

  Push $INSTDIR
  Call DbentoPathFind
  IntCmp $DbentoPathAt -1 0 0 done

  ; A marker whose entry is gone was removed by hand, so it is forgotten.
  Call DbentoPathReadMarker
  ${If} $DbentoPathMarker != ""
    Push $DbentoPathMarkerDir
    Call DbentoPathFind
    ${If} $DbentoPathAt = -1
      DeleteRegValue HKCU "${MANUPRODUCTKEY}" "PathEntry"
      StrCpy $DbentoPathMarker ""
    ${EndIf}
  ${EndIf}

  IntCmp $0 -1 done
  IntCmp $0 1 add
  MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 "${PATH_ASK}" /SD IDNO IDYES add
  Goto done

  add:
  ; A moved install drops the old folder it added first, so at most one entry is ours.
  ${If} $DbentoPathMarker != ""
    Push $DbentoPathMarkerDir
    Call DbentoPathFind
    Call DbentoPathCut
  ${EndIf}
  Call DbentoPathAppend
  ${If} $DbentoPathOk = 0
    Push "${PATH_CANNOT_ADD}"
    Call DbentoPathReport
    Goto done
  ${EndIf}
  WriteRegExpandStr HKCU "Environment" "Path" $DbentoPath
  WriteRegStr HKCU "${MANUPRODUCTKEY}" "PathEntry" $DbentoPathAdded
  Call DbentoPathBroadcast

  done:
  Pop $0
SectionEnd

; Removes only the entry the marker names, keeping the rest of the Path byte for byte; an
; emptied Path is deleted. The marker goes in every case.
Section "un.AddToPath"
  Call un.DbentoPathReadMarker
  StrCmp $DbentoPathMarker "" done

  Call un.DbentoPathRead
  ${If} $DbentoPathOk = 0
    Push "${PATH_CANNOT_REMOVE}"
    Call un.DbentoPathReport
    Goto forget
  ${EndIf}

  Push $DbentoPathMarkerDir
  Call un.DbentoPathFind
  IntCmp $DbentoPathAt -1 forget

  Call un.DbentoPathCut
  ${If} $DbentoPath == ""
    DeleteRegValue HKCU "Environment" "Path"
  ${Else}
    WriteRegExpandStr HKCU "Environment" "Path" $DbentoPath
  ${EndIf}
  Call un.DbentoPathBroadcast

  forget:
    DeleteRegValue HKCU "${MANUPRODUCTKEY}" "PathEntry"
  done:
SectionEnd

!endif
