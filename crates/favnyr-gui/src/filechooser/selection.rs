//! Selection state independent of the explorer, UI toolkit and D-Bus transport.

use std::collections::BTreeSet;
use std::ffi::{CString, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use favnyr_core::fs::Entry;

/// Portal paths are absolute native filenames with one trailing NUL byte.
pub(super) fn native_path(bytes: Vec<u8>) -> Result<PathBuf, &'static str> {
    let Some((&0, bytes)) = bytes.split_last() else {
        return Err("path must be NUL terminated");
    };
    if bytes.contains(&0) || !bytes.starts_with(b"/") {
        return Err("path must be absolute and contain no embedded NUL");
    }
    Ok(PathBuf::from(OsString::from_vec(bytes.to_vec())))
}

/// POSIX filename patterns operate on native bytes, never lossy UI labels.
pub(super) struct Glob(CString);

impl Glob {
    pub(super) fn new(pattern: &str) -> Result<Self, &'static str> {
        if pattern.len() > 4096 {
            return Err("filename pattern is too long");
        }
        CString::new(pattern)
            .map(Self)
            .map_err(|_| "invalid filename pattern")
    }

    pub(super) fn matches(&self, path: &Path) -> bool {
        unsafe extern "C" {
            fn fnmatch(
                pattern: *const std::ffi::c_char,
                name: *const std::ffi::c_char,
                flags: std::ffi::c_int,
            ) -> std::ffi::c_int;
        }
        let Some(name) = path.file_name() else {
            return false;
        };
        let Ok(name) = CString::new(name.as_bytes()) else {
            return false;
        };
        // Both arguments remain alive and NUL terminated during the call.
        unsafe { fnmatch(self.0.as_ptr(), name.as_ptr(), 0) == 0 }
    }
}

#[derive(Default)]
pub(super) struct Selection {
    pub(super) entries: Vec<Entry>,
    pub(super) chosen: BTreeSet<usize>,
    pub(super) cursor: Option<usize>,
    anchor: Option<usize>,
}

impl Selection {
    pub(super) fn replace(&mut self, entries: Vec<Entry>) {
        self.entries = entries;
        self.chosen.clear();
        self.cursor = None;
        self.anchor = None;
    }

    pub(super) fn select(&mut self, index: usize, multiple: bool, toggle: bool, range: bool) {
        if index >= self.entries.len() {
            return;
        }
        self.cursor = Some(index);
        if multiple && range {
            let anchor = self.anchor.unwrap_or(index);
            if !toggle {
                self.chosen.clear();
            }
            self.chosen.extend(anchor.min(index)..=anchor.max(index));
        } else {
            if !multiple || !toggle {
                self.chosen.clear();
            }
            if !self.chosen.insert(index) {
                self.chosen.remove(&index);
            }
            self.anchor = Some(index);
        }
    }

    pub(super) fn all(&mut self, directory: bool, multiple: bool) {
        if !multiple {
            return;
        }
        self.chosen = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.is_dir == directory)
            .map(|(index, _)| index)
            .collect();
    }

    pub(super) fn paths(&self, folder: &Path, directory: bool) -> Vec<PathBuf> {
        if self.chosen.is_empty() && directory {
            return vec![folder.to_owned()];
        }
        let entries: Vec<_> = self
            .chosen
            .iter()
            .filter_map(|&i| self.entries.get(i))
            .collect();
        if entries.iter().any(|entry| entry.is_dir != directory) {
            return Vec::new();
        }
        entries
            .into_iter()
            .map(|entry| entry.path.clone())
            .collect()
    }
}
