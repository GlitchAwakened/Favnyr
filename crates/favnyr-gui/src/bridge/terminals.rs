//! Terminals the application opens, and their list in the settings.
//!
//! The settings hold a default terminal, empty for the automatic choice, and
//! any number of further ones. The default is what the keyboard shortcut, the
//! double-click action and the error cards open; the context menus offer the
//! further ones too, one entry each under "Open terminal here". Each line of
//! the settings has its own drop down, which leaves out the terminals the
//! other lines already hold, so a terminal is never listed twice.

use super::*;
use crate::{TerminalLine, TerminalMenuEntry};

/// Row of a terminal drop down in the settings.
enum TerminalRow {
    /// Store this program, empty standing for the automatic choice.
    Choose(String),
    /// Open the picker instead of storing anything.
    Browse,
}

/// The rows of one line's drop down: the automatic choice on the default
/// line only, the terminals found on this machine that no other line holds,
/// the one this line holds when it is none of those, and the row that browses
/// for a program.
///
/// Built from the same inputs when the list opens and when a row is chosen, so
/// an index means the same thing in both.
fn terminal_rows(
    detected: &[String],
    saved: &str,
    taken: &[String],
    default_line: bool,
    lang: Lang,
) -> Vec<(String, TerminalRow)> {
    let mut rows = Vec::new();
    if default_line {
        rows.push((
            i18n::tr(lang, "terminal_automatic"),
            TerminalRow::Choose(String::new()),
        ));
    }
    rows.extend(
        detected
            .iter()
            .filter(|term| *term == saved || !taken.contains(term))
            .map(|term| (term.clone(), TerminalRow::Choose(term.clone()))),
    );
    if !saved.is_empty() && !detected.iter().any(|term| term == saved) {
        // Chosen by browsing for it, or installed where the list does not
        // look. Shown by file name alone, the whole path being far longer
        // than the row.
        let label = Path::new(saved)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| saved.to_owned());
        rows.push((label, TerminalRow::Choose(saved.to_owned())));
    }
    rows.push((i18n::tr(lang, "terminal_browse"), TerminalRow::Browse));
    rows
}

/// Every line of the list, the default terminal first.
fn lines_of(config: &Config) -> Vec<String> {
    std::iter::once(config.terminal.clone())
        .chain(config.extra_terminals.iter().cloned())
        .collect()
}

/// What the lines other than `line` hold.
fn taken_by_others(lines: &[String], line: usize) -> Vec<String> {
    lines
        .iter()
        .enumerate()
        .filter(|(index, program)| *index != line && !program.is_empty())
        .map(|(_, program)| program.clone())
        .collect()
}

/// Stores `program` on `line`, the default terminal being line 0.
fn set_line(config: &mut Config, line: usize, program: String) {
    if line == 0 {
        config.terminal = program;
    } else if let Some(slot) = config.extra_terminals.get_mut(line - 1) {
        *slot = program;
    }
}

/// The terminal a new line starts with: the first one found on this machine
/// that no line holds yet.
fn next_terminal(detected: &[String], lines: &[String]) -> Option<String> {
    detected.iter().find(|term| !lines.contains(term)).cloned()
}

/// Fills the drop downs and selects what each line holds.
///
/// The rows are updated in place while their number stays the same: the list
/// is also refreshed when a drop down opens, and replacing the model would
/// destroy the very drop down that is opening.
fn refresh_terminals(window: &MainWindow, state: &AppState) {
    let config = state.snapshot_config();
    let detected = actions::detected_terminals();
    let lines = lines_of(&config);
    let built: Vec<TerminalLine> = lines
        .iter()
        .enumerate()
        .map(|(line, saved)| {
            let rows = terminal_rows(
                &detected,
                saved,
                &taken_by_others(&lines, line),
                line == 0,
                config.language,
            );
            let index = rows
                .iter()
                .position(|(_, row)| matches!(row, TerminalRow::Choose(p) if p == saved))
                .unwrap_or(0) as i32;
            let labels: Vec<SharedString> =
                rows.into_iter().map(|(label, _)| label.into()).collect();
            TerminalLine {
                labels: ModelRc::new(VecModel::from(labels)),
                index,
            }
        })
        .collect();
    let model = window.get_terminal_lines();
    if let Some(current) = model.as_any().downcast_ref::<VecModel<TerminalLine>>()
        && current.row_count() == built.len()
    {
        for (row, line) in built.into_iter().enumerate() {
            let same = current.row_data(row).is_some_and(|old| {
                old.index == line.index && old.labels.iter().eq(line.labels.iter())
            });
            if !same {
                current.set_row_data(row, line);
            }
        }
        return;
    }
    window.set_terminal_lines(ModelRc::new(VecModel::from(built)));
}

/// The further terminals the context menus offer, those that can still be
/// started, each named after its program.
fn menu_entries(
    extra: &[String],
    lang: Lang,
    available: impl Fn(&str) -> bool,
) -> Vec<TerminalMenuEntry> {
    extra
        .iter()
        .filter(|program| available(program))
        .map(|program| TerminalMenuEntry {
            label: i18n::tr(lang, "ctx_open_terminal_with")
                .replace("{name}", &actions::terminal_name(program))
                .into(),
            program: program.as_str().into(),
        })
        .collect()
}

/// Fills the further terminal entries of the context menus. Called when a
/// menu opens, so a terminal uninstalled since drops out and the entries
/// speak the current language.
pub(super) fn push_menu_entries(window: &MainWindow, state: &AppState) {
    let config = state.snapshot_config();
    let entries = menu_entries(
        &config.extra_terminals,
        config.language,
        actions::terminal_is_available,
    );
    window.set_ctx_terminal_entries(ModelRc::new(VecModel::from(entries)));
}

/// Folder a view's terminal opens on: the first selected item, otherwise the
/// folder shown. `open_terminal` takes the parent of a file itself.
fn view_target(state: &AppState) -> PathBuf {
    selected_paths(state)
        .first()
        .cloned()
        .unwrap_or_else(|| state.current_path())
}

fn launch(target: &Path, program: &str) {
    if let Err(err) = actions::open_terminal(target, program) {
        error!(error = %err, path = %target.display(), "open_terminal failed");
    }
}

pub(super) fn install(window: &MainWindow, state: &AppState) {
    {
        let st = state.clone();
        window.on_action_open_terminal(move || {
            launch(&view_target(&st), &st.snapshot_config().terminal);
        });
    }
    {
        let st = state.clone();
        window.on_action_open_terminal_with(move |program: SharedString| {
            launch(&view_target(&st), program.as_str());
        });
    }
    // A terminal on a named folder, for the callers that have no selection to
    // read: the terminal button of an error card, whose folder travels with the
    // card because the view may have moved on, and the Shortcuts entries of the
    // sidebar, which are not in a view at all.
    {
        let st = state.clone();
        window.on_open_terminal_in(move |dir: SharedString| {
            if !dir.is_empty() {
                launch(Path::new(dir.as_str()), &st.snapshot_config().terminal);
            }
        });
    }
    window.on_open_terminal_in_with(move |dir: SharedString, program: SharedString| {
        if !dir.is_empty() {
            launch(Path::new(dir.as_str()), program.as_str());
        }
    });
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ctx_terminal_refresh(move || {
            let Some(w) = weak.upgrade() else { return };
            push_menu_entries(&w, &st);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_refresh_terminals(move || {
            let Some(w) = weak.upgrade() else { return };
            refresh_terminals(&w, &st);
        });
    }
    // The three changes below are deferred: each comes from a drop down or a
    // button of a line that the refresh may remove, and the picker some of
    // them open is modal.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_terminal_changed(move |line: i32, index: i32| {
            let (st, weak) = (st.clone(), weak.clone());
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                let config = st.snapshot_config();
                let lines = lines_of(&config);
                if let Some(saved) = usize::try_from(line).ok().and_then(|l| lines.get(l)) {
                    let line = line as usize;
                    let taken = taken_by_others(&lines, line);
                    let rows = terminal_rows(
                        &actions::detected_terminals(),
                        saved,
                        &taken,
                        line == 0,
                        config.language,
                    );
                    let program = match rows
                        .into_iter()
                        .nth(index.max(0) as usize)
                        .map(|(_, row)| row)
                    {
                        Some(TerminalRow::Choose(program)) => Some(program),
                        // A terminal installed outside the places the list
                        // looks, which on Windows is where most of them are.
                        // One another line already holds is not taken twice.
                        Some(TerminalRow::Browse) => openwith::browse_for_exe(config.language)
                            .filter(|program| !taken.contains(program)),
                        None => None,
                    };
                    if let Some(program) = program {
                        info!(terminal = %program, line, "terminal preference changed");
                        st.persist_config(|c| set_line(c, line, program));
                    }
                }
                // Rebuilt in every case: a dismissed picker leaves the list
                // showing a row that stands for nothing.
                refresh_terminals(&w, &st);
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_terminal_add(move || {
            let (st, weak) = (st.clone(), weak.clone());
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                let config = st.snapshot_config();
                let lines = lines_of(&config);
                // Once every terminal found here is listed, the next one can
                // only come from browsing for it.
                let program = next_terminal(&actions::detected_terminals(), &lines).or_else(|| {
                    openwith::browse_for_exe(config.language)
                        .filter(|program| !lines.contains(program))
                });
                if let Some(program) = program {
                    info!(terminal = %program, "terminal added");
                    st.persist_config(|c| c.extra_terminals.push(program));
                }
                refresh_terminals(&w, &st);
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_terminal_remove(move |line: i32| {
            let (st, weak) = (st.clone(), weak.clone());
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                // The default line has no delete button and is never removed.
                if let Some(extra) = usize::try_from(line).ok().and_then(|l| l.checked_sub(1)) {
                    st.persist_config(|c| {
                        if extra < c.extra_terminals.len() {
                            let program = c.extra_terminals.remove(extra);
                            info!(terminal = %program, "terminal removed");
                        }
                    });
                }
                refresh_terminals(&w, &st);
            });
        });
    }
    // Built once here so the lines the settings hold are shown before a list
    // has ever been opened.
    refresh_terminals(window, state);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(rows: &[(String, TerminalRow)]) -> Vec<String> {
        rows.iter().map(|(label, _)| label.clone()).collect()
    }

    fn programs(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn the_list_keeps_the_terminal_held_even_when_it_is_not_detected() {
        let detected = programs(&["term01", "term02"]);

        // Nothing chosen: the automatic row first, what the machine has, then
        // the way out for everything else.
        let rows = terminal_rows(&detected, "", &[], true, Lang::En);
        assert_eq!(shown(&rows), ["Automatic", "term01", "term02", "Browse…"]);
        assert!(matches!(&rows[0].1, TerminalRow::Choose(p) if p.is_empty()));
        assert!(matches!(&rows[3].1, TerminalRow::Browse));

        // One of the detected ones: it is not listed twice.
        let rows = terminal_rows(&detected, "term02", &[], true, Lang::En);
        assert_eq!(shown(&rows), ["Automatic", "term01", "term02", "Browse…"]);

        // Browsed for, so absent from what the machine advertises. It gets a
        // row of its own, named after the program rather than its whole path,
        // and that row carries the path the settings hold.
        let rows = terminal_rows(&detected, "/opt/folder01/term03", &[], true, Lang::En);
        assert_eq!(
            shown(&rows),
            ["Automatic", "term01", "term02", "term03", "Browse…"]
        );
        assert!(matches!(&rows[3].1, TerminalRow::Choose(p) if p == "/opt/folder01/term03"));

        // A machine with no terminal of its own still offers both rows.
        let rows = terminal_rows(&[], "", &[], true, Lang::En);
        assert_eq!(shown(&rows), ["Automatic", "Browse…"]);
    }

    #[test]
    fn a_further_line_offers_neither_the_automatic_choice_nor_what_others_hold() {
        let detected = programs(&["term01", "term02", "term03"]);
        let lines = programs(&["term01", "term02", "term03"]);

        // The second line keeps its own terminal, loses the other two.
        let rows = terminal_rows(
            &detected,
            &lines[1],
            &taken_by_others(&lines, 1),
            false,
            Lang::En,
        );
        assert_eq!(shown(&rows), ["term02", "Browse…"]);

        // The default line loses what the further lines hold, and the
        // automatic choice, held by no one in particular, takes nothing away.
        let lines = programs(&["", "term02"]);
        let rows = terminal_rows(&detected, "", &taken_by_others(&lines, 0), true, Lang::En);
        assert_eq!(shown(&rows), ["Automatic", "term01", "term03", "Browse…"]);
    }

    #[test]
    fn lines_are_stored_under_the_default_key_then_the_further_ones() {
        let mut config = Config {
            terminal: "term01".into(),
            extra_terminals: vec!["term02".into()],
            ..Config::default()
        };
        assert_eq!(lines_of(&config), ["term01", "term02"]);
        set_line(&mut config, 1, "term03".into());
        set_line(&mut config, 0, String::new());
        // A line that does not exist changes nothing.
        set_line(&mut config, 5, "term04".into());
        assert_eq!(config.terminal, "");
        assert_eq!(config.extra_terminals, ["term03"]);

        // A new line takes the first terminal found that no line holds.
        let detected = programs(&["term01", "term03", "term05"]);
        assert_eq!(
            next_terminal(&detected, &lines_of(&config)).as_deref(),
            Some("term01")
        );
        assert_eq!(next_terminal(&detected, &detected), None);
    }

    #[test]
    fn menu_entries_name_each_available_terminal_after_its_program() {
        let extra = programs(&["/opt/folder01/term02.exe", "term03"]);
        let entries = menu_entries(&extra, Lang::En, |program| program != "term03");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].label.as_str(), "Open in term02");
        assert_eq!(entries[0].program.as_str(), "/opt/folder01/term02.exe");
    }
}
