//! What an address bar can offer while a folder path is being typed.
//!
//! The bar hands over its raw text; this module says which folder is to be
//! read, which part of the text is a name being spelled out, and what may be
//! added to it once the candidates are known. Nothing here touches a disk, so
//! every rule below is decided and tested on its own.
//!
//! Expansion of `~` and of the platform's variables belongs to
//! [`crate::fs::expand_typed_path`]; this module calls it rather than
//! repeating it, and keeps the text exactly as typed on the side that is shown.

use std::path::PathBuf;

/// A typed address cut at its last separator.
pub struct TypedAddress {
    /// The folder to read, expanded the way the address bar expands it.
    pub dir: PathBuf,
    /// What follows the separator: the name being spelled out, empty when the
    /// text ends on the separator itself and the whole folder is offered.
    pub fragment: String,
    /// The text up to and including that separator, exactly as typed. A
    /// completion is grafted onto this, so an address opening on `~` or on a
    /// variable keeps the short spelling its author chose.
    pub prefix: String,
    /// The separator this very text used, which a completion repeats rather
    /// than imposing the platform's own.
    pub separator: char,
}

/// Is this character a separator on this platform? A backslash is an ordinary
/// character in a name outside Windows, so it only separates there.
fn is_separator(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// A drive root spelling, before any folder separator has been typed.
/// Availability is supplied by the caller; this parser performs no I/O.
pub fn drive_root(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if (bytes.len() == 1 || (bytes.len() == 2 && bytes[1] == b':'))
        && bytes[0].is_ascii_alphabetic()
    {
        Some(format!("{}:\\", char::from(bytes[0].to_ascii_uppercase())))
    } else {
        None
    }
}

/// The scheme of an address that names a location no filesystem call can
/// reach, `smb://…` or `sftp://…` among them.
///
/// `None` for anything that is, or could be, a path. A Windows drive letter
/// carries a colon as well, so a scheme of a single character is never one;
/// and `file:` is left out because an address bar turns that one into a path
/// before it gets here.
pub fn foreign_uri_scheme(address: &str) -> Option<&str> {
    let (scheme, _) = address.split_once("://")?;
    if scheme.len() < 2 {
        return None;
    }
    let mut characters = scheme.chars();
    let opens_well = characters.next().is_some_and(|c| c.is_ascii_alphabetic());
    let continues_well =
        characters.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !opens_well || !continues_well {
        return None;
    }
    (!scheme.eq_ignore_ascii_case("file")).then_some(scheme)
}

/// Cuts a typed address where its last separator falls.
///
/// `None` when the text carries no separator at all: such an address names
/// nothing the bar can navigate to, so there is nothing to complete either.
pub fn split_typed_address(raw: &str) -> Option<TypedAddress> {
    let at = raw.rfind(is_separator)?;
    // Both separators are one byte, so slicing around `at` stays on character
    // boundaries whatever the rest of the text holds.
    let separator = raw[at..].chars().next()?;
    let prefix = raw[..=at].to_string();
    Some(TypedAddress {
        dir: crate::fs::expand_typed_folder_path(&prefix),
        fragment: raw[at + 1..].to_string(),
        prefix,
        separator,
    })
}

/// How many bytes of `head` the start of `other` agrees with, ignoring case.
///
/// Counted in bytes of `head` so the answer can slice it, and walked character
/// by character so a multi-byte name is never cut in half.
fn shared_prefix_len(head: &str, other: &str) -> usize {
    let mut len = 0;
    let mut others = other.chars();
    for current in head.chars() {
        match others.next() {
            Some(found) if current.to_lowercase().eq(found.to_lowercase()) => {
                len += current.len_utf8();
            }
            _ => break,
        }
    }
    len
}

/// The folder names that spell out the start of `fragment`, in the order
/// given.
///
/// Case is ignored, so a name typed in lower case still finds the folder that
/// carries capitals. A name opening with a dot is offered only once the
/// fragment opens with one too: the dot is how such a folder asks to be left
/// out of an ordinary listing, and a folder the system hides under any other
/// name is a folder like the rest here, reached by spelling its name.
pub fn matching<'a>(names: &'a [String], fragment: &str) -> Vec<&'a str> {
    names
        .iter()
        .map(String::as_str)
        .filter(|name| {
            (fragment.starts_with('.') || !name.starts_with('.'))
                && shared_prefix_len(fragment, name) == fragment.len()
        })
        .collect()
}

/// What a completion would write, and what of it can be shown.
pub struct Completion {
    /// The text that replaces the fragment when the completion is accepted.
    /// Empty when nothing would be gained by accepting it.
    pub applied: String,
    /// The part that can be drawn after what was typed, greyed out. Empty
    /// whenever accepting would also respell what the user has already
    /// written: a name can only be shown as its author is writing it.
    pub shown: String,
}

/// What the candidates agree on beyond the fragment.
///
/// A single candidate settles the whole name and the separator with it, since
/// nothing is left to spell; several agree only as far as they are alike, and
/// the next character is the user's to choose.
pub fn complete(matches: &[&str], fragment: &str, separator: char) -> Completion {
    let Some(first) = matches.first() else {
        return Completion {
            applied: String::new(),
            shown: String::new(),
        };
    };
    let agreed = matches[1..].iter().fold(first.len(), |len, other| {
        len.min(shared_prefix_len(first, other))
    });
    let mut applied = first[..agreed].to_string();
    if matches.len() == 1 {
        applied.push(separator);
    } else if applied.len() == fragment.len() {
        // The candidates diverge where the user stopped: nothing to add, and
        // an empty answer saves every caller the same comparison.
        applied.clear();
    }
    let shown = applied
        .strip_prefix(fragment)
        .filter(|_| !applied.is_empty())
        .unwrap_or_default()
        .to_string();
    Completion { applied, shown }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bare_drive_letters_and_drive_prefixes_offer_a_root() {
        for text in ["q", "Q", "q:", "Q:"] {
            assert_eq!(drive_root(text).as_deref(), Some("Q:\\"));
        }
        for text in ["", "folder01", "1", "é", "Q:folder01", "Q:\\", "/", "\\\\"] {
            assert!(drive_root(text).is_none(), "{text}");
        }
    }

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn an_address_is_cut_at_its_last_separator_and_keeps_its_spelling() {
        let typed = split_typed_address("/folder01/folder02/par").unwrap();
        assert_eq!(typed.dir, PathBuf::from("/folder01/folder02"));
        assert_eq!(typed.fragment, "par");
        assert_eq!(typed.prefix, "/folder01/folder02/");
        assert_eq!(typed.separator, '/');

        // Ending on the separator offers the whole folder.
        let whole = split_typed_address("/folder01/").unwrap();
        assert_eq!(whole.dir, PathBuf::from("/folder01"));
        assert!(whole.fragment.is_empty());

        // The root is a folder like any other.
        let root = split_typed_address("/").unwrap();
        assert_eq!(root.dir, PathBuf::from("/"));
        assert!(root.fragment.is_empty());

        // A short spelling is kept as the user wrote it, while the folder to
        // read is the one it stands for.
        let home = split_typed_address("~/fol").unwrap();
        assert_eq!(home.prefix, "~/");
        assert_eq!(home.fragment, "fol");
        assert_ne!(home.dir, PathBuf::from("~"));

        // Nothing to navigate to, nothing to complete.
        assert!(split_typed_address("folder01").is_none());
        assert!(split_typed_address("").is_none());
    }

    #[test]
    fn candidates_ignore_case_and_leave_dotted_names_out_until_a_dot_is_typed() {
        let listing = names(&[
            "folder01",
            "Folder02",
            "other",
            ".hidden01",
            ".hidden02",
            "Folder03",
        ]);
        assert_eq!(
            matching(&listing, "fol"),
            ["folder01", "Folder02", "Folder03"]
        );
        // Everything but the dotted names, in listing order.
        assert_eq!(
            matching(&listing, ""),
            ["folder01", "Folder02", "other", "Folder03"]
        );
        assert_eq!(matching(&listing, "."), [".hidden01", ".hidden02"]);
        assert_eq!(matching(&listing, ".hidden02"), [".hidden02"]);
        assert!(matching(&listing, "nothing").is_empty());
    }

    #[test]
    fn a_single_candidate_settles_the_name_and_the_separator() {
        let single = complete(&["folder01"], "fol", '/');
        assert_eq!(single.applied, "folder01/");
        assert_eq!(single.shown, "der01/");

        // The whole name typed out still has its separator to gain, so the
        // next folder down is one keystroke away.
        let whole = complete(&["folder01"], "folder01", '/');
        assert_eq!(whole.applied, "folder01/");
        assert_eq!(whole.shown, "/");

        // The separator is the one the text itself used.
        assert_eq!(complete(&["folder01"], "fol", '\\').applied, "folder01\\");
    }

    #[test]
    fn several_candidates_agree_only_as_far_as_they_are_alike() {
        let two = complete(&["folder01", "folder02"], "fol", '/');
        assert_eq!(two.applied, "folder0");
        assert_eq!(two.shown, "der0");

        // Diverging right where the user stopped leaves nothing to add.
        let diverging = complete(&["folder01", "other"], "", '/');
        assert!(diverging.applied.is_empty());
        assert!(diverging.shown.is_empty());

        // Agreeing on a spelling the user has not used is applied, since the
        // name belongs to the folder, but never shown: the grey would respell
        // what is already written.
        let recased = complete(&["Folder01", "Folder02"], "fol", '/');
        assert_eq!(recased.applied, "Folder0");
        assert!(recased.shown.is_empty());
        let alone = complete(&["Folder01"], "fol", '/');
        assert_eq!(alone.applied, "Folder01/");
        assert!(alone.shown.is_empty());

        let none: [&str; 0] = [];
        assert!(complete(&none, "fol", '/').applied.is_empty());
    }

    #[test]
    fn an_address_naming_another_world_is_told_apart_from_a_path() {
        assert_eq!(foreign_uri_scheme("smb://device01/folder01"), Some("smb"));
        assert_eq!(foreign_uri_scheme("sftp://device01/folder01"), Some("sftp"));
        assert_eq!(foreign_uri_scheme("gphoto2://device01/"), Some("gphoto2"));
        // A scheme with no host still names nothing a path can reach.
        assert_eq!(foreign_uri_scheme("smb://"), Some("smb"));

        // Paths, and what the bar already turns into one.
        for address in [
            "/folder01/folder02",
            "folder01",
            "~/folder01",
            "file:///folder01",
            "FILE://device01/folder01",
            // A Windows drive letter carries a colon, and a path may carry a
            // doubled separator after it.
            "C://folder01",
            "C:\\folder01",
            // Not an address at all.
            "",
            "://folder01",
            "1smb://device01",
            "sm b://device01",
        ] {
            assert_eq!(foreign_uri_scheme(address), None, "{address}");
        }
    }

    #[test]
    fn a_multi_byte_name_is_never_cut_in_half() {
        let listing = names(&["éclair01", "éclair02", "autre"]);
        let matches = matching(&listing, "éc");
        assert_eq!(matches, ["éclair01", "éclair02"]);
        let completion = complete(&matches, "éc", '/');
        assert_eq!(completion.applied, "éclair0");
        assert_eq!(completion.shown, "lair0");
    }
}
