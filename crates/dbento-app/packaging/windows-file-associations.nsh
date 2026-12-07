; Dbento's file associations: its own ProgID and "Open with" entries, never an extension's
; default handler, so other apps keep .sql and .db. The installer runs these sections before
; its main ones; SHCTX is the user's hive in the default per-user install.

Section "FileAssociations"
  WriteRegStr SHCTX "Software\Classes\Dbento.File" "" "Database file"
  WriteRegStr SHCTX "Software\Classes\Dbento.File\DefaultIcon" "" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\",0"
  WriteRegStr SHCTX "Software\Classes\Dbento.File\shell\open\command" "" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\" $\"%1$\""
  WriteRegStr SHCTX "Software\Classes\.sqlite\OpenWithProgids" "Dbento.File" ""
  WriteRegStr SHCTX "Software\Classes\.sqlite3\OpenWithProgids" "Dbento.File" ""
  WriteRegStr SHCTX "Software\Classes\.db\OpenWithProgids" "Dbento.File" ""
  WriteRegStr SHCTX "Software\Classes\.db3\OpenWithProgids" "Dbento.File" ""
  WriteRegStr SHCTX "Software\Classes\.sql\OpenWithProgids" "Dbento.File" ""
  WriteRegStr SHCTX "Software\Classes\Applications\${MAINBINARYNAME}.exe" "FriendlyAppName" "${PRODUCTNAME}"
  WriteRegStr SHCTX "Software\Classes\Applications\${MAINBINARYNAME}.exe\shell\open\command" "" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\" $\"%1$\""
  WriteRegStr SHCTX "Software\Classes\Applications\${MAINBINARYNAME}.exe\SupportedTypes" ".sqlite" ""
  WriteRegStr SHCTX "Software\Classes\Applications\${MAINBINARYNAME}.exe\SupportedTypes" ".sqlite3" ""
  WriteRegStr SHCTX "Software\Classes\Applications\${MAINBINARYNAME}.exe\SupportedTypes" ".db" ""
  WriteRegStr SHCTX "Software\Classes\Applications\${MAINBINARYNAME}.exe\SupportedTypes" ".db3" ""
  WriteRegStr SHCTX "Software\Classes\Applications\${MAINBINARYNAME}.exe\SupportedTypes" ".sql" ""
  ; SHCNE_ASSOCCHANGED, so Explorer rereads the associations now.
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
SectionEnd

Section "un.FileAssociations"
  DeleteRegKey SHCTX "Software\Classes\Dbento.File"
  DeleteRegValue SHCTX "Software\Classes\.sqlite\OpenWithProgids" "Dbento.File"
  DeleteRegValue SHCTX "Software\Classes\.sqlite3\OpenWithProgids" "Dbento.File"
  DeleteRegValue SHCTX "Software\Classes\.db\OpenWithProgids" "Dbento.File"
  DeleteRegValue SHCTX "Software\Classes\.db3\OpenWithProgids" "Dbento.File"
  DeleteRegValue SHCTX "Software\Classes\.sql\OpenWithProgids" "Dbento.File"
  DeleteRegKey SHCTX "Software\Classes\Applications\${MAINBINARYNAME}.exe"
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
SectionEnd
