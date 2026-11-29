//! Sidebar entries the user chose not to see.
//!
//! An entry is identified by the path its row carries: a drive letter or a
//! mount point, a network location, the device handle of a volume or a phone,
//! and for a shortcut the path the system declares before any rename made
//! from inside the application. Hiding an entry never touches the place
//! itself. Like the order of the sections, the list is a global preference
//! that does not change with the workspace.

use crate::config::SidebarSection;
use crate::fs::ops::paths_equal;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// One entry hidden from a sidebar section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiddenPlace {
    pub path: String,
    /// Name kept for the restore list. A place that is absent, such as an
    /// unplugged drive, can no longer say what it is called.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

/// Hidden entries of the three sections the system fills. Favorites are
/// managed by the user, who removes them instead of hiding them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidebarHiddenPlaces {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub drives: Vec<HiddenPlace>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shortcuts: Vec<HiddenPlace>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub network: Vec<HiddenPlace>,
}

impl SidebarHiddenPlaces {
    pub fn is_empty(&self) -> bool {
        self.drives.is_empty() && self.shortcuts.is_empty() && self.network.is_empty()
    }

    /// Entries hidden from `section`, in the order they were hidden.
    pub fn section(&self, section: SidebarSection) -> &[HiddenPlace] {
        match section {
            SidebarSection::Drives => &self.drives,
            SidebarSection::Shortcuts => &self.shortcuts,
            SidebarSection::Network => &self.network,
            SidebarSection::Favorites => &[],
        }
    }

    fn section_mut(&mut self, section: SidebarSection) -> Option<&mut Vec<HiddenPlace>> {
        match section {
            SidebarSection::Drives => Some(&mut self.drives),
            SidebarSection::Shortcuts => Some(&mut self.shortcuts),
            SidebarSection::Network => Some(&mut self.network),
            SidebarSection::Favorites => None,
        }
    }

    pub fn is_hidden(&self, section: SidebarSection, path: &Path) -> bool {
        self.section(section)
            .iter()
            .any(|hidden| paths_equal(Path::new(&hidden.path), path))
    }

    /// Hides `path` from `section`. Returns `true` only if the list changed.
    pub fn hide(&mut self, section: SidebarSection, path: &Path, name: &str) -> bool {
        if path.as_os_str().is_empty() || self.is_hidden(section, path) {
            return false;
        }
        let Some(list) = self.section_mut(section) else {
            return false;
        };
        list.push(HiddenPlace {
            path: path.to_string_lossy().into_owned(),
            name: name.to_owned(),
        });
        true
    }

    /// Shows `path` again in `section`. Returns `true` only if the list changed.
    pub fn show(&mut self, section: SidebarSection, path: &Path) -> bool {
        let Some(list) = self.section_mut(section) else {
            return false;
        };
        let before = list.len();
        list.retain(|hidden| !paths_equal(Path::new(&hidden.path), path));
        list.len() != before
    }

    /// Shows every entry of `section` again. Returns `true` only if the list
    /// changed.
    pub fn show_all(&mut self, section: SidebarSection) -> bool {
        self.section_mut(section)
            .is_some_and(|list| !std::mem::take(list).is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hiding_and_showing_report_only_real_changes() {
        let mut hidden = SidebarHiddenPlaces::default();
        let path = Path::new("/media/folder01");
        assert!(hidden.hide(SidebarSection::Drives, path, "folder01"));
        assert!(!hidden.hide(SidebarSection::Drives, path, "folder01"));
        assert!(hidden.is_hidden(SidebarSection::Drives, path));
        // Sections keep their own lists.
        assert!(!hidden.is_hidden(SidebarSection::Network, path));
        assert!(hidden.show(SidebarSection::Drives, path));
        assert!(!hidden.show(SidebarSection::Drives, path));
        assert!(hidden.is_empty());
    }

    #[test]
    fn favorites_and_empty_paths_are_never_hidden() {
        let mut hidden = SidebarHiddenPlaces::default();
        assert!(!hidden.hide(SidebarSection::Favorites, Path::new("/folder01"), ""));
        assert!(!hidden.hide(SidebarSection::Shortcuts, Path::new(""), ""));
        assert!(hidden.is_empty());
    }

    #[test]
    fn show_all_empties_one_section_in_hiding_order() {
        let mut hidden = SidebarHiddenPlaces::default();
        for (section, path, name) in [
            (SidebarSection::Shortcuts, "/home/folder02", "folder02"),
            (SidebarSection::Shortcuts, "/home/folder01", "folder01"),
            (SidebarSection::Network, "/mnt/server01", "server01"),
        ] {
            hidden.hide(section, Path::new(path), name);
        }
        let names: Vec<_> = hidden
            .section(SidebarSection::Shortcuts)
            .iter()
            .map(|place| place.name.as_str())
            .collect();
        assert_eq!(names, ["folder02", "folder01"]);
        assert!(hidden.show_all(SidebarSection::Shortcuts));
        assert!(!hidden.show_all(SidebarSection::Shortcuts));
        assert_eq!(hidden.section(SidebarSection::Network).len(), 1);
    }
}
