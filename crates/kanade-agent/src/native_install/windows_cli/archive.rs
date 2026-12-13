//! Inspect the Windows release ZIP without unpacking paths onto the filesystem.

use std::io::{Cursor, Read};

use anyhow::{Context, Result, ensure};
use zip::ZipArchive;

pub(super) use super::super::archive::MAX_ARCHIVE_BYTES;
use super::super::archive::MAX_MEMBER_BYTES;

const MEMBER: &[u8] = b"kanade.exe";
const END_SIGNATURE: &[u8] = b"PK\x05\x06";
const LOCAL_SIGNATURE: &[u8] = b"PK\x03\x04";
const CENTRAL_SIGNATURE: &[u8] = b"PK\x01\x02";
const DESCRIPTOR_SIGNATURE: &[u8] = b"PK\x07\x08";
const END_LEN: usize = 22;
const LOCAL_LEN: usize = 30;
const CENTRAL_LEN: usize = 46;
const HAS_DESCRIPTOR: u16 = 0x0008;
const UTF8_NAME: u16 = 0x0800;
const DEFLATE_LEVEL: u16 = 0x0006;
const STORED: u16 = 0;
const DEFLATE: u16 = 8;

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..][..2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..][..4].try_into().unwrap())
}

/// The release format fits in classic ZIP. Check both headers and account for
/// every byte between them: ZipArchive's index alone does not detect duplicate
/// names or unindexed local records, and different readers use different headers.
fn sole_member(bytes: &[u8]) -> Result<(usize, usize)> {
    let tail_start = bytes.len().saturating_sub(END_LEN + usize::from(u16::MAX));
    let end = (tail_start..bytes.len().saturating_sub(END_LEN - 1))
        .rev()
        .find(|&offset| {
            let tail = &bytes[offset..];
            tail.starts_with(END_SIGNATURE) && END_LEN + usize::from(u16_at(tail, 20)) == tail.len()
        })
        .context("missing ZIP end of central directory")?;
    let footer = &bytes[end..];
    ensure!(
        u32_at(footer, 4) == 0,
        "split ZIP archives are not supported"
    );
    ensure!(
        u16_at(footer, 8) == 1 && u16_at(footer, 10) == 1,
        "ZIP must contain exactly one member"
    );
    let central_start = u32_at(footer, 16) as usize;
    let central = bytes
        .get(central_start..end)
        .filter(|central| {
            central.len() == u32_at(footer, 12) as usize
                && central.len() >= CENTRAL_LEN
                && central.starts_with(CENTRAL_SIGNATURE)
        })
        .context("invalid ZIP central directory")?;
    let name_end = CENTRAL_LEN + usize::from(u16_at(central, 28));
    let extra_end = name_end + usize::from(u16_at(central, 30));
    ensure!(
        extra_end + usize::from(u16_at(central, 32)) == central.len()
            && u16_at(central, 34) == 0
            && u32_at(central, 42) == 0,
        "invalid sole ZIP directory entry"
    );
    ensure!(
        &central[CENTRAL_LEN..name_end] == MEMBER,
        "expected bare kanade.exe ZIP member"
    );
    check_extra(&central[name_end..extra_end])?;

    let attrs = u32_at(central, 38);
    let unix_file_type = (attrs >> 16) & 0o170000;
    // Include DOS volume/directory/device and Windows reparse-point flags.
    ensure!(
        attrs & (0x08 | 0x10 | 0x40 | 0x400) == 0 && matches!(unix_file_type, 0 | 0o100000),
        "ZIP member is not a regular file"
    );
    let flags = u16_at(central, 8);
    let method = u16_at(central, 10);
    let allowed_flags =
        HAS_DESCRIPTOR | UTF8_NAME | if method == DEFLATE { DEFLATE_LEVEL } else { 0 };
    ensure!(
        flags & !allowed_flags == 0 && matches!(method, STORED | DEFLATE),
        "unsupported ZIP compression or flags"
    );

    let local = &bytes[..central_start];
    ensure!(
        local.len() >= LOCAL_LEN && local.starts_with(LOCAL_SIGNATURE),
        "invalid ZIP local header"
    );
    ensure!(
        u16_at(local, 6) == flags && u16_at(local, 8) == method,
        "conflicting ZIP member headers"
    );
    let name_end = LOCAL_LEN + usize::from(u16_at(local, 26));
    let data_start = name_end + usize::from(u16_at(local, 28));
    ensure!(
        local.get(LOCAL_LEN..name_end) == Some(MEMBER),
        "expected bare kanade.exe ZIP local member"
    );
    check_extra(
        local
            .get(name_end..data_start)
            .context("truncated ZIP local header")?,
    )?;

    // Both header records lay out CRC, compressed size and original size in
    // this order. A streaming ZIP may defer these values to the descriptor.
    let values = &central[16..28];
    let size = u32_at(values, 8) as usize;
    ensure!(
        size > 0 && size as u64 <= MAX_MEMBER_BYTES,
        "invalid ZIP member size"
    );
    let packed_len = u32_at(values, 4) as usize;
    let payload = &local[data_start..];
    let (_, descriptor) = payload
        .split_at_checked(packed_len)
        .context("truncated ZIP member")?;
    let local_values = &local[14..26];
    if flags & HAS_DESCRIPTOR == 0 {
        ensure!(
            local_values == values && descriptor.is_empty(),
            "conflicting ZIP member sizes or CRC"
        );
    } else {
        let descriptor = if descriptor.len() == 16 {
            descriptor
                .strip_prefix(DESCRIPTOR_SIGNATURE)
                .context("invalid ZIP data descriptor")?
        } else {
            descriptor
        };
        ensure!(
            descriptor == values && (local_values == values || local_values == [0; 12]),
            "conflicting ZIP data descriptor"
        );
    }
    Ok((central_start, size))
}

fn check_extra(mut extra: &[u8]) -> Result<()> {
    while !extra.is_empty() {
        let (header, rest) = extra
            .split_at_checked(4)
            .context("truncated ZIP extra field")?;
        let (_, remaining) = rest
            .split_at_checked(usize::from(u16_at(header, 2)))
            .context("truncated ZIP extra field value")?;
        // ZIP64 sizes, Unix link/device metadata, and Unicode path overrides.
        // None is needed to describe this one small, ASCII-named regular file.
        ensure!(
            !matches!(u16_at(header, 0), 0x0001 | 0x000d | 0x756e | 0x7075),
            "unsupported ZIP member metadata"
        );
        extra = remaining;
    }
    Ok(())
}

pub(super) fn extract(bytes: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        bytes.len() as u64 <= MAX_ARCHIVE_BYTES,
        "ZIP exceeds its size limit"
    );
    let (central_start, size) = sole_member(bytes)?;
    let mut zip = ZipArchive::new(Cursor::new(bytes)).context("cannot open ZIP")?;
    ensure!(zip.len() == 1, "ZIP must contain exactly one member");
    let member = zip.by_index(0).context("cannot open ZIP member")?;
    ensure!(
        member.central_header_start() == central_start as u64
            && member.header_start() == 0
            && member.name_raw() == MEMBER
            && member.size() == size as u64,
        "conflicting ZIP member metadata"
    );
    // Read one byte past the declared size to detect overexpansion and let
    // ZipFile reach EOF and verify the CRC even if the declaration is exact.
    let mut payload = Vec::new();
    payload.try_reserve_exact(size + 1)?;
    member
        .take(size as u64 + 1)
        .read_to_end(&mut payload)
        .context("cannot decompress or verify ZIP member")?;
    ensure!(payload.len() == size, "ZIP member size mismatch");
    check_pe(&payload)?;
    Ok(payload)
}

const COFF_LEN: usize = 24; // includes the PE signature
const PE32_PLUS_LEN: usize = 112; // before the data directory entries
const SECTION_LEN: usize = 40;
const EXECUTABLE_IMAGE: u16 = 0x0002;
const NON_PROGRAM: u16 = 0x0100 | 0x1000 | 0x2000; // 32-bit, system or DLL
const EXECUTABLE_SECTION: u32 = 0x2000_0000;

/// Verify the image and its section bounds, not the contents of the import
/// tables or the code. The Windows loader and the version probe run separately.
fn check_pe(bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() >= 64 && bytes.starts_with(b"MZ"),
        "missing PE DOS header"
    );
    let pe_start = u32_at(bytes, 0x3c) as usize;
    let pe = bytes
        .get(pe_start..)
        .filter(|pe| pe_start >= 64 && pe.len() >= COFF_LEN && pe.starts_with(b"PE\0\0"))
        .context("invalid PE signature or COFF header")?;
    let characteristics = u16_at(pe, 22);
    let section_count = usize::from(u16_at(pe, 6));
    ensure!(u16_at(pe, 4) == 0x8664, "PE machine is not AMD64");
    ensure!(
        characteristics & (EXECUTABLE_IMAGE | NON_PROGRAM) == EXECUTABLE_IMAGE,
        "PE is not a user-mode executable image"
    );
    ensure!(
        (1..=96).contains(&section_count),
        "invalid PE section count"
    );
    let optional_end = COFF_LEN + usize::from(u16_at(pe, 20));
    let optional = pe
        .get(COFF_LEN..optional_end)
        .filter(|optional| optional.len() >= PE32_PLUS_LEN)
        .context("truncated PE optional header")?;
    ensure!(u16_at(optional, 0) == 0x20b, "image is not PE32+");
    ensure!(
        u16_at(optional, 68) == 3,
        "PE is not a Windows console application"
    );
    let directories = u32_at(optional, 108) as usize;
    ensure!(
        directories <= (optional.len() - PE32_PLUS_LEN) / 8,
        "invalid PE data directory count"
    );
    let section_end = optional_end + section_count * SECTION_LEN;
    let sections = pe
        .get(optional_end..section_end)
        .context("truncated PE section table")?;
    let entry = u32_at(optional, 16);
    let section_alignment = u32_at(optional, 32);
    let file_alignment = u32_at(optional, 36);
    let image_size = u32_at(optional, 56);
    let header_size = u32_at(optional, 60);
    ensure!(
        file_alignment.is_power_of_two()
            && section_alignment.is_power_of_two()
            && section_alignment >= file_alignment
            && (section_alignment >= 4096 || section_alignment == file_alignment)
            && header_size % file_alignment == 0
            && image_size % section_alignment == 0
            && header_size < image_size
            && (header_size as usize) >= pe_start + section_end
            && (header_size as usize) <= bytes.len(),
        "invalid PE image or header size/alignment"
    );
    for (index, directory) in optional[PE32_PLUS_LEN..][..directories * 8]
        .chunks_exact(8)
        .enumerate()
    {
        let start = u32_at(directory, 0);
        let len = u32_at(directory, 4);
        // The certificate directory (index 4) uses a file offset, not an RVA.
        let limit = if index == 4 {
            bytes.len() as u64
        } else {
            u64::from(image_size)
        };
        ensure!(
            (start != 0 || len == 0) && u64::from(start) + u64::from(len) <= limit,
            "PE data directory is out of bounds"
        );
    }

    let mut last_virtual_end = u64::from(header_size);
    let mut last_raw_end = last_virtual_end;
    let mut executable_entry = false;
    for section in sections.chunks_exact(SECTION_LEN) {
        let virtual_len = u32_at(section, 8);
        let rva = u32_at(section, 12);
        let raw_len = u32_at(section, 16);
        let raw = u32_at(section, 20);
        let mapped_len = virtual_len.max(raw_len);
        let virtual_end = u64::from(rva) + u64::from(mapped_len);
        ensure!(
            mapped_len != 0
                && rva % section_alignment == 0
                && u64::from(rva) >= last_virtual_end
                && virtual_end <= u64::from(image_size),
            "invalid PE virtual section range"
        );
        last_virtual_end = virtual_end;
        if raw_len != 0 {
            let raw_end = u64::from(raw) + u64::from(raw_len);
            ensure!(
                raw % file_alignment == 0
                    && raw_len % file_alignment == 0
                    && u64::from(raw) >= last_raw_end
                    && raw_end <= bytes.len() as u64,
                "invalid PE raw section range"
            );
            last_raw_end = raw_end;
        }
        let entry_len = if virtual_len == 0 {
            raw_len
        } else {
            virtual_len.min(raw_len)
        };
        executable_entry |= u32_at(section, 36) & EXECUTABLE_SECTION != 0
            && entry >= rva
            && entry - rva < entry_len;
    }
    ensure!(
        executable_entry,
        "PE entry point is not in executable file-backed code"
    );
    Ok(())
}

#[cfg(test)]
pub(super) mod test_support {
    use std::io::{Cursor, Write};

    use zip::write::SimpleFileOptions;

    pub(super) fn put16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..][..2].copy_from_slice(&value.to_le_bytes());
    }

    pub(in super::super) fn put32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..][..4].copy_from_slice(&value.to_le_bytes());
    }

    // A tiny PE32+ executable; the default code returns zero from the entry.
    pub(in super::super) fn amd64(tail: &[u8]) -> Vec<u8> {
        amd64_code(&[0x31, 0xc0, 0xc3], tail) // xor eax,eax; ret
    }

    pub(in super::super) fn amd64_code(code: &[u8], tail: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0; 1024];
        bytes[..2].copy_from_slice(b"MZ");
        put32(&mut bytes, 0x3c, 0x80);
        bytes[0x80..][..4].copy_from_slice(b"PE\0\0");
        put16(&mut bytes, 0x84, 0x8664);
        put16(&mut bytes, 0x86, 1);
        put16(&mut bytes, 0x94, 240);
        put16(&mut bytes, 0x96, 0x23); // executable, no relocations, large address aware
        let optional = &mut bytes[0x98..];
        put16(optional, 0, 0x20b);
        put32(optional, 4, 512);
        put32(optional, 16, 4096);
        put32(optional, 20, 4096);
        optional[24..32].copy_from_slice(&0x0001_4000_0000u64.to_le_bytes());
        put32(optional, 32, 4096);
        put32(optional, 36, 512);
        put16(optional, 40, 6);
        put16(optional, 48, 6);
        put32(optional, 56, 8192);
        put32(optional, 60, 512);
        put16(optional, 68, 3);
        put32(optional, 72, 1 << 20);
        put32(optional, 80, 4096);
        put32(optional, 88, 1 << 20);
        put32(optional, 96, 4096);
        put32(optional, 108, 16);
        let section = &mut optional[240..];
        section[..5].copy_from_slice(b".text");
        put32(section, 8, code.len() as u32);
        put32(section, 12, 4096);
        put32(section, 16, 512);
        put32(section, 20, 512);
        put32(section, 36, 0x6000_0020); // code, readable, executable
        bytes[512..][..code.len()].copy_from_slice(code);
        bytes.extend_from_slice(tail);
        bytes
    }

    pub(in super::super) fn zip(payload: &[u8]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "kanade.exe",
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
        writer.write_all(payload).unwrap();
        writer.finish().unwrap().into_inner()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use ::zip::write::SimpleFileOptions;

    use super::test_support::{amd64, put16, put32, zip};
    use super::*;

    #[test]
    fn accepts_stored_and_deflated_bare_console_executable() {
        let image = amd64(b"release marker");
        let mut writer = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "kanade.exe",
                SimpleFileOptions::default().compression_method(::zip::CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(&image).unwrap();
        let stored = writer.finish().unwrap().into_inner();
        assert_eq!(extract(&stored).unwrap(), image);
        assert_eq!(extract(&zip(&image)).unwrap(), image);
    }

    #[test]
    fn rejects_paths_links_and_duplicate_records() {
        let image = amd64(b"");
        let valid = zip(&image);
        let end = valid.len() - END_LEN;
        let central = u32_at(&valid[end..], 16) as usize;

        for name in [
            "../kanade.exe",
            "./kanade.exe",
            "kanade.exe/",
            "KANaDE.exe",
            "kanade-x86_64-pc-windows-msvc.exe",
        ] {
            let mut writer = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
            writer
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(&image).unwrap();
            assert!(
                extract(&writer.finish().unwrap().into_inner()).is_err(),
                "{name}"
            );
        }
        for attrs in [0o120777 << 16, 0o060000 << 16, 0x10, 0x400] {
            let mut rejected = valid.clone();
            put32(&mut rejected, central + 38, attrs);
            assert!(extract(&rejected).is_err());
        }

        let mut duplicate = [&valid[..end], &valid[central..end], &valid[end..]].concat();
        let duplicate_end = duplicate.len() - END_LEN;
        put16(&mut duplicate, duplicate_end + 8, 2);
        put16(&mut duplicate, duplicate_end + 10, 2);
        put32(
            &mut duplicate,
            duplicate_end + 12,
            (2 * (end - central)) as u32,
        );
        assert!(extract(&duplicate).is_err());
        put16(&mut duplicate, duplicate_end + 8, 1);
        put16(&mut duplicate, duplicate_end + 10, 1);
        assert!(
            extract(&duplicate).is_err(),
            "the footer undercounts the directory"
        );

        let mut unindexed = [&valid[..central], &valid[..central], &valid[central..]].concat();
        put32(&mut unindexed, end + central + 16, (2 * central) as u32);
        assert!(
            extract(&unindexed).is_err(),
            "an extra local entry is not indexed"
        );

        let mut mismatched = valid;
        mismatched[LOCAL_LEN] = b'x';
        assert!(extract(&mismatched).is_err());
    }

    #[test]
    fn rejects_truncated_corrupt_or_over_limit_zip() {
        let valid = zip(&amd64(b""));
        let end = valid.len() - END_LEN;
        let central = u32_at(&valid[end..], 16) as usize;
        let mut corrupt = valid.clone();
        put32(&mut corrupt, 14, 0);
        put32(&mut corrupt, central + 16, 0);
        assert!(extract(&corrupt).is_err());
        assert!(extract(&valid[..valid.len() - 1]).is_err());
        for size in [128, MAX_MEMBER_BYTES as u32 + 1] {
            let mut false_size = valid.clone();
            put32(&mut false_size, 22, size);
            put32(&mut false_size, central + 24, size);
            assert!(extract(&false_size).is_err());
        }
    }

    #[test]
    fn rejects_non_console_and_malformed_pe() {
        let image = amd64(b"");
        for (offset, value) in [
            (0x84, 0xaa64), // ARM64
            (0x96, 0x2023), // DLL
            (0x98, 0x10b),  // PE32
            (0x98 + 68, 2), // GUI
            (0x94, 108),    // short optional header
            (0x86, 0),      // no sections
        ] {
            let mut rejected = image.clone();
            put16(&mut rejected, offset, value);
            assert!(extract(&zip(&rejected)).is_err());
        }
        for (offset, value) in [
            (0x3c, u32::MAX),        // PE header out of range
            (0x98 + 16, 1),          // entry in headers
            (0x98 + 108, u32::MAX),  // data directories exceed optional header
            (0x98 + 240 + 20, 5120), // raw section out of range
            (0x98 + 240 + 36, 0),    // entry in a non-executable section
        ] {
            let mut rejected = image.clone();
            put32(&mut rejected, offset, value);
            assert!(extract(&zip(&rejected)).is_err());
        }
        assert!(extract(&zip(&image[..1023])).is_err());
    }
}
