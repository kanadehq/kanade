//! Structural counterpart of `scripts/ci/verify-linux-cpu.py::verify_elf`.
//! This proves neither the libc used to link the file nor its CPU instruction floor.

use kanade_shared::artifact::TargetArch;

pub(super) fn check_static_executable(data: &[u8], arch: TargetArch) -> Result<(), &'static str> {
    let header = data.get(..64).ok_or("truncated ELF header")?;
    let machine = match arch {
        TargetArch::X86_64 => 62,
        TargetArch::Aarch64 => 183,
    };
    if &header[..7] != b"\x7fELF\x02\x01\x01"
        || !matches!(u16_at(header, 16), 2 | 3)
        || u16_at(header, 18) != machine
        || u32_at(header, 20) != 1
        || u32_at(header, 48) != 0
        || u16_at(header, 52) != 64
    {
        return Err("expected an ELF64 little-endian executable for the selected architecture");
    }
    let count = u16_at(header, 56);
    let offset = u64_at(header, 32);
    if offset < 64 || u16_at(header, 54) != 56 || matches!(count, 0 | 0xffff) {
        return Err("invalid ELF program header table");
    }
    let programs = region(data, offset, u64::from(count) * 56)?;

    let offset = u64_at(header, 40);
    let count = u16_at(header, 60);
    let strings = u16_at(header, 62);
    if offset != 0 {
        if offset < 64
            || u16_at(header, 58) != 64
            || count == 0
            || count >= 0xff00
            || strings >= count
        {
            return Err("invalid ELF section header table");
        }
        for section in region(data, offset, u64::from(count) * 64)?.chunks_exact(64) {
            if !matches!(u32_at(section, 4), 0 | 8) {
                region(data, u64_at(section, 24), u64_at(section, 32))?;
            }
        }
    } else if count != 0 || strings != 0 {
        return Err("ELF section counts without a section header table");
    }

    let entry = u64_at(header, 24);
    if entry == 0 {
        return Err("ELF has no entry point");
    }
    let mut executable_entry = false;
    let mut dynamic = false;
    for ph in programs.chunks_exact(56) {
        let offset = u64_at(ph, 8);
        let addr = u64_at(ph, 16);
        let size = u64_at(ph, 32);
        let segment = region(data, offset, size)?;
        match u32_at(ph, 0) {
            1 => {
                let mem_size = u64_at(ph, 40);
                let align = u64_at(ph, 48);
                if size > mem_size || addr.checked_add(mem_size).is_none() {
                    return Err("invalid ELF load segment size or address");
                }
                if align > 1 && (!align.is_power_of_two() || offset % align != addr % align) {
                    return Err("invalid ELF load segment alignment");
                }
                executable_entry |= u32_at(ph, 4) & 1 != 0
                    && entry.checked_sub(addr).is_some_and(|delta| delta < size);
            }
            2 => {
                if dynamic {
                    return Err("multiple ELF dynamic tables");
                }
                dynamic = true;
                check_dynamic(segment)?;
            }
            3 => return Err("ELF requests an external interpreter"),
            _ => {}
        }
    }
    if !executable_entry {
        return Err("ELF entry is outside executable file-backed load segments");
    }
    Ok(())
}

fn check_dynamic(segment: &[u8]) -> Result<(), &'static str> {
    if segment.len() % 16 != 0 {
        return Err("invalid ELF dynamic table size");
    }
    for item in segment.chunks_exact(16) {
        match u64_at(item, 0) {
            0 => return Ok(()),
            14 => return Err("ELF declares a shared library SONAME"),
            // NEEDED, AUXILIARY, FILTER, AUDIT and DEPAUDIT can name external objects.
            1 | 0x7fff_fffd | 0x7fff_ffff | 0x6fff_fefc | 0x6fff_fefb => {
                return Err("ELF requests an external shared object");
            }
            _ => {}
        }
    }
    Err("unterminated ELF dynamic table")
}

fn region(data: &[u8], offset: u64, len: u64) -> Result<&[u8], &'static str> {
    let end = offset.checked_add(len).filter(|&n| n <= data.len() as u64);
    end.map(|n| &data[offset as usize..n as usize])
        .ok_or("ELF range extends beyond the executable")
}

fn u16_at(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}
