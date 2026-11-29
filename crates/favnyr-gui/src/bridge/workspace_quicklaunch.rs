use super::*;
use crate::QuicklaunchEntry;

type Assignment = (String, Option<u8>, bool);

fn assignments(metas: &[workspace::NamedWorkspaceMeta]) -> Vec<Assignment> {
    let mut result: Vec<_> = metas
        .iter()
        .map(|meta| (meta.id.clone(), meta.slot, meta.pinned))
        .collect();
    result.sort_unstable();
    result
}

fn tooltip(name: &str, chord: &str) -> SharedString {
    if chord.is_empty() {
        name.into()
    } else {
        format!("{name} ({chord})").into()
    }
}

fn project(
    metas: &[workspace::NamedWorkspaceMeta],
    key: impl Fn(i32) -> String,
) -> Vec<QuicklaunchEntry> {
    let mut entries: Vec<_> = metas
        .iter()
        .filter(|meta| meta.pinned)
        .filter_map(|meta| {
            let slot = meta
                .slot
                .filter(|slot| (1..=workspace::MAX_WORKSPACE_SLOT).contains(slot))?;
            Some(QuicklaunchEntry {
                id: meta.id.clone().into(),
                name: meta.name.clone().into(),
                slot: i32::from(slot),
                tooltip: tooltip(&meta.name, &key(i32::from(slot))),
            })
        })
        .collect();
    entries.sort_by_key(|entry| entry.slot);
    // A hand-edited duplicate follows the same first holder as keyboard loading.
    entries.dedup_by_key(|entry| entry.slot);
    entries
}

/// Reuses the collection snapshot, independently of the panel's recency order.
pub(super) fn publish(
    window: &MainWindow,
    state: &AppState,
    metas: &[workspace::NamedWorkspaceMeta],
) {
    let lang = state.config.borrow().language;
    let entries = {
        let keys = state.keymap.borrow();
        project(metas, |slot| {
            chord_display(lang, keys.chord_of(&format!("load-workspace-{slot}")))
        })
    };
    if !window
        .get_quicklaunch_entries()
        .iter()
        .eq(entries.iter().cloned())
    {
        window.set_quicklaunch_entries(ModelRc::new(VecModel::from(entries)));
    }
    publish_current(window, state);
}

/// Current identity changes without disk reads or a second dirty comparison.
pub(super) fn publish_current(window: &MainWindow, state: &AppState) {
    let current = state.current_workspace.borrow();
    let id = window
        .get_quicklaunch_entries()
        .iter()
        .find(|entry| current.as_deref() == Some(entry.name.as_str()))
        .map(|entry| entry.id)
        .unwrap_or_default();
    if window.get_quicklaunch_current() != id {
        window.set_quicklaunch_current(id);
    }
}

pub(super) fn relabel(window: &MainWindow, state: &AppState) {
    let entries: Vec<_> = window
        .get_quicklaunch_entries()
        .iter()
        .map(|mut entry| {
            entry.tooltip = tooltip(
                entry.name.as_str(),
                &chord_display(
                    state.config.borrow().language,
                    state
                        .keymap
                        .borrow()
                        .chord_of(&format!("load-workspace-{}", entry.slot)),
                ),
            );
            entry
        })
        .collect();
    if !window
        .get_quicklaunch_entries()
        .iter()
        .eq(entries.iter().cloned())
    {
        window.set_quicklaunch_entries(ModelRc::new(VecModel::from(entries)));
    }
}

/// The pinned workspace after (`forward`) or before `current` in `pinned`,
/// wrapping at both ends. When `current` is not pinned, the first one going
/// forward and the last one going back.
pub(super) fn step_target<'a>(
    pinned: &'a [SharedString],
    current: &str,
    forward: bool,
) -> Option<&'a SharedString> {
    let count = pinned.len();
    if count == 0 {
        return None;
    }
    let index = match pinned.iter().position(|id| id.as_str() == current) {
        Some(at) if forward => (at + 1) % count,
        Some(at) => (at + count - 1) % count,
        None if forward => 0,
        None => count - 1,
    };
    pinned.get(index)
}

/// Keyboard slots and pinned buttons share the same save policy.
///
/// The current workspace is loaded again like any other: that is how its
/// saved state is restored after changes, as the workspace list does.
pub(super) fn request_load(window: &MainWindow, state: &AppState, target: &str) {
    if window.get_ws_dirty_warn_open() {
        return;
    }
    let policy = state.config.borrow().workspace_shortcut_save;
    if prepare_workspace_load(window, state, policy, Some(target), true) {
        load_named_into(window, state, target);
        refresh_workspaces_ui(window, state);
    }
}

pub(super) fn install(window: &MainWindow, state: &AppState) {
    let opened = Rc::new(RefCell::new(Vec::<Assignment>::new()));
    {
        let st = state.clone();
        let weak = window.as_weak();
        let opened = opened.clone();
        window.on_ws_quicklaunch_open(move |id| {
            let st = st.clone();
            let weak = weak.clone();
            let opened = opened.clone();
            defer(move || {
                let Some(w) = weak.upgrade().filter(|w| w.get_workspaces_open()) else {
                    return;
                };
                let metas = workspace::list_named_workspaces(&paths::workspaces_dir());
                let Some(meta) = metas.iter().find(|meta| meta.id == id.as_str()) else {
                    return;
                };
                w.set_ws_slot_picker_id(id);
                w.set_ws_slot_picker_current(i32::from(meta.slot.unwrap_or(0)));
                w.set_ws_slot_picker_pinned(meta.pinned);
                w.set_ws_quicklaunch_error(SharedString::new());
                w.set_ws_quicklaunch_busy(false);
                *opened.borrow_mut() = assignments(&metas);
                publish_workspaces_ui(&w, &st, metas);
                w.set_ws_slot_picker_open(true);
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_quicklaunch_apply(move |id, slot, pinned| {
            let st = st.clone();
            let weak = weak.clone();
            let opened = opened.clone();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                if !w.get_ws_slot_picker_open() || w.get_ws_slot_picker_id() != id {
                    w.set_ws_quicklaunch_busy(false);
                    return;
                }
                let dir = paths::workspaces_dir();
                let metas = workspace::list_named_workspaces(&dir);
                let now = assignments(&metas);
                if *opened.borrow() != now {
                    *opened.borrow_mut() = now;
                    publish_workspaces_ui(&w, &st, metas);
                    w.set_ws_quicklaunch_error(
                        i18n::tr(st.config.borrow().language, "ws_quicklaunch_changed").into(),
                    );
                    w.set_ws_quicklaunch_busy(false);
                    return;
                }
                let wanted = u8::try_from(slot).ok().filter(|value| *value > 0);
                let result = if (0..=i32::from(workspace::MAX_WORKSPACE_SLOT)).contains(&slot) {
                    workspace::set_workspace_quicklaunch(&dir, id.as_str(), wanted, pinned)
                } else {
                    Err(favnyr_core::error::Error::Workspace(
                        "invalid workspace slot".into(),
                    ))
                };
                let metas = workspace::list_named_workspaces(&dir);
                *opened.borrow_mut() = assignments(&metas);
                publish_workspaces_ui(&w, &st, metas);
                w.set_ws_quicklaunch_busy(false);
                match result {
                    Ok(previous) => {
                        w.set_ws_slot_picker_open(false);
                        if previous.is_some() {
                            w.set_ws_toast(w.global::<crate::Strings>().get_ws_toast_slot_moved());
                        }
                    }
                    Err(err) => {
                        error!(error = %err, "saving workspace quick launch failed");
                        w.set_ws_quicklaunch_error(
                            w.global::<crate::Strings>().get_ws_quicklaunch_failed(),
                        );
                    }
                }
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_load_pinned(move |id| {
            let st = st.clone();
            let weak = weak.clone();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                if w.get_popup_overlay_open() {
                    return;
                }
                let metas = workspace::list_named_workspaces(&paths::workspaces_dir());
                let valid = metas
                    .iter()
                    .any(|meta| meta.id == id.as_str() && meta.pinned);
                if valid {
                    request_load(&w, &st, id.as_str());
                } else {
                    notice(
                        &w,
                        i18n::tr(st.config.borrow().language, "ws_quicklaunch_load_failed"),
                        NoticeKind::Error,
                    );
                    publish_workspaces_ui(&w, &st, metas);
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(index: u8, pinned: bool) -> workspace::NamedWorkspaceMeta {
        workspace::NamedWorkspaceMeta {
            id: format!("workspace-{index}"),
            name: format!("Workspace{index:02}"),
            views: 1,
            tabs: 1,
            saved_at: u64::from(index),
            slot: Some(index),
            pinned,
            theme: None,
        }
    }

    #[test]
    fn stepping_through_pinned_workspaces_wraps_and_starts_from_an_end() {
        let pinned: Vec<SharedString> = ["workspace-2", "workspace-4", "workspace-6"]
            .into_iter()
            .map(SharedString::from)
            .collect();
        let step =
            |current, forward| step_target(&pinned, current, forward).map(|id| id.to_string());
        assert_eq!(step("workspace-4", true).as_deref(), Some("workspace-6"));
        assert_eq!(step("workspace-4", false).as_deref(), Some("workspace-2"));
        assert_eq!(step("workspace-6", true).as_deref(), Some("workspace-2"));
        assert_eq!(step("workspace-2", false).as_deref(), Some("workspace-6"));
        assert_eq!(step("", true).as_deref(), Some("workspace-2"));
        assert_eq!(step("", false).as_deref(), Some("workspace-6"));
        assert_eq!(step_target(&[], "workspace-4", true), None);
    }

    #[test]
    fn quicklaunch_projection_orders_pins_and_reflects_collection_changes() {
        let keys = shortcuts::Keymap::build(&Default::default());
        let mut metas = vec![meta(3, true), meta(2, false), meta(1, true)];
        let render = |slot| keys.chord_of(&format!("load-workspace-{slot}")).to_owned();
        let entries = project(&metas, render);
        assert_eq!(
            entries.iter().map(|entry| entry.slot).collect::<Vec<_>>(),
            [1, 3]
        );
        assert_eq!(entries[0].tooltip, "Workspace01 (Ctrl+1)");
        metas[2].name = "Workspace04".into();
        metas[2].slot = Some(8);
        let entries = project(&metas, render);
        assert_eq!(entries[1].name, "Workspace04");
        assert_eq!(entries[1].tooltip, "Workspace04 (Ctrl+8)");
        metas[0].pinned = false;
        assert_eq!(project(&metas, render).len(), 1);
        metas.pop();
        assert!(project(&metas, render).is_empty());
    }

    #[test]
    fn quicklaunch_projection_discards_invalid_and_duplicate_slots() {
        let mut duplicate = meta(1, true);
        duplicate.id = "workspace-2".into();
        let mut invalid = meta(3, true);
        invalid.slot = Some(0);
        let entries = project(&[meta(1, true), duplicate, invalid], |_| String::new());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "workspace-1");
    }

    #[test]
    fn quicklaunch_projection_uses_effective_keys_and_keeps_unbound_pins() {
        let overrides = [
            ("load-workspace-1".into(), String::new()),
            ("load-workspace-3".into(), "Alt+J".into()),
        ]
        .into_iter()
        .collect();
        let keys = shortcuts::Keymap::build(&overrides);
        let metas = vec![meta(3, true), meta(1, true)];
        let entries = project(&metas, |slot| {
            keys.chord_of(&format!("load-workspace-{slot}")).to_owned()
        });
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].tooltip, "Workspace01");
        assert_eq!(entries[1].tooltip, "Workspace03 (Alt+J)");
        let mut changed = metas.clone();
        changed[0].saved_at += 1;
        changed[0].name = "Workspace04".into();
        assert_eq!(assignments(&changed), assignments(&metas));
        changed[0].slot = Some(5);
        assert_ne!(assignments(&changed), assignments(&metas));
    }
}
