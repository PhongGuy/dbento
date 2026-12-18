//! Every scroll area outside the result grid draws the grid's scrollbar: a source check finds
//! an area that scrolls without the shared wrapper.

/// Areas that scroll without the wrapper on purpose: file, element id, why.
const UNWRAPPED: &[(&str, &str, &str)] = &[
    (
        "shell.rs",
        "tab-scroll",
        "a tab strip: an overlay bar would cover the tab labels",
    ),
    (
        "results_pane.rs",
        "statement-tabs",
        "a tab strip: an overlay bar would cover the tab labels",
    ),
];

/// Areas still waiting for the wrapper: file, element id. Each conversion removes its own.
const NOT_YET: &[(&str, &str)] = &[
    ("settings_dialog.rs", "settings-body"),
    ("settings_dialog.rs", "font-list"),
    ("connection_dialog.rs", "conn-body"),
    ("connection_dialog.rs", "conn-test-line"),
    ("connection_dialog.rs", "conn-databases-items"),
    ("connection_dialog.rs", "{id}s"),
    ("approvals.rs", "approval-sql-scroll"),
    ("confirm.rs", "pick-connection-list"),
    ("target_pick.rs", "target-list"),
    ("update_banner.rs", "update-notes-scroll"),
    ("import_view.rs", "import-preview"),
    ("import_view.rs", "import-mapping"),
    ("approvals_panel.rs", "approvals-body"),
    ("inspector.rs", "inspector-references-list"),
    ("record_form.rs", "document"),
    ("record_form.rs", "fields"),
    ("plan_view.rs", "plan-detail"),
    ("query_tab.rs", "message-groups-panel"),
    ("completion_popup.rs", "completion-popup"),
    ("sidebar.rs", "connection-list"),
    ("plan_view.rs", "plan-tree"),
    ("history_panel.rs", "history-list"),
    ("query_tab.rs", "object-hex"),
    ("value_panel.rs", "value-panel-hex"),
];

/// Every source file of the app: its file name and text.
fn sources() -> Vec<(String, String)> {
    fn scan(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                scan(&p, out)
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p)
            }
        }
    }
    let mut files = Vec::new();
    scan(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    files
        .into_iter()
        .map(|p| {
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            (name, std::fs::read_to_string(&p).unwrap())
        })
        .collect()
}

/// The id of the element a scroll call sits on: the first string literal on the nearest
/// `.id(` line at or above the call.
fn id_above(lines: &[&str], at: usize) -> String {
    lines[..=at]
        .iter()
        .rev()
        .take(16)
        .find_map(|l| l.split_once(".id(").map(|(_, rest)| rest))
        .and_then(|rest| rest.split('"').nth(1))
        .unwrap_or("<no id>")
        .to_owned()
}

/// The id a `uniform_list(` call names: the first string literal on its line or the two after.
fn id_after(lines: &[&str], at: usize) -> String {
    lines[at..]
        .iter()
        .take(3)
        .find_map(|l| l.split('"').nth(1))
        .unwrap_or("<no id>")
        .to_owned()
}

fn listed(file: &str, id: &str) -> bool {
    UNWRAPPED.iter().any(|(f, i, _)| *f == file && *i == id)
        || NOT_YET.iter().any(|(f, i)| *f == file && *i == id)
}

#[test]
fn every_scroll_area_has_a_scrollbar() {
    const SCROLLS: [&str; 3] = [
        "overflow_scroll()",
        "overflow_x_scroll()",
        "overflow_y_scroll()",
    ];
    let mut problems = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new();
    for (file, text) in sources() {
        if file == "scroll.rs" {
            continue;
        }
        let lines: Vec<&str> = text.lines().collect();
        let (mut lists, mut wrapped) = (0, 0);
        for (n, line) in lines.iter().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            if SCROLLS.iter().any(|c| line.contains(c)) {
                let id = id_above(&lines, n);
                if !listed(&file, &id) {
                    problems.push(format!(
                        "{file}:{}: `{id}` scrolls without `.scrolls(..)` from crate::scroll",
                        n + 1
                    ));
                }
                seen.push((file.clone(), id));
            }
            if line.contains("uniform_list(") {
                let id = id_after(&lines, n);
                if !NOT_YET.iter().any(|(f, i)| *f == file && *i == id) {
                    lists += 1;
                }
                seen.push((file.clone(), id));
            }
            if line.contains("scroll_list(") {
                wrapped += 1;
            }
            if line.contains("ListState::new") {
                problems.push(format!(
                    "{file}:{}: a gpui list draws no scrollbar; use uniform_list with scroll_list",
                    n + 1
                ));
            }
        }
        if lists != wrapped {
            problems.push(format!(
                "{file}: {lists} uniform lists to wrap but {wrapped} scroll_list calls"
            ));
        }
    }
    let entries = NOT_YET
        .iter()
        .copied()
        .chain(UNWRAPPED.iter().map(|(f, i, _)| (*f, *i)));
    for (file, id) in entries {
        if !seen.iter().any(|(f, i)| f == file && i == id) {
            problems.push(format!(
                "{file}: `{id}` is listed but no longer scrolls on its own"
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
