//! Entries the user hid from the Drives, Shortcuts and Network sections.
//!
//! The sidebar rows are built as usual, then split: a row whose key is in the
//! section's hidden list leaves the section and lends its live label to the
//! restore list. A hidden key that no row carries is listed as absent, under
//! the name kept when it was hidden. The list itself is a global preference
//! stored in the configuration, see [`SidebarHiddenPlaces`].

use super::*;
use crate::SidebarHiddenEntry;
use favnyr_core::sidebar_hidden::{HiddenPlace, SidebarHiddenPlaces};

/// Pairs each row with its key, the path it carries. Shortcuts are keyed by
/// [`crate::sidebar::shortcut_entries`] instead.
pub(super) fn keyed_by_path(rows: Vec<SidebarPlace>) -> Vec<(PathBuf, SidebarPlace)> {
    rows.into_iter()
        .map(|row| (PathBuf::from(row.path.as_str()), row))
        .collect()
}

/// Splits the rows of a section between those shown and its restore list,
/// which follows the order the entries were hidden in.
pub(super) fn partition(
    hidden: &[HiddenPlace],
    rows: Vec<(PathBuf, SidebarPlace)>,
) -> (Vec<SidebarPlace>, Vec<SidebarHiddenEntry>) {
    let mut shown = Vec::with_capacity(rows.len());
    let mut live: Vec<Option<SidebarPlace>> = vec![None; hidden.len()];
    for (key, row) in rows {
        match hidden
            .iter()
            .position(|entry| ops::paths_equal(Path::new(&entry.path), &key))
        {
            Some(index) => {
                if live[index].is_none() {
                    live[index] = Some(row);
                }
            }
            None => shown.push(row),
        }
    }
    let entries = hidden
        .iter()
        .zip(live)
        .map(|(entry, row)| match row {
            Some(row) => SidebarHiddenEntry {
                path: entry.path.as_str().into(),
                label: row.label,
                kind: row.kind,
                present: true,
            },
            None => SidebarHiddenEntry {
                path: entry.path.as_str().into(),
                label: entry.name.as_str().into(),
                kind: 0,
                present: false,
            },
        })
        .collect();
    (shown, entries)
}

/// The sections whose entries can be hidden, from their interface code.
fn section_of(code: i32) -> Option<SidebarSection> {
    usize::try_from(code)
        .ok()
        .and_then(SidebarSection::from_index)
        .filter(|section| *section != SidebarSection::Favorites)
}

/// The key a row is hidden under and the name kept for it. A shortcut is
/// keyed by the path the system declares, whatever it was renamed to here.
fn hide_target(
    window: &MainWindow,
    state: &AppState,
    section: SidebarSection,
    path: &str,
) -> (PathBuf, String) {
    let rows = match section {
        SidebarSection::Shortcuts => window.get_sidebar_places_shortcuts(),
        SidebarSection::Network => window.get_sidebar_places_network(),
        _ => window.get_sidebar_places_drives(),
    };
    let name = rows
        .iter()
        .find(|row| row.depth == 0 && row.path == path)
        .map(|row| row.label.to_string())
        .unwrap_or_default();
    let shown = PathBuf::from(path);
    if section != SidebarSection::Shortcuts {
        return (shown, name);
    }
    let redirects = state.snapshot_config().sidebar_shortcut_redirects;
    let origin = crate::sidebar::shortcut_entries(&redirects)
        .into_iter()
        .find(|(_, place)| ops::paths_equal(&place.path, &shown))
        .map(|(origin, _)| origin);
    (origin.unwrap_or(shown), name)
}

/// Applies `change` to the stored list, then rebuilds the sidebar. Deferred:
/// the click asking for it may come from a row of the very list the rebuild
/// replaces.
fn update(
    window: &MainWindow,
    state: &AppState,
    change: impl FnOnce(&mut SidebarHiddenPlaces) + 'static,
) {
    let weak = window.as_weak();
    let state = state.clone();
    defer(move || {
        let Some(window) = weak.upgrade() else { return };
        state.persist_config(|config| change(&mut config.sidebar_hidden_places));
        refresh_sidebar(&window, &state);
    });
}

pub(super) fn install(window: &MainWindow, state: &AppState) {
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_sidebar_hide_place(move |section, path| {
            let (Some(w), Some(section)) = (weak.upgrade(), section_of(section)) else {
                return;
            };
            let (key, name) = hide_target(&w, &st, section, path.as_str());
            update(&w, &st, move |hidden| {
                hidden.hide(section, &key, &name);
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_sidebar_show_place(move |section, path| {
            let (Some(w), Some(section)) = (weak.upgrade(), section_of(section)) else {
                return;
            };
            let key = PathBuf::from(path.as_str());
            update(&w, &st, move |hidden| {
                hidden.show(section, &key);
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_sidebar_show_all(move |section| {
            let (Some(w), Some(section)) = (weak.upgrade(), section_of(section)) else {
                return;
            };
            update(&w, &st, move |hidden| {
                hidden.show_all(section);
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(path: &str, label: &str) -> SidebarPlace {
        SidebarPlace {
            path: path.into(),
            label: label.into(),
            kind: 2,
            ..Default::default()
        }
    }

    fn hidden(path: &str, name: &str) -> HiddenPlace {
        HiddenPlace {
            path: path.into(),
            name: name.into(),
        }
    }

    #[test]
    fn hidden_rows_leave_the_section_and_absent_ones_keep_their_saved_name() {
        let list = [
            hidden("/media/folder02", "folder02"),
            hidden("/media/folder03", "saved03"),
        ];
        let rows = keyed_by_path(vec![
            row("/media/folder01", "folder01"),
            row("/media/folder02", "live02"),
        ]);
        let (shown, entries) = partition(&list, rows);

        let shown: Vec<_> = shown.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(shown, ["folder01"]);
        // The restore list follows the hiding order, live label when present.
        let entries: Vec<_> = entries
            .iter()
            .map(|entry| (entry.label.as_str(), entry.present))
            .collect();
        assert_eq!(entries, [("live02", true), ("saved03", false)]);
    }

    #[test]
    fn only_the_sections_filled_by_the_system_accept_hiding() {
        assert_eq!(section_of(0), Some(SidebarSection::Drives));
        assert_eq!(section_of(1), Some(SidebarSection::Shortcuts));
        assert_eq!(section_of(3), Some(SidebarSection::Network));
        assert_eq!(section_of(2), None);
        assert_eq!(section_of(-1), None);
    }
}
