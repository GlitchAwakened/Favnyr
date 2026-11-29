//! PDF page previews and page counts using optional Poppler tools.

use std::path::Path;
use std::process::Command;

use super::Thumbnail;
use super::decode::downscale;
use super::tools::{TOOL_TIMEOUT, no_console, run_bounded};

/// Thumbnail of a PDF's 1st page via the **poppler** tools (`pdftoppm` then
/// `pdftocairo`), using optional installed executables.
/// `None` if the file isn't a `.pdf`, if no tool is present, or on
/// failure.
pub fn from_pdf(path: &Path, max_px: u32) -> Option<Thumbnail> {
    from_pdf_page(path, 0, max_px)
}

/// Renders page `page` of a PDF, counted from 0, with its larger side bounded
/// by `max_px`. Both tools write `<prefix>.png` with `-singlefile`. `None` for
/// a page past the end, as for any other failure.
pub fn from_pdf_page(path: &Path, page: u32, max_px: u32) -> Option<Thumbnail> {
    // Strict filter: `generate` routes ALL `Document`s here; only PDF has a
    // render (avoids launching poppler on a .txt/.docx).
    if !is_pdf(path) {
        return None;
    }
    // Unique output prefix in the temp folder → `<prefix>.png`.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let prefix = std::env::temp_dir().join(format!("favnyr-pdf-{stamp}"));
    let png = prefix.with_extension("png");

    let number = page.saturating_add(1);
    let ran = run_pdf_tool("pdftoppm", path, &prefix, number, max_px)
        || run_pdf_tool("pdftocairo", path, &prefix, number, max_px);

    let result = if ran {
        std::fs::read(&png)
            .ok()
            .and_then(|bytes| image::load_from_memory(&bytes).ok())
            .map(|img| downscale(img, max_px))
    } else {
        None
    };
    let _ = std::fs::remove_file(&png); // best-effort cleanup
    result
}

/// Number of pages of a PDF, read by `pdfinfo` from the same Poppler tools.
/// `None` when the tool is missing or the document cannot be read.
pub fn pdf_page_count(path: &Path) -> Option<u32> {
    if !is_pdf(path) {
        return None;
    }
    let mut cmd = Command::new("pdfinfo");
    cmd.arg(path);
    no_console(&mut cmd);
    page_count_from_info(&String::from_utf8_lossy(&run_bounded(cmd, TOOL_TIMEOUT)?))
}

fn is_pdf(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// The `Pages:` line of `pdfinfo`'s report.
fn page_count_from_info(info: &str) -> Option<u32> {
    info.lines()
        .find_map(|line| line.strip_prefix("Pages:"))
        .and_then(|count| count.trim().parse().ok())
        .filter(|&count| count > 0)
}

/// Runs a poppler tool (`pdftoppm`/`pdftocairo`) to render page `number`,
/// counted from 1, into `<out_prefix>.png`. Returns `true` if the tool
/// finished successfully.
fn run_pdf_tool(tool: &str, pdf: &Path, out_prefix: &Path, number: u32, max_px: u32) -> bool {
    let number = number.to_string();
    let mut cmd = Command::new(tool);
    // `-f N -l N -singlefile` = that page only; `-scale-to N` bounds the large side.
    cmd.args([
        "-png",
        "-f",
        &number,
        "-l",
        &number,
        "-singlefile",
        "-scale-to",
    ])
    .arg(max_px.to_string())
    .arg(pdf)
    .arg(out_prefix);
    no_console(&mut cmd);
    run_bounded(cmd, TOOL_TIMEOUT).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_count_is_read_from_the_info_report() {
        let info = "Title:          report01\nPages:          12\nEncrypted:      no\n";
        assert_eq!(page_count_from_info(info), Some(12));
        assert_eq!(page_count_from_info("Pages: 0\n"), None);
        assert_eq!(page_count_from_info("Producer: tool01\n"), None);
    }
}
