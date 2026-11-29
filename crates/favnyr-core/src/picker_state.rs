//! Independent dialog preferences and favorites, updated without lost writes.

use crate::{
    ColumnSpec, Config,
    config::SidebarSection,
    favorites::FavStore,
    fs::{SortColumn, SortOrder},
};
use serde::{Deserialize, Serialize};
use std::{fs::OpenOptions, io, path::Path};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PickerState {
    pub width: u32,
    pub height: u32,
    pub sidebar_width: u32,
    pub section_order: [SidebarSection; SidebarSection::COUNT],
    pub collapsed: [bool; SidebarSection::COUNT],
    pub columns: Vec<ColumnSpec>,
    pub sort_column: SortColumn,
    pub sort_order: SortOrder,
    pub grid: bool,
    pub previews: bool,
    pub zoom: i32,
    pub hidden: bool,
    pub favorites: FavStore,
}

impl Default for PickerState {
    fn default() -> Self {
        Self::from_config(&Config::default())
    }
}

impl PickerState {
    pub fn from_config(config: &Config) -> Self {
        Self {
            width: 1040,
            height: 720,
            sidebar_width: config.sidebar_width,
            section_order: config.sidebar_section_order,
            collapsed: [false; SidebarSection::COUNT],
            columns: config.default_columns.clone(),
            sort_column: SortColumn::Name,
            sort_order: SortOrder::Asc,
            grid: config.default_item_arrangement == crate::workspace::ItemArrangement::Grid,
            previews: config.default_preview_mode,
            zoom: config.default_thumbnail_zoom,
            hidden: config.default_show_hidden,
            favorites: FavStore::default(),
        }
        .sanitized()
    }

    fn sanitized(mut self) -> Self {
        self.width = self.width.clamp(480, 3840);
        self.height = self.height.clamp(360, 2160);
        self.sidebar_width = self.sidebar_width.clamp(170, 400);
        self.zoom = self.zoom.clamp(0, 8);
        self.section_order = SidebarSection::sanitized_order(self.section_order);
        self.columns = crate::columns::sanitize(self.columns);
        self
    }

    /// Missing state inherits defaults; invalid state is never overwritten.
    pub fn load(path: &Path, fallback: &Self) -> io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str::<Self>(&text)
                .map(Self::sanitized)
                .map_err(io::Error::other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(fallback.clone()),
            Err(error) => Err(error),
        }
    }

    /// The stable lock is separate from the file replaced by atomic rename.
    /// Call off the UI thread; only the requested fields should be changed.
    pub fn update(path: &Path, fallback: &Self, edit: impl FnOnce(&mut Self)) -> io::Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("Missing preference directory"))?;
        std::fs::create_dir_all(parent)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))?;
        let started = std::time::Instant::now();
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock)
                    if started.elapsed() < std::time::Duration::from_secs(2) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        let mut state = Self::load(path, fallback)?;
        edit(&mut state);
        state = state.sanitized();
        let text = toml::to_string_pretty(&state).map_err(io::Error::other)?;
        crate::paths::write_atomic(path, &text)?;
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_round_trip_and_repair_bounds() {
        let mut state = PickerState {
            width: 1,
            zoom: 100,
            ..PickerState::default()
        };
        state.favorites.add_favorite("", "Folder", "/folder01");
        let text = toml::to_string(&state).unwrap();
        let restored: PickerState = toml::from_str(&text).unwrap();
        let restored = restored.sanitized();
        assert_eq!(restored.width, 480);
        assert_eq!(restored.zoom, 8);
        assert_eq!(restored.favorites, state.favorites);
    }

    #[test]
    fn partial_updates_keep_favorites_and_refuse_corrupt_state() {
        let dir = std::env::temp_dir().join(format!(
            "picker-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("filepicker.toml");
        let fallback = PickerState::default();
        PickerState::update(&path, &fallback, |state| {
            state.favorites.add_favorite("", "Folder", "/folder01");
        })
        .unwrap();
        let result = PickerState::update(&path, &fallback, |state| {
            state.width = 1200;
        })
        .unwrap();
        assert_eq!(result.favorites.nodes.len(), 1);
        assert_eq!(result.width, 1200);
        std::fs::write(&path, "[broken").unwrap();
        assert!(PickerState::update(&path, &fallback, |_| {}).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[broken");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
