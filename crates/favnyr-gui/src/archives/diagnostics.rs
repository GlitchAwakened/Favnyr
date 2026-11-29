//! Bounded parsing of console progress and the first item-level diagnostic.

use std::{
    collections::VecDeque,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// Output lines kept to say in the log why 7-Zip failed. Its reason comes
/// last, after the summary of what it was doing.
const KEPT_LINES: usize = 12;

#[derive(Debug, Default)]
pub struct Failure {
    pub path: Option<PathBuf>,
    pub kind: Option<ErrorKind>,
}

#[derive(Default)]
pub(super) struct Diagnostics {
    line: Vec<u8>,
    pub password_prompt: bool,
    pub wrong_password: bool,
    pub progress: Option<u8>,
    first: Option<Failure>,
    pending: Option<Option<ErrorKind>>,
    truncated: bool,
    /// The last lines of output, progress excluded.
    tail: VecDeque<String>,
}

fn reason(text: &str) -> Option<ErrorKind> {
    let text = text.to_ascii_lowercase();
    if text.contains("used by another process")
        || text.contains("sharing violation")
        || text.contains("resource busy")
    {
        Some(ErrorKind::ResourceBusy)
    } else if text.contains("permission denied") || text.contains("access is denied") {
        Some(ErrorKind::PermissionDenied)
    } else if text.contains("no space") || text.contains("disk is full") {
        Some(ErrorKind::StorageFull)
    } else if text.contains("cannot find") || text.contains("no such file") {
        Some(ErrorKind::NotFound)
    } else {
        None
    }
}

impl Diagnostics {
    pub fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if matches!(byte, b'\r' | b'\n' | 8) {
                self.inspect();
                self.record();
                self.keep();
                self.line.clear();
                self.truncated = false;
            } else if self.line.len() < 8192 {
                self.line.push(byte);
            } else {
                self.truncated = true;
            }
        }
        // Prompts can wait for stdin without terminating their line.
        self.inspect();
    }

    fn inspect(&mut self) {
        let line = String::from_utf8_lossy(&self.line).to_ascii_lowercase();
        self.password_prompt |= line.contains("enter password");
        self.wrong_password |=
            line.contains("wrong password") || line.contains("password is incorrect");
        if let Some((number, _)) = line.trim_start().split_once('%')
            && let Ok(value) = number.parse::<u8>()
            && value <= 100
        {
            self.progress = Some(value);
        }
    }

    fn record(&mut self) {
        if self.truncated || self.first.as_ref().is_some_and(|f| f.path.is_some()) {
            self.pending = None;
            return;
        }
        let Ok(line) = std::str::from_utf8(&self.line) else {
            self.pending = None;
            return;
        };
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if let Some(message) = line
            .strip_prefix("WARNING:")
            .or_else(|| line.strip_prefix("ERROR:"))
        {
            let kind = reason(message);
            self.first.get_or_insert(Failure { path: None, kind });
            // Colon-separated diagnostics put the item last; drive-letter colons
            // have no surrounding spaces and therefore remain part of the path.
            if let Some((_, path)) = message.rsplit_once(" : ")
                && [
                    "cannot open file",
                    "can not open file",
                    "can not open output file",
                    "data error",
                    "crc failed",
                ]
                .iter()
                .any(|prefix| {
                    message
                        .trim_start()
                        .to_ascii_lowercase()
                        .starts_with(prefix)
                })
                && reason(path).is_none()
                && valid_path_line(path)
            {
                self.first = Some(Failure {
                    path: Some(path.trim().into()),
                    kind,
                });
                self.pending = None;
            } else {
                self.pending = Some(kind);
            }
        } else if let Some(kind) = self.pending.take()
            && valid_path_line(line)
        {
            self.first = Some(Failure {
                path: Some(line.into()),
                kind,
            });
        }
    }

    fn keep(&mut self) {
        let line = String::from_utf8_lossy(&self.line);
        let line = line.trim();
        if line.is_empty() || is_progress(line) {
            return;
        }
        if self.tail.len() == KEPT_LINES {
            self.tail.pop_front();
        }
        self.tail.push_back(line.to_owned());
    }

    /// The last lines this stream printed, an unfinished one included, for
    /// the log: 7-Zip's exit code alone does not say what went wrong.
    pub fn output(&self) -> String {
        let mut lines: Vec<&str> = self.tail.iter().map(String::as_str).collect();
        let pending = String::from_utf8_lossy(&self.line);
        let pending = pending.trim();
        if !pending.is_empty() && !is_progress(pending) {
            lines.push(pending);
        }
        lines.join("\n")
    }

    pub fn finish(mut self, cwd: &Path) -> Option<Failure> {
        self.record();
        let mut failure = self.first?;
        if let Some(path) = &mut failure.path
            && path.is_relative()
        {
            *path = cwd.join(&*path);
        }
        Some(failure)
    }
}

fn valid_path_line(line: &str) -> bool {
    !line.is_empty()
        && !line.chars().any(char::is_control)
        && ![
            "WARNING",
            "ERROR",
            "Warnings:",
            "Errors:",
            "Files:",
            "Folders:",
            "Files read",
            "Archive size:",
            "Scan WARNINGS:",
            "System ERROR:",
            "Everything is Ok",
            "Enter password",
            "Break signaled",
        ]
        .iter()
        .any(|s| line.starts_with(s))
        && !is_progress(line)
}

/// A progress line, such as `42%` or `42% 3 - folder01/my_file.txt`, as
/// opposed to a file whose name merely contains a percent sign.
fn is_progress(line: &str) -> bool {
    line.split_once('%').is_some_and(|(prefix, suffix)| {
        prefix.trim().parse::<u8>().is_ok()
            && (suffix.is_empty() || suffix.starts_with(char::is_whitespace))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_streams_keep_the_first_complete_item_and_reason() {
        let mut parser = Diagnostics::default();
        parser.feed(b"WARNING: The process cannot access the file because it is being used by another process.\n\nfolder01/my_");
        parser.feed(b"file.txt\r\nWARNING: Access is denied\nfolder02/other.txt\n");
        let failure = parser.finish(Path::new("root")).unwrap();
        assert_eq!(
            failure.path.unwrap(),
            Path::new("root").join("folder01/my_file.txt")
        );
        assert_eq!(failure.kind, Some(ErrorKind::ResourceBusy));
    }

    #[test]
    fn inline_paths_eof_and_unicode_are_preserved() {
        let mut parser = Diagnostics::default();
        parser.feed("ERROR: Cannot open file : Permission denied : folder01/文件.txt".as_bytes());
        let failure = parser.finish(Path::new("root")).unwrap();
        assert_eq!(
            failure.path.unwrap(),
            Path::new("root").join("folder01/文件.txt")
        );
        assert_eq!(failure.kind, Some(ErrorKind::PermissionDenied));
    }

    #[test]
    fn summaries_and_truncated_lines_are_not_reported_as_paths() {
        let mut parser = Diagnostics::default();
        parser.feed(b"WARNING: Access is denied\nFiles: 2\n");
        assert!(parser.finish(Path::new("root")).unwrap().path.is_none());
        let mut parser = Diagnostics::default();
        parser.feed(b"WARNING: Access is denied\n");
        parser.feed(&vec![b'a'; 9000]);
        assert!(parser.finish(Path::new("root")).unwrap().path.is_none());
    }

    #[test]
    fn the_log_keeps_the_last_lines_without_progress() {
        let mut parser = Diagnostics::default();
        parser.feed(b"Extracting archive: my_archive.zip\n  0%\x08\x08\x08\x08 42% 3 - folder01\n");
        parser.feed(b"ERROR: Data Error : folder01/my_file.pdf\n50%.txt\nSub items Errors: 1");
        assert_eq!(
            parser.output(),
            "Extracting archive: my_archive.zip\nERROR: Data Error : folder01/my_file.pdf\n\
             50%.txt\nSub items Errors: 1"
        );
        let mut long = Diagnostics::default();
        for index in 0..20 {
            long.feed(format!("line {index}\n").as_bytes());
        }
        assert!(long.output().starts_with("line 8\n"));
        assert!(long.output().ends_with("line 19"));
    }

    #[test]
    fn numeric_percent_filename_is_not_confused_with_progress() {
        let mut parser = Diagnostics::default();
        parser.feed(b"WARNING: Access is denied\n50%.txt\n");
        assert_eq!(
            parser.finish(Path::new("root")).unwrap().path,
            Some(Path::new("root").join("50%.txt"))
        );
    }
}
