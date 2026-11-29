//! Shared favorites presentation and drag placement.
use crate::FavNode;
use favnyr_core::favorites::{FavStore, FlatFav};
use slint::Image;

/// Stable identifiers and indented labels for a destination selector.
pub(crate) fn containers(
    store: &FavStore,
    lang: favnyr_core::Lang,
) -> (Vec<String>, Vec<slint::SharedString>) {
    let mut ids = vec![String::new()];
    let mut labels = vec![crate::i18n::tr(lang, "fav_popup_root").into()];
    for (id, name, depth) in store.containers() {
        ids.push(id);
        labels.push(format!("{}{name}", "   ".repeat(depth.max(0) as usize)).into());
    }
    (ids, labels)
}

pub(crate) fn row(f: &FlatFav, available: bool, is_dir: bool, icon: Image) -> FavNode {
    FavNode {
        id: f.id.clone().into(),
        label: f.name.clone().into(),
        path: f.path.clone().into(),
        is_container: f.is_container,
        depth: f.depth,
        expanded: f.expanded,
        has_children: f.has_children,
        available,
        is_dir,
        folder_slot: 0,
        icon,
    }
}

const FAV_ROW_PITCH: f32 = 31.0;

/// From the drag geometry (cursor y, source row top y, source
/// index), computes `(target index, zone)`, zone 0 = before · 1 = inside · 2 = after.
pub(crate) fn fav_drag_target(cur_y: f32, row_top: f32, row_idx: i32, count: i32) -> (i32, i32) {
    if count <= 0 {
        return (0, 1);
    }
    let list_origin = row_top - row_idx as f32 * FAV_ROW_PITCH;
    let hovered = (cur_y - list_origin) / FAV_ROW_PITCH;
    let ti = (hovered.floor() as i32).clamp(0, count - 1);
    let frac = hovered - hovered.floor();
    let zone = if frac < 0.33 {
        0
    } else if frac > 0.66 {
        2
    } else {
        1
    };
    (ti, zone)
}

pub(crate) fn perform_move(fav: &mut FavStore, src_id: &str, target_index: i32, zone: i32) -> bool {
    let (target_id, target_is_container) = {
        let flat = fav.flatten();
        match flat.get(target_index.max(0) as usize) {
            Some(t) => (t.id.clone(), t.is_container),
            None => return false,
        }
    };
    if target_id == src_id {
        return false;
    }
    let target_parent = fav
        .nodes
        .iter()
        .find(|n| n.id == target_id)
        .map(|n| n.parent.clone())
        .unwrap_or_default();
    if zone == 1 && target_is_container {
        // Drop INSIDE the container (at the end) + expand it to see the result.
        let ok = fav.move_node(src_id, &target_id, None);
        if ok {
            fav.set_expanded(&target_id, true);
        }
        ok
    } else if zone == 0 {
        // Insert BEFORE the target (same parent).
        fav.move_node(src_id, &target_parent, Some(&target_id))
    } else {
        // Insert AFTER the target = before its next sibling (or at the end).
        let siblings: Vec<String> = fav
            .nodes
            .iter()
            .filter(|n| n.parent == target_parent)
            .map(|n| n.id.clone())
            .collect();
        let before = siblings
            .iter()
            .position(|id| *id == target_id)
            .and_then(|p| siblings.get(p + 1))
            .cloned();
        fav.move_node(src_id, &target_parent, before.as_deref())
    }
}
