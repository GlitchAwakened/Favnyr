//! Filename classification runs once per listing, never during UI filtering.

use favnyr_core::fs::Entry;
use mime::Mime;
use xdg_mime::SharedMimeInfo;

use super::{protocol::Filter, selection::Glob};

enum Rule {
    Name(Glob),
    Mime(Mime),
}

#[derive(Default)]
pub(super) struct Filters {
    rules: Vec<Vec<Rule>>,
    needs_mime: bool,
}

pub(super) struct ListedEntry {
    pub(super) entry: Entry,
    matching: u64,
}

impl ListedEntry {
    pub(super) fn matches(&self, index: usize) -> bool {
        index < 64 && self.matching & (1u64 << index) != 0
    }
}

impl Filters {
    pub(super) fn parse(filters: &[Filter]) -> Result<Self, &'static str> {
        if filters.len() > 64 {
            return Err("Too many filters");
        }
        let mut needs_mime = false;
        let rules = filters
            .iter()
            .map(|(label, rules)| {
                if label.len() > 1024 || rules.len() > 128 {
                    return Err("Filter is too large");
                }
                rules
                    .iter()
                    .map(|(kind, pattern)| match kind {
                        0 => Glob::new(pattern).map(Rule::Name),
                        1 => {
                            if pattern.len() > 255 {
                                return Err("MIME filter is too long");
                            }
                            let value: Mime = pattern.parse().map_err(|_| "Invalid MIME filter")?;
                            let (major, minor) = value
                                .essence_str()
                                .split_once('/')
                                .ok_or("Invalid MIME filter")?;
                            if value.params().next().is_some()
                                || major.is_empty()
                                || minor.is_empty()
                                || (major.contains('*') && major != "*")
                                || (minor.contains('*') && minor != "*")
                                || (major == "*" && minor != "*")
                            {
                                return Err("Invalid MIME filter");
                            }
                            needs_mime = true;
                            Ok(Rule::Mime(value))
                        }
                        _ => Err("Unknown filter rule kind"),
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { rules, needs_mime })
    }

    pub(super) fn annotate(
        &self,
        entries: Vec<Entry>,
        database: &mut Option<SharedMimeInfo>,
    ) -> Vec<ListedEntry> {
        entries
            .into_iter()
            .map(|entry| {
                let matching = if entry.is_dir || self.rules.is_empty() {
                    u64::MAX
                } else {
                    let types = if self.needs_mime {
                        // Read once and kept for the dialog's whole life: the
                        // shared type database is large, and nothing installs
                        // new types in the seconds a dialog stays open.
                        let db = database.get_or_insert_with(SharedMimeInfo::new);
                        // Only classification uses text; selection and URI encoding retain native bytes.
                        db.get_mime_types_from_file_name(
                            &entry.path.file_name().unwrap_or_default().to_string_lossy(),
                        )
                    } else {
                        Vec::new()
                    };
                    self.rules
                        .iter()
                        .enumerate()
                        .fold(0, |bits, (index, rules)| {
                            let matched = rules.is_empty()
                                || rules.iter().any(|rule| match rule {
                                    Rule::Name(glob) => glob.matches(&entry.path),
                                    Rule::Mime(wanted) => {
                                        wanted == &mime::STAR_STAR
                                            || database.as_ref().is_some_and(|db| {
                                                types.iter().any(|candidate| {
                                                    db.mime_type_subclass(candidate, wanted)
                                                })
                                            })
                                    }
                                });
                            bits | (u64::from(matched) << index)
                        })
                };
                ListedEntry { entry, matching }
            })
            .collect()
    }
}

#[cfg(test)]
pub(super) fn test_database(root: &std::path::Path) -> SharedMimeInfo {
    let directory = root.join("mime");
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(directory.join("globs2"), "50:image/png:*.png\n50:text/plain:*.txt\n50:application/pdf:*.pdf\n50:application/vnd.openxmlformats-officedocument.wordprocessingml.document:*.docx\n50:application/x-document:*.doc01\n50:application/x-child:*.doc02\n50:application/x-alias:*.alias\n50:application/x-archive:*.tar.gz\n60:application/x-case:*.CAP:cs\n").unwrap();
    std::fs::write(directory.join("aliases"), "application/x-alias image/png\n").unwrap();
    std::fs::write(
        directory.join("subclasses"),
        "application/x-document text/plain\napplication/x-child application/x-document\n",
    )
    .unwrap();
    SharedMimeInfo::new_for_directory(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn mixed_filters_use_names_aliases_inheritance_and_native_paths() {
        let folder = crate::test_support::TestFolder::new();
        let mut database = Some(test_database(&folder.0));
        let files = folder.0.join("folder01");
        std::fs::create_dir(&files).unwrap();
        std::fs::create_dir(files.join("folder02")).unwrap();
        for name in [
            "file.PNG",
            "file.txt",
            "file.pdf",
            "file.docx",
            "file.doc01",
            "file.doc02",
            "file.alias",
            "file.tar.gz",
            "file.CAP",
            "file.cap",
            "unknown",
        ] {
            std::fs::write(files.join(name), []).unwrap();
        }
        let native = std::ffi::OsString::from_vec(b"file\xff.png".to_vec());
        std::fs::write(files.join(&native), []).unwrap();
        let specs = vec![
            ("Images".into(), vec![(1, "image/*".into())]),
            ("Text".into(), vec![(1, "text/plain".into())]),
            (
                "Mixed".into(),
                vec![(1, "image/png".into()), (0, "*.txt".into())],
            ),
            ("Archive".into(), vec![(1, "application/x-archive".into())]),
            ("Case".into(), vec![(1, "application/x-case".into())]),
            ("All".into(), vec![(1, "*/*".into())]),
            ("Glob".into(), vec![(0, "*.PNG".into())]),
            ("PDF".into(), vec![(1, "application/pdf".into())]),
            (
                "Document".into(),
                vec![(
                    1,
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                        .into(),
                )],
            ),
            (
                "Documents".into(),
                vec![(0, "*.pdf".into()), (0, "*.docx".into())],
            ),
        ];
        let filters = Filters::parse(&specs).unwrap();
        let listed = filters.annotate(
            favnyr_core::fs::list_dir(&files, false).unwrap(),
            &mut database,
        );
        let matches = |name: &std::ffi::OsStr, index| {
            listed
                .iter()
                .find(|item| item.entry.path.file_name() == Some(name))
                .unwrap()
                .matches(index)
        };
        assert!(matches("file.PNG".as_ref(), 0));
        assert!(matches("file.alias".as_ref(), 0));
        assert!(matches(&native, 0));
        assert!(matches("file.doc02".as_ref(), 1));
        assert!(!matches("file.PNG".as_ref(), 1));
        assert!(matches("file.txt".as_ref(), 2));
        assert!(matches("file.PNG".as_ref(), 2));
        assert!(matches("file.tar.gz".as_ref(), 3));
        assert!(matches("file.CAP".as_ref(), 4));
        assert!(!matches("file.cap".as_ref(), 4));
        assert!(!matches("unknown".as_ref(), 0));
        assert!(listed.iter().all(|item| item.matches(5)));
        assert!(matches("file.PNG".as_ref(), 6));
        assert!(!matches(&native, 6));
        assert!(matches("file.pdf".as_ref(), 7));
        assert!(!matches("file.docx".as_ref(), 7));
        assert!(matches("file.docx".as_ref(), 8));
        assert!(!matches("file.pdf".as_ref(), 8));
        assert!(matches("file.pdf".as_ref(), 9));
        assert!(matches("file.docx".as_ref(), 9));
        assert!(!matches("file.txt".as_ref(), 9));
        assert!((0..specs.len()).all(|index| matches("folder02".as_ref(), index)));
        assert!(!matches("folder02".as_ref(), 64));
        let mut unused = None;
        Filters::parse(&specs[6..7]).unwrap().annotate(
            favnyr_core::fs::list_dir(&files, false).unwrap(),
            &mut unused,
        );
        assert!(unused.is_none());
    }

    #[test]
    fn invalid_mime_rules_are_rejected_before_loading_any_database() {
        for pattern in [
            "",
            "image",
            "image/",
            "*/png",
            "image/p*",
            "image/*+xml",
            "image/png; charset=utf-8",
            "image/png\0",
        ] {
            assert!(
                Filters::parse(&[("Filter".into(), vec![(1, pattern.into())])]).is_err(),
                "{pattern}"
            );
        }
        assert!(Filters::parse(&[("Filter".into(), vec![(2, "*.png".into())])]).is_err());
        assert!(Filters::parse(&vec![("Filter".into(), vec![]); 65]).is_err());
        assert!(Filters::parse(&[("Filter".into(), vec![(1, "image/svg+xml".into())])]).is_ok());
    }
}
