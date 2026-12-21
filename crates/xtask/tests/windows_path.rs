//! The Windows installer's "Add dbento to PATH" fragment, read as committed. NSIS is not
//! emulated here; these pin the safety rules a reader could miss, and CI runs the installer.

/// A committed file under crates/dbento-app/packaging.
fn packaging(name: &str) -> String {
    let path = xtask::workspace_root()
        .join("crates/dbento-app/packaging")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The PATH fragment's instruction lines, comments and blanks dropped.
fn instructions() -> Vec<String> {
    packaging("windows-path.nsh")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with(';'))
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_whole_fragment_is_for_per_user_installs_only() {
    let lines = instructions();
    assert_eq!(
        lines.first().map(String::as_str),
        Some(r#"!if "${INSTALLMODE}" == "currentUser""#)
    );
    assert_eq!(lines.last().map(String::as_str), Some("!endif"));
    // The opening guard stays open until the last line, so nothing escapes it.
    let mut depth = 0usize;
    for (i, line) in lines.iter().enumerate() {
        if line.starts_with("!if") {
            depth += 1;
        } else if line == "!endif" {
            depth -= 1;
            assert!(
                depth > 0 || i == lines.len() - 1,
                "the guard closes early at {line:?} ({i})"
            );
        }
    }
    assert_eq!(depth, 0);
}

#[test]
fn the_environment_is_written_only_as_the_users_expandable_path() {
    let probe = "advapi32::RegOpenKeyExW(p -2147483647, w \"Environment\"";
    for line in instructions() {
        assert!(!line.contains("HKLM"), "{line}");
        assert!(!line.contains("SHCTX"), "{line}");
        if !line.contains(r#""Environment""#) {
            continue;
        }
        let shape_ok = line.starts_with("ReadRegStr ") && line.contains(r#" HKCU "Environment" "#)
            || line.starts_with(r#"WriteRegExpandStr HKCU "Environment" "Path" "#)
            || line == r#"DeleteRegValue HKCU "Environment" "Path""#
            || line.starts_with("System::Call ")
                && (line.contains(probe) || line.contains("SendMessageTimeoutW("));
        assert!(shape_ok, "unexpected: {line}");
    }
    let text = packaging("windows-path.nsh");
    assert!(text.contains(r#"WriteRegExpandStr HKCU "Environment" "Path""#));
}

#[test]
fn an_unreadable_path_is_told_from_an_absent_one_by_asking_the_registry() {
    let lines = instructions();
    assert!(
        lines.iter().any(|l| l
            .starts_with("System::Call 'advapi32::RegOpenKeyExW(p -2147483647, w \"Environment\"")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(
            |l| l.starts_with("System::Call 'advapi32::RegQueryValueExW(")
                && l.contains(r#"w "Path""#)
        ),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("System::Call 'advapi32::RegCloseKey("))
    );
    assert!(
        !lines.iter().any(|l| l.starts_with("EnumRegValue")),
        "an empty name from EnumRegValue does not mean absent"
    );
}

#[test]
fn neither_fragment_carries_a_newline_escape() {
    for name in ["windows-file-associations.nsh", "windows-path.nsh"] {
        let text = packaging(name);
        assert!(text.is_ascii(), "{name}: plain ASCII only");
        assert!(
            !text.contains(r"$\n"),
            "{name}: cargo-packager rewrites that sequence"
        );
    }
}

#[test]
fn every_message_box_answers_itself_when_silent() {
    let boxes: Vec<String> = instructions()
        .into_iter()
        .filter(|l| l.starts_with("MessageBox"))
        .collect();
    assert!(!boxes.is_empty());
    for line in boxes {
        assert!(line.contains(" /SD "), "{line}");
    }
}

#[test]
fn the_prompt_defaults_to_no() {
    let lines = instructions();
    assert!(
        lines.iter().any(|l| l.starts_with(
            r#"MessageBox MB_YESNO|MB_ICONQUESTION|MB_DEFBUTTON2 "${PATH_ASK}" /SD IDNO"#
        )),
        "{lines:?}"
    );
}

#[test]
fn the_change_is_broadcast_with_a_timeout() {
    let broadcast = r#"System::Call 'user32::SendMessageTimeoutW(p 0xffff, i 0x1A, p 0, w "Environment", i 2, i 5000, p 0)'"#;
    let lines = instructions();
    assert!(lines.iter().any(|l| l == broadcast), "{lines:?}");
    for line in lines.iter().filter(|l| l.contains("SendMessage")) {
        assert_eq!(line, broadcast, "every broadcast is bounded");
    }
}

#[test]
fn the_path_stays_within_the_nsis_string_limit() {
    assert!(instructions().contains(&"!define PATH_MAX_CHARS 1022".to_owned()));
}

#[test]
fn the_marker_lives_under_the_product_key() {
    let lines = instructions();
    for want in [
        r#"ReadRegStr $DbentoPathMarker HKCU "${MANUPRODUCTKEY}" "PathEntry""#,
        r#"WriteRegStr HKCU "${MANUPRODUCTKEY}" "PathEntry" $DbentoPathAdded"#,
        r#"DeleteRegValue HKCU "${MANUPRODUCTKEY}" "PathEntry""#,
    ] {
        assert!(lines.iter().any(|l| l == want), "missing: {want}");
    }
}

#[test]
fn the_marker_records_a_separator_it_added() {
    // The marker is the exact text appended, so uninstall knows whether the ";" was ours.
    let lines = instructions();
    assert!(
        lines
            .iter()
            .any(|l| l == r#"StrCpy $DbentoPathAdded "$2$INSTDIR""#),
        "{lines:?}"
    );
    assert!(
        !lines
            .iter()
            .any(|l| l.starts_with("WriteRegStr") && l.ends_with("$INSTDIR")),
        "the marker is not the bare folder"
    );
}

#[test]
fn scripted_installs_opt_in_with_a_switch() {
    assert!(
        instructions()
            .iter()
            .any(|l| l.starts_with(r#"${GetOptions} $CMDLINE "/ADDTOPATH""#))
    );
}

#[test]
fn install_and_uninstall_each_have_a_section() {
    let lines = instructions();
    for want in [r#"Section "-AddToPath""#, r#"Section "un.AddToPath""#] {
        assert!(lines.iter().any(|l| l == want), "missing: {want}");
    }
}

#[test]
fn the_template_string_functions_are_not_declared_again() {
    for line in instructions() {
        assert!(!line.contains("StrFunc"), "{line}");
        for declared in ["${StrLoc}", "${StrCase}", "${StrStr}"] {
            assert!(!line.contains(declared), "{line}");
        }
    }
}
