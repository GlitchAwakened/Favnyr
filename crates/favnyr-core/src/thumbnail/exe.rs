//! Bounded extraction of the icon embedded in a Windows executable (PE file).
//!
//! A `.exe` stores its icon in the resource section as an `RT_GROUP_ICON`
//! directory that points at one `RT_ICON` image per size. This walks that
//! structure with small, bounded reads (never loading the whole file), picks
//! the largest image and hands it to the ordinary decoder. A file that is not
//! a well-formed PE, has no icon, or declares anything out of bounds simply
//! yields `None`, which leaves the normal application icon in place.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use super::{Thumbnail, from_encoded};

const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;

const MAX_PE_HEADER_OFFSET: u32 = 1 << 20;
const MAX_SECTIONS: usize = 96;
const MAX_DIR_ENTRIES: usize = 1024;
const MAX_TREE_DEPTH: usize = 4;
const MAX_GROUP_BYTES: u32 = 64 * 1024;
const MAX_GROUP_IMAGES: usize = 256;
const MAX_ICON_BYTES: u32 = 4 * 1024 * 1024;

const PE32_MAGIC: u16 = 0x10b;
const PE32_PLUS_MAGIC: u16 = 0x20b;
const SECTION_HEADER_BYTES: usize = 40;
const RESOURCE_DIRECTORY_INDEX: usize = 2;
const HIGH_BIT: u32 = 0x8000_0000;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Extracts the largest embedded icon of a PE executable (`.exe`, `.scr`, `.cpl`),
/// bounded to `max_px`. `None` for anything that is not a PE file with an icon.
pub fn from_exe(path: &Path, max_px: u32) -> Option<Thumbnail> {
    let mut pe = Pe::open(path)?;
    let (width, height, bit_count, image) = pe.largest_icon()?;
    let encoded = if image.starts_with(PNG_MAGIC) {
        image
    } else {
        wrap_in_ico(width, height, bit_count, &image)?
    };
    from_encoded(&encoded, max_px)
}

/// Wraps a bare DIB icon image (as stored in `RT_ICON`) into a one-image
/// `.ico` file so the standard decoder can read it.
fn wrap_in_ico(width: u8, height: u8, bit_count: u16, image: &[u8]) -> Option<Vec<u8>> {
    let size = u32::try_from(image.len()).ok()?;
    let mut ico = Vec::with_capacity(22 + image.len());
    ico.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
    ico.extend_from_slice(&[width, height, 0, 0]);
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&bit_count.to_le_bytes());
    ico.extend_from_slice(&size.to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes());
    ico.extend_from_slice(image);
    Some(ico)
}

struct Section {
    virtual_address: u32,
    virtual_size: u32,
    raw_size: u32,
    raw_pointer: u32,
}

struct Pe {
    file: File,
    file_len: u64,
    sections: Vec<Section>,
    resource_size: u32,
    resource_offset: u64,
}

impl Pe {
    fn open(path: &Path) -> Option<Self> {
        let mut file = File::open(path).ok()?;
        let file_len = file.metadata().ok()?.len();

        let mut dos = [0u8; 64];
        read_at(&mut file, 0, &mut dos)?;
        if &dos[..2] != b"MZ" {
            return None;
        }
        let pe_offset = u32_at(&dos, 0x3c)?;
        if pe_offset > MAX_PE_HEADER_OFFSET {
            return None;
        }

        let mut coff = [0u8; 24];
        read_at(&mut file, u64::from(pe_offset), &mut coff)?;
        if &coff[..4] != b"PE\0\0" {
            return None;
        }
        let section_count = usize::from(u16_at(&coff, 6)?);
        let optional_size = usize::from(u16_at(&coff, 20)?);
        if section_count == 0 || section_count > MAX_SECTIONS {
            return None;
        }

        let mut optional = vec![0u8; optional_size.min(256)];
        read_at(&mut file, u64::from(pe_offset) + 24, &mut optional)?;
        let directories_start = match u16_at(&optional, 0)? {
            PE32_MAGIC => 96,
            PE32_PLUS_MAGIC => 112,
            _ => return None,
        };
        let directory_count = u32_at(&optional, directories_start - 4)? as usize;
        if directory_count <= RESOURCE_DIRECTORY_INDEX {
            return None;
        }
        let entry = directories_start + RESOURCE_DIRECTORY_INDEX * 8;
        let resource_rva = u32_at(&optional, entry)?;
        let resource_size = u32_at(&optional, entry + 4)?;
        if resource_rva == 0 || resource_size == 0 {
            return None;
        }

        let mut table = vec![0u8; section_count * SECTION_HEADER_BYTES];
        let table_start = u64::from(pe_offset) + 24 + optional_size as u64;
        read_at(&mut file, table_start, &mut table)?;
        let sections = table
            .chunks_exact(SECTION_HEADER_BYTES)
            .map(|raw| {
                Some(Section {
                    virtual_size: u32_at(raw, 8)?,
                    virtual_address: u32_at(raw, 12)?,
                    raw_size: u32_at(raw, 16)?,
                    raw_pointer: u32_at(raw, 20)?,
                })
            })
            .collect::<Option<Vec<_>>>()?;

        let mut pe = Self {
            file,
            file_len,
            sections,
            resource_size,
            resource_offset: 0,
        };
        pe.resource_offset = pe.rva_to_offset(resource_rva)?;
        Some(pe)
    }

    /// Maps a relative virtual address to a file offset, `None` when it falls
    /// outside every section or in the part of a section that has no file data.
    fn rva_to_offset(&self, rva: u32) -> Option<u64> {
        self.sections.iter().find_map(|section| {
            let span = section.virtual_size.max(section.raw_size);
            let delta = rva.checked_sub(section.virtual_address)?;
            (delta < span && delta < section.raw_size)
                .then(|| u64::from(section.raw_pointer) + u64::from(delta))
        })
    }

    /// Entries of the resource directory at `relative` (an offset from the
    /// start of the resource section): `(name or id, offset field)`.
    fn directory(&mut self, relative: u32) -> Option<Vec<(u32, u32)>> {
        let end = relative.checked_add(16)?;
        if end > self.resource_size {
            return None;
        }
        let mut header = [0u8; 16];
        read_at(
            &mut self.file,
            self.resource_offset + u64::from(relative),
            &mut header,
        )?;
        let named = usize::from(u16_at(&header, 12)?);
        let ids = usize::from(u16_at(&header, 14)?);
        let count = named + ids;
        if count > MAX_DIR_ENTRIES || end.checked_add(count as u32 * 8)? > self.resource_size {
            return None;
        }
        let mut raw = vec![0u8; count * 8];
        read_at(
            &mut self.file,
            self.resource_offset + u64::from(end),
            &mut raw,
        )?;
        raw.chunks_exact(8)
            .map(|entry| Some((u32_at(entry, 0)?, u32_at(entry, 4)?)))
            .collect()
    }

    /// Entries of the second level (one per resource name) for a resource type.
    fn entries_of_type(&mut self, type_id: u32) -> Option<Vec<(u32, u32)>> {
        let root = self.directory(0)?;
        let (_, offset) = root
            .into_iter()
            .find(|&(id, offset)| id == type_id && offset & HIGH_BIT != 0)?;
        self.directory(offset & !HIGH_BIT)
    }

    /// Follows `offset` down to the first data entry (any language) and reads
    /// its bytes, refusing anything above `limit`.
    fn read_resource(&mut self, mut offset: u32, limit: u32) -> Option<Vec<u8>> {
        for _ in 0..MAX_TREE_DEPTH {
            if offset & HIGH_BIT == 0 {
                return self.read_data_entry(offset, limit);
            }
            offset = self.directory(offset & !HIGH_BIT)?.first()?.1;
        }
        None
    }

    fn read_data_entry(&mut self, relative: u32, limit: u32) -> Option<Vec<u8>> {
        if relative.checked_add(16)? > self.resource_size {
            return None;
        }
        let mut entry = [0u8; 16];
        read_at(
            &mut self.file,
            self.resource_offset + u64::from(relative),
            &mut entry,
        )?;
        let rva = u32_at(&entry, 0)?;
        let size = u32_at(&entry, 4)?;
        if size == 0 || size > limit {
            return None;
        }
        let start = self.rva_to_offset(rva)?;
        if start.checked_add(u64::from(size))? > self.file_len {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        read_at(&mut self.file, start, &mut data)?;
        Some(data)
    }

    /// The largest image of the first icon group, with the width, height and
    /// bit depth its group directory declares.
    fn largest_icon(&mut self) -> Option<(u8, u8, u16, Vec<u8>)> {
        // Groups are named by id or by text (`MAINICON` in Inno Setup
        // programs); Windows takes the first one in directory order.
        let group_offset = self.entries_of_type(RT_GROUP_ICON)?.first()?.1;
        let group = self.read_resource(group_offset, MAX_GROUP_BYTES)?;
        if u16_at(&group, 2)? != 1 {
            return None;
        }
        let count = usize::from(u16_at(&group, 4)?).min(MAX_GROUP_IMAGES);

        // (pixel area, bit depth) decides; 0 means 256 in the directory.
        let mut best: Option<(u32, u16, u8, u8, u16)> = None;
        for index in 0..count {
            let base = 6 + index * 14;
            let (Some(&width), Some(&height)) = (group.get(base), group.get(base + 1)) else {
                break;
            };
            let bit_count = u16_at(&group, base + 6)?;
            let id = u16_at(&group, base + 12)?;
            let area = dimension(width) * dimension(height);
            if best.is_none_or(|(a, b, ..)| (area, bit_count) > (a, b)) {
                best = Some((area, bit_count, width, height, id));
            }
        }
        let (_, bit_count, width, height, icon_id) = best?;

        let image_offset = self
            .entries_of_type(RT_ICON)?
            .into_iter()
            .find(|&(id, _)| id == u32::from(icon_id))?
            .1;
        let image = self.read_resource(image_offset, MAX_ICON_BYTES)?;
        Some((width, height, bit_count, image))
    }
}

fn dimension(byte: u8) -> u32 {
    if byte == 0 { 256 } else { u32::from(byte) }
}

fn read_at(file: &mut File, offset: u64, buffer: &mut [u8]) -> Option<()> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    file.read_exact(buffer).ok()
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::tempdir;
    use super::*;

    fn png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        image::RgbaImage::from_pixel(width, height, image::Rgba(rgba))
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn directory(entries: &[(u32, u32)]) -> Vec<u8> {
        let mut out = vec![0u8; 12];
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (id, offset) in entries {
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
        }
        out
    }

    fn data_entry(rva: u32, size: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&rva.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&[0u8; 8]);
        out
    }

    /// A minimal PE32+ whose resources hold one icon group and the images
    /// `(declared width, declared height, bit count, bytes)`.
    fn build_exe(images: &[(u8, u8, u16, Vec<u8>)]) -> Vec<u8> {
        const RVA: u32 = 0x1000;
        let n = images.len() as u32;

        // Layout, relative to the resource section: root, RT_ICON directory,
        // one name directory and data entry per image, then RT_GROUP_ICON
        // directory, its name directory and data entry, then the blobs.
        let root_len = 16 + 2 * 8;
        let icon_dir = root_len;
        let icon_dir_len = 16 + n * 8;
        let icon_names = icon_dir + icon_dir_len;
        let icon_name_len = 16 + 8;
        let icon_entries = icon_names + n * icon_name_len;
        let group_dir = icon_entries + n * 16;
        let group_name = group_dir + 24;
        let group_entry = group_name + 24;
        let blobs = group_entry + 16;

        let mut group = vec![0, 0, 1, 0];
        group.extend_from_slice(&(images.len() as u16).to_le_bytes());
        let mut blob_offsets = Vec::new();
        let mut cursor = blobs;
        for (i, (width, height, bits, bytes)) in images.iter().enumerate() {
            blob_offsets.push(cursor);
            cursor += bytes.len() as u32;
            group.extend_from_slice(&[*width, *height, 0, 0, 1, 0]);
            group.extend_from_slice(&bits.to_le_bytes());
            group.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            group.extend_from_slice(&(i as u16 + 1).to_le_bytes());
        }
        let group_blob = cursor;

        let mut rsrc = directory(&[
            (RT_ICON, icon_dir | HIGH_BIT),
            (RT_GROUP_ICON, group_dir | HIGH_BIT),
        ]);
        let names: Vec<(u32, u32)> = (0..n)
            .map(|i| (i + 1, (icon_names + i * icon_name_len) | HIGH_BIT))
            .collect();
        rsrc.extend(directory(&names));
        for i in 0..n {
            rsrc.extend(directory(&[(0x409, icon_entries + i * 16)]));
        }
        for (i, (.., bytes)) in images.iter().enumerate() {
            rsrc.extend(data_entry(RVA + blob_offsets[i], bytes.len() as u32));
        }
        rsrc.extend(directory(&[(1, group_name | HIGH_BIT)]));
        rsrc.extend(directory(&[(0x409, group_entry)]));
        rsrc.extend(data_entry(RVA + group_blob, group.len() as u32));
        for (.., bytes) in images {
            rsrc.extend_from_slice(bytes);
        }
        rsrc.extend(group);

        let mut file = vec![0u8; 0x200];
        file[..2].copy_from_slice(b"MZ");
        file[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        file[0x40..0x44].copy_from_slice(b"PE\0\0");
        file[0x46..0x48].copy_from_slice(&1u16.to_le_bytes());
        file[0x54..0x56].copy_from_slice(&240u16.to_le_bytes());
        let optional = 0x58;
        file[optional..optional + 2].copy_from_slice(&PE32_PLUS_MAGIC.to_le_bytes());
        file[optional + 108..optional + 112].copy_from_slice(&16u32.to_le_bytes());
        file[optional + 128..optional + 132].copy_from_slice(&RVA.to_le_bytes());
        file[optional + 132..optional + 136].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
        let section = optional + 240;
        file[section..section + 6].copy_from_slice(b".rsrc\0");
        file[section + 8..section + 12].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
        file[section + 12..section + 16].copy_from_slice(&RVA.to_le_bytes());
        file[section + 16..section + 20].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
        file[section + 20..section + 24].copy_from_slice(&0x200u32.to_le_bytes());
        file.extend(rsrc);
        file
    }

    fn write(name: &str, bytes: &[u8]) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = tempdir();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    #[test]
    fn extracts_the_largest_png_icon() {
        let exe = build_exe(&[
            (16, 16, 32, png(16, 16, [255, 0, 0, 255])),
            (32, 32, 32, png(32, 32, [0, 255, 0, 255])),
        ]);
        let (dir, path) = write("game.exe", &exe);
        let thumbnail = from_exe(&path, 32).expect("icon");
        assert_eq!((thumbnail.width, thumbnail.height), (32, 32));
        assert_eq!(&thumbnail.rgba[..4], &[0, 255, 0, 255]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn extracts_a_bare_dib_icon() {
        // 2x2, 32-bit: BITMAPINFOHEADER (height doubled), pixels bottom-up
        // as BGRA, then the 1-bit AND mask rows padded to four bytes.
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&2i32.to_le_bytes());
        dib.extend_from_slice(&4i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&[0u8; 24]);
        for _ in 0..4 {
            dib.extend_from_slice(&[0, 0, 255, 255]);
        }
        dib.extend_from_slice(&[0u8; 8]);
        let (dir, path) = write("app.exe", &build_exe(&[(2, 2, 32, dib)]));
        let thumbnail = from_exe(&path, 2).expect("icon");
        assert_eq!((thumbnail.width, thumbnail.height), (2, 2));
        assert_eq!(&thumbnail.rgba[..4], &[255, 0, 0, 255]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_files_that_are_not_usable_executables() {
        let exe = build_exe(&[(16, 16, 32, png(16, 16, [1, 2, 3, 255]))]);
        let dir = tempdir();
        let cases: [(&str, &[u8]); 3] = [
            ("text.exe", b"not an executable at all"),
            ("cut.exe", &exe[..exe.len() - 10]),
            ("head.exe", &exe[..0x200]),
        ];
        for (name, bytes) in cases {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            assert!(from_exe(&path, 64).is_none(), "{name}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
