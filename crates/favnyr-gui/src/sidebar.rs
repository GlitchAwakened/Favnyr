//! Shared place labels, capacity figures and shortcut resolution.

use crate::{SidebarPlace, i18n};
use favnyr_core::foldertree::{ChildFolder, Expandable, FlatFolder, FolderTree};
use favnyr_core::{
    Lang, fs as rfs,
    fs::ops,
    places::{self, PlaceKind},
};
use slint::SharedString;
use std::{collections::BTreeMap, path::PathBuf};

/// Places that can unfold: folders, the home folder, mounted drives and
/// network locations. The trash, portable devices and volumes that are not
/// mounted have no folder to list.
fn expandable_kind(kind: i32) -> bool {
    matches!(kind, 0 | 1 | 2 | 4)
}

/// The rows of a section: each place, then the descendants it shows. The
/// trees of places no longer listed are dropped; the others keep what they
/// have unfolded.
pub(crate) fn rows_with_trees(
    trees: &mut std::collections::HashMap<(i32, PathBuf), FolderTree>,
    section: i32,
    places: Vec<SidebarPlace>,
) -> Vec<SidebarPlace> {
    let mut seen: Vec<(i32, PathBuf)> = Vec::new();
    let mut rows = Vec::with_capacity(places.len());
    for mut place in places {
        if !expandable_kind(place.kind) || place.path.is_empty() {
            rows.push(place);
            continue;
        }
        let key = (section, PathBuf::from(place.path.as_str()));
        let tree = trees.entry(key.clone()).or_default();
        tree.set_roots([ChildFolder {
            name: place.label.to_string(),
            path: key.1.clone(),
            has_subfolders: None,
        }]);
        let mut flat = tree.flatten().into_iter();
        if let Some(root) = flat.next() {
            place.root = place.path.clone();
            apply_flags(&mut place, &root);
        }
        rows.push(place.clone());
        rows.extend(flat.map(|row| child_row(&place.root, &row)));
        seen.push(key);
    }
    trees.retain(|key, _| key.0 != section || seen.contains(key));
    rows
}

pub(crate) fn apply_flags(place: &mut SidebarPlace, row: &FlatFolder) {
    place.depth = row.depth as i32;
    place.expandable = row.expandable != Expandable::No;
    place.expanded = row.expanded;
    place.loading = row.loading;
}

/// A descendant row: a plain folder under its place.
pub(crate) fn child_row(root: &SharedString, row: &FlatFolder) -> SidebarPlace {
    let mut place = SidebarPlace {
        label: row.name.as_str().into(),
        path: row.path.display().to_string().into(),
        kind: 0,
        root: root.clone(),
        space_level: -1,
        ..Default::default()
    };
    apply_flags(&mut place, row);
    place
}

/// What the capacity gauge shows for one place. Level `-1` means no gauge.
///
/// Only a local volume that answered gets one. A share is never measured (the
/// call leaves the machine and the answer would describe the server), and
/// neither is a shortcut or the trash, which live on a volume already listed on
/// its own line, stating the same capacity twice under two names reads as a
/// contradiction, not as agreement.
pub(crate) struct DriveSpaceUi {
    /// `-1` no gauge · `0` roomy · `1` low · `2` critical.
    pub(crate) level: i32,
    /// Share of the volume in use, 0..1, the bar grows with it.
    pub(crate) used_ratio: f32,
    /// "26.0 / 57.3 GB", and the used figure alone for a narrow panel.
    pub(crate) text: String,
    pub(crate) text_short: String,
    /// One-line breakdown for the hover hint, where there is room to name
    /// each figure instead of leaving the reader to infer which is which.
    pub(crate) hint: String,
}

impl DriveSpaceUi {
    /// No capacity to show: not a local volume, or one that did not answer.
    fn none() -> Self {
        DriveSpaceUi {
            level: -1,
            used_ratio: 0.0,
            text: String::new(),
            text_short: String::new(),
            hint: String::new(),
        }
    }
}

pub(crate) fn drive_space_ui(place: &favnyr_core::places::Place, lang: Lang) -> DriveSpaceUi {
    use favnyr_core::places::PlaceKind;
    // A volume nobody has mounted has a size but no occupancy: no filesystem is
    // open to report one. It shows the figure and no gauge, an empty bar would
    // claim the volume is empty, which is a different statement.
    if matches!(place.kind, PlaceKind::Volume | PlaceKind::LockedVolume) {
        if place.total_bytes == 0 {
            return DriveSpaceUi::none();
        }
        let size = rfs::format_size(place.total_bytes, i18n::size_units(lang));
        let hint = if place.kind == PlaceKind::LockedVolume {
            "volume_locked_hint"
        } else {
            "volume_not_mounted_hint"
        };
        return DriveSpaceUi {
            level: -1,
            used_ratio: 0.0,
            text: size.clone(),
            text_short: size.clone(),
            hint: i18n::tr(lang, hint).replace("{size}", &size),
        };
    }
    if place.kind != PlaceKind::Drive || place.total_bytes == 0 {
        return DriveSpaceUi::none();
    }
    let total = place.total_bytes;
    let free = place.free_bytes.min(total);
    let used = total - free;
    DriveSpaceUi {
        // The warning still comes from what is LEFT: that is the figure that
        // decides whether the next operation fits, whatever the gauge draws.
        level: rfs::free_space_level(free, total),
        used_ratio: used as f32 / total as f32,
        text: rfs::format_used_total(used, total, i18n::size_units(lang)),
        text_short: rfs::format_size(used, i18n::size_units(lang)),
        hint: i18n::tr(lang, "drive_space_hint")
            .replace("{free}", &rfs::format_size(free, i18n::size_units(lang)))
            .replace("{used}", &rfs::format_size(used, i18n::size_units(lang)))
            .replace("{total}", &rfs::format_size(total, i18n::size_units(lang))),
    }
}

// Icon code (see SidebarItem): 0 folder · 1 home · 2 drive · 3
// trash · 4 network · 5 phone · 6 unmounted volume · 7 locked volume.
fn kind_code(k: PlaceKind) -> i32 {
    match k {
        PlaceKind::Folder => 0,
        PlaceKind::Home => 1,
        PlaceKind::Drive => 2,
        PlaceKind::Trash => 3,
        PlaceKind::Network => 4,
        PlaceKind::Volume => 6,
        PlaceKind::LockedVolume => 7,
    }
}

pub(crate) fn place_item(p: places::Place, lang: Lang) -> SidebarPlace {
    let space = drive_space_ui(&p, lang);
    SidebarPlace {
        label: p.name.into(),
        // A volume that is not mounted has no path yet. Like a portable
        // device, it travels as the handle its own backend understands,
        // here the block device that would be mounted, and `kind` tells
        // the click handler how to read it.
        path: if matches!(p.kind, PlaceKind::Volume | PlaceKind::LockedVolume) {
            p.device.clone().into()
        } else {
            p.path.display().to_string().into()
        },
        kind: kind_code(p.kind),
        removable: p.removable,
        hotplug: p.hotplug,
        device: p.device.into(),
        space_level: space.level,
        space_used_ratio: space.used_ratio,
        space_text: space.text.into(),
        space_text_short: space.text_short.into(),
        space_hint: space.hint.into(),
        // Tree flags are filled by rows_with_trees after discovery.
        root: SharedString::new(),
        depth: 0,
        expandable: false,
        expanded: false,
        loading: false,
    }
}

/// Every shortcut, its configured redirects resolved without touching network
/// destinations, paired with the path the system declares for it. That
/// original path identifies a hidden shortcut: renaming the folder from
/// inside the application changes the redirect, not the original.
pub(crate) fn shortcut_entries(
    redirects: &BTreeMap<String, String>,
) -> Vec<(PathBuf, places::Place)> {
    let mut shortcuts = places::user_place_candidates()
        .into_iter()
        .filter_map(|mut place| {
            let origin = place.path.clone();
            let mut path = place.path.clone();
            // Each rename normally updates the original redirect in place.
            // The bounded loop also repairs earlier chained entries safely.
            for _ in 0..=redirects.len() {
                let Some(next) = redirects.get(&path.to_string_lossy().into_owned()) else {
                    break;
                };
                let next = PathBuf::from(next);
                if ops::paths_equal(&next, &path) {
                    break;
                }
                path = next;
            }
            // A shortcut on a network mount is kept without being touched: a
            // bookmarked share whose server is offline could otherwise stall
            // this thread on every rebuild. Its tab reports it if unreachable.
            if !places::is_network_path(&path) && !path.is_dir() {
                return None;
            }
            if path != place.path {
                place.path = path;
                place.name = place
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| place.path.display().to_string());
            }
            Some((origin, place))
        })
        .collect::<Vec<_>>();
    // Following a rename can lead a shortcut onto a folder another one shows.
    places::dedup_by_path(&mut shortcuts, |(_, place)| &place.path);
    shortcuts
}
