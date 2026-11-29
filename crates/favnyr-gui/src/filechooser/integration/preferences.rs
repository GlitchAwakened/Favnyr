//! Reversible FileChooser overrides, preserving the complete effective config.

use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

const INTERFACE: &str = "org.freedesktop.impl.portal.FileChooser";
const MAX_CONFIG: u64 = 1024 * 1024;

#[derive(Debug)]
pub(super) enum Error {
    Io(io::Error),
    Conflict,
    Unsupported,
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

pub(super) type Result<T> = std::result::Result<T, Error>;

pub(super) struct Preferences {
    pub config_home: PathBuf,
    pub search_dirs: Vec<PathBuf>,
    pub desktops: Vec<String>,
    pub journal: PathBuf,
    /// Whether the portal, for an interface a file does not name, carries on
    /// to the next file instead of answering from that file alone. One
    /// preference of our own then suffices, and everything the desktop
    /// declares keeps answering as before.
    pub continues_search: bool,
}

#[derive(Clone)]
struct Record {
    original: Option<String>,
    applied: String,
    mode: u32,
}

impl Record {
    fn check_mode(&self, target: &Path, current: &Option<String>) -> Result<()> {
        if current.is_some() && fs::metadata(target)?.permissions().mode() & 0o7777 != self.mode {
            return Err(Error::Conflict);
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum State {
    Available,
    Enabled,
    External,
}

/// Read bounded UTF-8 configuration; absence is distinct from an empty file.
pub(super) fn read(path: &Path) -> Result<Option<String>> {
    use std::io::Read;
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(Error::Unsupported);
    }
    let mut value = String::new();
    file.take(MAX_CONFIG + 1).read_to_string(&mut value)?;
    if value.len() as u64 > MAX_CONFIG {
        return Err(Error::Unsupported);
    }
    Ok(Some(value))
}

fn regular_or_missing(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(Error::Conflict),
        Ok(meta) if !meta.is_file() => Err(Error::Conflict),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn valid_filename(name: &str) -> bool {
    name == "portals.conf"
        || name.strip_suffix("-portals.conf").is_some_and(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        })
}

pub(super) struct Field {
    line: Option<std::ops::Range<usize>>,
    insert: usize,
    has_group: bool,
    pub value: Option<String>,
}

/// Reject ambiguous files instead of approximating duplicate-group semantics.
pub(super) fn field(text: &str, wanted_group: &str, wanted_key: &str) -> Result<Field> {
    let mut section = String::new();
    let mut groups = std::collections::HashSet::new();
    let mut keys = std::collections::HashSet::new();
    let mut found = None;
    let mut value = None;
    let mut insert = text.len();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let clean = line.trim();
        if !clean.is_empty() && !clean.starts_with('#') {
            if let Some(group) = clean.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                if section == wanted_group {
                    insert = offset;
                }
                if !groups.insert(group.to_owned()) {
                    return Err(Error::Unsupported);
                }
                section = group.to_owned();
                keys.clear();
            } else {
                let (key, content) = clean.split_once('=').ok_or(Error::Unsupported)?;
                let key = key.trim();
                if section.is_empty() || key.is_empty() || !keys.insert(key.to_owned()) {
                    return Err(Error::Unsupported);
                }
                if section == wanted_group && key == wanted_key {
                    found = Some(offset..offset + line.len());
                    value = Some(content.trim().to_owned());
                }
            }
        }
        offset += line.len();
    }
    Ok(Field {
        line: found,
        insert,
        has_group: groups.contains(wanted_group),
        value,
    })
}

fn with_favnyr(text: &str) -> Result<String> {
    let Field {
        line,
        insert,
        has_group,
        ..
    } = field(text, "preferred", INTERFACE)?;
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let replacement = format!("{INTERFACE}=favnyr{newline}");
    let mut result = text.to_owned();
    if let Some(line) = line {
        result.replace_range(line, &replacement);
    } else {
        let mut addition = String::new();
        if insert > 0 && !text[..insert].ends_with('\n') {
            addition.push_str(newline);
        }
        if !has_group {
            addition.push_str(&format!("[preferred]{newline}"));
        }
        addition.push_str(&replacement);
        result.insert_str(insert, &addition);
    }
    Ok(result)
}

impl Preferences {
    fn filename(&self) -> Result<String> {
        let name = self
            .desktops
            .first()
            .map(|d| format!("{d}-portals.conf"))
            .unwrap_or_else(|| "portals.conf".into());
        if !valid_filename(&name) {
            return Err(Error::Unsupported);
        }
        Ok(name)
    }

    /// The files this machine may hold on our behalf, the one to write first.
    ///
    /// A portal that carries on past a file it cannot answer from lets one
    /// generic file serve every session, which a name carrying the desktop
    /// never could. The desktop-named file stays in the list because an
    /// earlier activation may have left one, and it has to be undone.
    fn names(&self) -> Result<Vec<String>> {
        let desktop = self.filename()?;
        let mut names = Vec::new();
        if self.continues_search {
            names.push("portals.conf".to_owned());
        }
        if !names.contains(&desktop) {
            names.push(desktop);
        }
        Ok(names)
    }

    fn path_of(&self, name: &str) -> PathBuf {
        self.config_home.join("xdg-desktop-portal").join(name)
    }

    /// The file an activation writes, which is the first of [`Self::names`].
    #[cfg(test)]
    fn target(&self) -> Result<PathBuf> {
        let names = self.names()?;
        let name = names.first().ok_or(Error::Unsupported)?;
        Ok(self.path_of(name))
    }

    fn effective(&self) -> Result<Option<String>> {
        for dir in &self.search_dirs {
            for name in self
                .desktops
                .iter()
                .map(|d| format!("{d}-portals.conf"))
                .chain(std::iter::once("portals.conf".into()))
            {
                if !valid_filename(&name) {
                    return Err(Error::Unsupported);
                }
                if let Some(text) = read(&dir.join("xdg-desktop-portal").join(name))? {
                    field(&text, "preferred", INTERFACE)?;
                    return Ok(Some(text));
                }
            }
        }
        Ok(None)
    }

    fn records(&self) -> Result<BTreeMap<String, Record>> {
        regular_or_missing(&self.journal)?;
        let Some(text) = read(&self.journal)? else {
            return Ok(BTreeMap::new());
        };
        let table: toml::Table = toml::from_str(&text).map_err(|_| Error::Conflict)?;
        let mut records = BTreeMap::new();
        for (name, value) in table {
            if !valid_filename(&name) {
                return Err(Error::Conflict);
            }
            let table = value.as_table().ok_or(Error::Conflict)?;
            if table
                .keys()
                .any(|key| key != "original" && key != "applied" && key != "mode")
            {
                return Err(Error::Conflict);
            }
            let applied = table
                .get("applied")
                .and_then(toml::Value::as_str)
                .ok_or(Error::Conflict)?
                .to_owned();
            let original = table
                .get("original")
                .map(|v| v.as_str().map(str::to_owned).ok_or(Error::Conflict))
                .transpose()?;
            let mode = table
                .get("mode")
                .and_then(toml::Value::as_integer)
                .filter(|mode| (0..=0o777).contains(mode))
                .ok_or(Error::Conflict)? as u32;
            records.insert(
                name,
                Record {
                    original,
                    applied,
                    mode,
                },
            );
        }
        Ok(records)
    }

    fn save_records(&self, records: &BTreeMap<String, Record>) -> Result<()> {
        if records.is_empty() {
            match fs::remove_file(&self.journal) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        } else {
            let mut table = toml::Table::new();
            for (name, record) in records {
                let mut value = toml::Table::new();
                value.insert("applied".into(), record.applied.clone().into());
                value.insert("mode".into(), i64::from(record.mode).into());
                if let Some(original) = &record.original {
                    value.insert("original".into(), original.clone().into());
                }
                table.insert(name.clone(), value.into());
            }
            let text = toml::to_string(&table).map_err(|_| Error::Conflict)?;
            if text.len() as u64 > MAX_CONFIG {
                return Err(Error::Unsupported);
            }
            write(&self.journal, &text, 0o600)?;
        }
        Ok(())
    }

    pub fn state(&self) -> Result<State> {
        let records = self.records()?;
        for name in self.names()? {
            let target = self.path_of(&name);
            regular_or_missing(&target)?;
            let current = read(&target)?;
            let Some(record) = records.get(&name) else {
                continue;
            };
            record.check_mode(&target, &current)?;
            if current.as_ref() == Some(&record.applied) {
                return Ok(State::Enabled);
            }
            if current != record.original {
                return Err(Error::Conflict);
            }
        }
        let effective = self.effective()?;
        let value = match &effective {
            Some(text) => {
                field(text, "preferred", INTERFACE)?
                    .value
                    .or(field(text, "preferred", "default")?.value)
            }
            None => None,
        };
        if value
            .as_deref()
            .is_some_and(|v| v.split(';').any(|p| p.trim() == "favnyr"))
        {
            return Ok(State::External);
        }
        // Carrying a configuration over needs one to exist; a lone preference
        // stands on its own, and answers for a session that has none.
        if !self.continues_search && effective.is_none() {
            return Err(Error::Unsupported);
        }
        Ok(State::Available)
    }

    pub fn change(&self, enabled: bool) -> Result<()> {
        let parent = self.journal.parent().ok_or(Error::Unsupported)?;
        fs::create_dir_all(parent)?;
        let lock_path = self.journal.with_extension("lock");
        regular_or_missing(&lock_path)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(lock_path)?;
        lock.try_lock().map_err(io::Error::other)?;
        let mut records = self.records()?;
        let names = self.names()?;
        if enabled {
            let (name, older) = names.split_first().ok_or(Error::Unsupported)?;
            // A copy left under the desktop's name by an earlier activation is
            // undone first: one file now answers for every session.
            for name in older {
                self.restore(name, &mut records)?;
            }
            self.enable(name, &mut records)
        } else {
            let mut held = false;
            for name in &names {
                held |= self.restore(name, &mut records)?;
            }
            if held { Ok(()) } else { Err(Error::Conflict) }
        }
    }

    /// Writes the preference into `name`, keeping what that file already held.
    fn enable(&self, name: &str, records: &mut BTreeMap<String, Record>) -> Result<()> {
        let target = self.path_of(name);
        regular_or_missing(&target)?;
        // Managed configurations, including directory symlinks, remain untouched.
        if fs::symlink_metadata(target.parent().unwrap()).is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(Error::Conflict);
        }
        let current = read(&target)?;
        if let Some(record) = records.get(name) {
            record.check_mode(&target, &current)?;
            if current.as_ref() != Some(&record.applied) && current != record.original {
                return Err(Error::Conflict);
            }
        }
        if self.state()? == State::External {
            return Err(Error::Conflict);
        }
        let record = if let Some(record) = records.get(name) {
            record.clone()
        } else {
            // A portal that carries on past this file only needs the one
            // preference, and what the desktop declares keeps answering. One
            // that stops here answers from this file alone, so it carries the
            // whole of the configuration it replaces.
            let source = if self.continues_search {
                current.clone().unwrap_or_default()
            } else {
                self.effective()?.ok_or(Error::Unsupported)?
            };
            Record {
                original: current.clone(),
                applied: with_favnyr(&source)?,
                mode: if current.is_some() {
                    let mode = fs::metadata(&target)?.permissions().mode();
                    if mode & 0o7000 != 0 || mode & 0o222 == 0 {
                        return Err(Error::Unsupported);
                    }
                    mode & 0o777
                } else {
                    0o600
                },
            }
        };
        records.insert(name.to_owned(), record.clone());
        // Write the recovery record first. Both crash windows are recoverable
        // because restoration accepts either the original or applied content.
        self.save_records(records)?;
        if read(&target)? != current {
            return Err(Error::Conflict);
        }
        regular_or_missing(&target)?;
        write(&target, &record.applied, record.mode)
    }

    /// Puts `name` back as its record describes and drops that record.
    /// `false` when no record names it, which leaves the file untouched.
    fn restore(&self, name: &str, records: &mut BTreeMap<String, Record>) -> Result<bool> {
        if !records.contains_key(name) {
            return Ok(false);
        }
        let target = self.path_of(name);
        regular_or_missing(&target)?;
        let current = read(&target)?;
        let record = records.get(name).ok_or(Error::Conflict)?;
        record.check_mode(&target, &current)?;
        if current.as_ref() != Some(&record.applied) && current != record.original {
            return Err(Error::Conflict);
        }
        if current.as_ref() == Some(&record.applied) {
            match &record.original {
                Some(original) => write(&target, original, record.mode)?,
                None => fs::remove_file(&target)?,
            }
        }
        records.remove(name);
        self.save_records(records)?;
        Ok(true)
    }
}

fn write(path: &Path, text: &str, mode: u32) -> Result<()> {
    favnyr_core::paths::write_atomic_with_permissions(
        path,
        text,
        Some(fs::Permissions::from_mode(mode)),
    )?;
    Ok(())
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
