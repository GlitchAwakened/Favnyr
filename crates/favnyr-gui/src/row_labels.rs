//! Shared, listing-time labels for file rows and column headings.
use crate::{ColumnInfo, i18n};
use favnyr_core::{ColumnSpec, Lang, fs};

pub(crate) struct RowLabels {
    pub size: String,
    pub modified: String,
    pub created: String,
    pub age: String,
    pub age_bucket: i32,
    pub name_base: String,
    pub name_ext: String,
    pub ext_raw: String,
}

pub(crate) fn row_labels(e: &fs::Entry, lang: Lang, now_unix: i64, offset: i64) -> RowLabels {
    let size = if e.is_dir {
        "\u{2014}".to_string()
    } else {
        e.size_bytes
            .map(|b| fs::format_size(b, i18n::size_units(lang)))
            .unwrap_or_else(|| "\u{2014}".to_string())
    };
    let modified = e
        .mtime_unix
        .map(|m| fs::format_mtime(m, offset))
        .unwrap_or_else(|| "\u{2014}".to_string());
    let created = e
        .created_unix
        .map(|value| fs::format_mtime(value, offset))
        .unwrap_or_else(|| "\u{2014}".to_string());
    // "age" column: compact text + warm-to-cold color bucket.
    let (age, age_bucket) = match e.mtime_unix {
        Some(m) => (
            fs::format_age(m, now_unix, i18n::age_units(lang)),
            fs::age_bucket(m, now_unix),
        ),
        None => ("\u{2014}".to_string(), -1),
    };
    // Splits name/extension for coloring (files only: a
    // folder named "x.y" has no "extension" to highlight).
    // Name DISPLAY (stem + colored extension): `split_name` leaves
    // dotfiles whole. TYPING (the "ext" column, icon, sort, filter): `ext_of`
    // treats a dotfile's suffix as an extension (`.gitignore` → gitignore).
    let (name_base, name_ext) = if e.is_dir {
        (e.name.clone(), String::new())
    } else {
        let (stem, ext) = fs::ops::split_name(&e.name);
        if ext.is_empty() {
            (e.name.clone(), String::new())
        } else {
            (stem, format!(".{ext}"))
        }
    };
    let ext_raw = if e.is_dir {
        String::new()
    } else {
        fs::ops::ext_of(&e.name)
    };
    RowLabels {
        size,
        modified,
        created,
        age,
        age_bucket,
        name_base,
        name_ext,
        ext_raw,
    }
}

pub(crate) fn column_info(lang: Lang, c: &ColumnSpec, offset: f32) -> ColumnInfo {
    let label = match c.id.as_str() {
        "name" => i18n::tr(lang, "col_name").into(),
        "path" => i18n::tr(lang, "col_path").into(),
        "size" => i18n::tr(lang, "col_size").into(),
        "modified" => i18n::tr(lang, "col_modified").into(),
        "created" => i18n::tr(lang, "col_created").into(),
        "age" => i18n::tr(lang, "col_age").into(),
        "ext" => i18n::tr(lang, "col_ext").into(),
        "resolution" => i18n::tr(lang, "col_resolution").into(),
        "depth" => i18n::tr(lang, "col_depth").into(),
        other => other.into(),
    };
    ColumnInfo {
        id: c.id.clone().into(),
        label,
        visible: c.visible,
        offset,
    }
}

/// Reorders column `id` based on a **horizontal move** `delta_px`
/// (signed). Computes the new slot from the widths of the
/// visible columns (the `name` anchor stays first). Hidden columns are
/// kept (pushed to the end of the list).
pub(crate) fn reorder_column_by_delta(cols: &mut Vec<ColumnSpec>, id: &str, delta_px: f32) {
    if id == "name" {
        return;
    }
    // Visible columns (id, effective width) in order.
    let vis: Vec<(String, f32)> = cols
        .iter()
        .filter(|c| c.visible)
        .map(|c| {
            let w = if c.width > 0.0 {
                c.width
            } else {
                favnyr_core::columns::default_width(&c.id)
            };
            (c.id.clone(), w)
        })
        .collect();
    let Some(cur) = vis.iter().position(|(i, _)| i == id) else {
        return;
    };
    // Includes the inter-column gap (= `Tokens.col-gap`) to match the
    // offsets/preview on the GUI side.
    const COL_GAP: f32 = 8.0;
    // Current center of the dragged column + movement = target center.
    let left_before: f32 = vis[..cur].iter().map(|(_, w)| w + COL_GAP).sum();
    let new_center = left_before + vis[cur].1 / 2.0 + delta_px;

    // Target "gap" in the STATIC layout (columns in place, like the
    // preview): the 1st gap whose column midpoint is past the target center.
    let mut gap = vis.len();
    let mut x = 0.0_f32;
    for (k, (_, w)) in vis.iter().enumerate() {
        if new_center < x + w / 2.0 {
            gap = k;
            break;
        }
        x += w + COL_GAP;
    }
    let gap = gap.max(1); // ≥ 1 → always after the `name` anchor

    // Removes the dragged column then adjusts the gap, whose index shifts when
    // the source was before the target.
    let mut order: Vec<String> = vis.iter().map(|(i, _)| i.clone()).collect();
    order.remove(cur);
    let t = if gap > cur { gap - 1 } else { gap };
    let t = t.clamp(1, order.len());
    order.insert(t, id.to_string());

    // Rebuilds: visible columns in the new order, then the hidden ones.
    let mut new: Vec<ColumnSpec> = Vec::with_capacity(cols.len());
    for oid in &order {
        if let Some(spec) = cols.iter().find(|c| &c.id == oid) {
            new.push(spec.clone());
        }
    }
    for c in cols.iter().filter(|c| !c.visible) {
        new.push(c.clone());
    }
    *cols = favnyr_core::columns::sanitize(new);
}
