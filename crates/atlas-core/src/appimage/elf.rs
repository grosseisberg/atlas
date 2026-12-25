//! Minimal ELF reader for type 2 AppImages.
//!
//! An AppImage is an ELF runtime followed by a SquashFS image. The image starts
//! right after the section header table, and the update information is stored
//! in the `.upd_info` section of the runtime.

use crate::appimage::invalid;
use crate::error::Result;

/// Facts read from the runtime's ELF headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runtime {
    /// Byte offset of the SquashFS image.
    pub payload_offset: u64,
    /// Contents of the `.upd_info` section, if non-empty.
    pub update_info: Option<String>,
}

/// Whether `bytes` start with the ELF magic.
pub fn is_elf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x7fELF")
}

/// Parses the ELF headers at the start of `data` (the first few KiB of the
/// file are enough for the runtime, which keeps its section headers at the end
/// of the runtime part).
pub fn parse(data: &[u8]) -> Result<Runtime> {
    if !is_elf(data) {
        return Err(invalid("not an ELF executable"));
    }
    let r = Reader::new(data)?;
    let table = r.section_table()?;
    let (shoff, shentsize, shnum, shstrndx) =
        (table.offset, table.entsize, table.count, table.strndx);
    let payload_offset = table.end();
    if shoff == 0 || shnum == 0 {
        return Err(invalid("ELF file has no section headers"));
    }

    let section = |index: u16| -> Result<Section> {
        let base = usize::try_from(shoff + u64::from(shentsize) * u64::from(index))
            .map_err(|_| invalid("section header offset too large"))?;
        Ok(if r.is64 {
            Section {
                name: r.u32(base)?,
                offset: r.u64(base + 0x18)?,
                size: r.u64(base + 0x20)?,
            }
        } else {
            Section {
                name: r.u32(base)?,
                offset: u64::from(r.u32(base + 0x10)?),
                size: u64::from(r.u32(base + 0x14)?),
            }
        })
    };

    let strings = section(shstrndx)?;
    let mut update_info = None;
    for index in 0..shnum {
        let header = section(index)?;
        let name = r.c_str(strings.offset + u64::from(header.name))?;
        if name == b".upd_info" {
            let bytes = r.slice(header.offset, header.size)?;
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            let text = String::from_utf8_lossy(&bytes[..end]).trim().to_owned();
            update_info = Some(text).filter(|t| !t.is_empty());
            break;
        }
    }
    Ok(Runtime {
        payload_offset,
        update_info,
    })
}

/// Processor architecture an ELF file is built for, named like
/// `std::env::consts::ARCH`; `None` when unknown or not an ELF file. Needs only
/// the first 20 bytes.
pub fn machine(header: &[u8]) -> Option<&'static str> {
    if !is_elf(header) {
        return None;
    }
    let r = Reader::new(header).ok()?;
    Some(match r.u16(0x12).ok()? {
        0x03 => "x86",
        0x3e => "x86_64",
        0x28 => "arm",
        0xb7 => "aarch64",
        0xf3 => "riscv64",
        0x15 => "powerpc64",
        0x08 => "mips",
        0x16 => "s390x",
        0x102 => "loongarch64",
        _ => return None,
    })
}

/// End of the section header table, i.e. where the SquashFS image starts.
/// Needs only the 64-byte ELF file header.
pub fn payload_offset(header: &[u8]) -> Result<u64> {
    if !is_elf(header) {
        return Err(invalid("not an AppImage (no ELF header)"));
    }
    Ok(Reader::new(header)?.section_table()?.end())
}

struct SectionTable {
    offset: u64,
    entsize: u16,
    count: u16,
    strndx: u16,
}

impl SectionTable {
    fn end(&self) -> u64 {
        self.offset + u64::from(self.entsize) * u64::from(self.count)
    }
}

struct Section {
    name: u32,
    offset: u64,
    size: u64,
}

struct Reader<'a> {
    data: &'a [u8],
    is64: bool,
    le: bool,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Result<Self> {
        let class = *data.get(4).ok_or_else(|| invalid("truncated ELF header"))?;
        let encoding = *data.get(5).ok_or_else(|| invalid("truncated ELF header"))?;
        let is64 = match class {
            1 => false,
            2 => true,
            _ => return Err(invalid("unknown ELF class")),
        };
        let le = match encoding {
            1 => true,
            2 => false,
            _ => return Err(invalid("unknown ELF byte order")),
        };
        Ok(Self { data, is64, le })
    }

    fn section_table(&self) -> Result<SectionTable> {
        Ok(if self.is64 {
            SectionTable {
                offset: self.u64(0x28)?,
                entsize: self.u16(0x3a)?,
                count: self.u16(0x3c)?,
                strndx: self.u16(0x3e)?,
            }
        } else {
            SectionTable {
                offset: u64::from(self.u32(0x20)?),
                entsize: self.u16(0x2e)?,
                count: self.u16(0x30)?,
                strndx: self.u16(0x32)?,
            }
        })
    }

    fn bytes<const N: usize>(&self, at: usize) -> Result<[u8; N]> {
        self.data
            .get(at..at + N)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| invalid("truncated ELF headers"))
    }

    fn u16(&self, at: usize) -> Result<u16> {
        let b = self.bytes(at)?;
        Ok(if self.le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    }

    fn u32(&self, at: usize) -> Result<u32> {
        let b = self.bytes(at)?;
        Ok(if self.le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }

    fn u64(&self, at: usize) -> Result<u64> {
        let b = self.bytes(at)?;
        Ok(if self.le {
            u64::from_le_bytes(b)
        } else {
            u64::from_be_bytes(b)
        })
    }

    fn slice(&self, offset: u64, size: u64) -> Result<&'a [u8]> {
        let start = usize::try_from(offset).map_err(|_| invalid("section offset too large"))?;
        let len = usize::try_from(size).map_err(|_| invalid("section too large"))?;
        self.data
            .get(start..start.saturating_add(len))
            .ok_or_else(|| invalid("section outside of the ELF headers"))
    }

    fn c_str(&self, offset: u64) -> Result<&'a [u8]> {
        let start = usize::try_from(offset).map_err(|_| invalid("string offset too large"))?;
        let rest = self
            .data
            .get(start..)
            .ok_or_else(|| invalid("section name outside of the ELF headers"))?;
        let end = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
        Ok(&rest[..end])
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn reads_machine() {
        let mut header = [0u8; 20];
        header[..4].copy_from_slice(b"\x7fELF");
        header[4] = 2;
        header[5] = 1;
        header[0x12] = 0x3e;
        assert_eq!(machine(&header), Some("x86_64"));
        header[0x12] = 0xb7;
        assert_eq!(machine(&header), Some("aarch64"));
        header[5] = 2;
        header[0x12] = 0;
        header[0x13] = 0x28;
        assert_eq!(machine(&header), Some("arm"));
        header[0x13] = 0x99;
        assert_eq!(machine(&header), None);
        assert_eq!(machine(b"#!/bin/sh"), None);
    }

    /// Builds a little-endian ELF64 file with a `.shstrtab` and an optional
    /// `.upd_info` section, returning the bytes (the payload offset equals the length).
    pub(crate) fn fake_runtime(update_info: Option<&str>) -> Vec<u8> {
        let strtab = b"\0.shstrtab\0.upd_info\0";
        let mut info = vec![0u8; 512];
        if let Some(text) = update_info {
            info[..text.len()].copy_from_slice(text.as_bytes());
        }
        let strtab_off = 64u64;
        let info_off = strtab_off + strtab.len() as u64;
        let shoff = info_off + info.len() as u64;
        let mut out = vec![0u8; 64];
        out[..4].copy_from_slice(b"\x7fELF");
        out[4] = 2; // 64-bit
        out[5] = 1; // little endian
        out[6] = 1;
        out[0x28..0x30].copy_from_slice(&shoff.to_le_bytes());
        out[0x3a..0x3c].copy_from_slice(&64u16.to_le_bytes());
        out[0x3c..0x3e].copy_from_slice(&3u16.to_le_bytes());
        out[0x3e..0x40].copy_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(strtab);
        out.extend_from_slice(&info);
        let header = |name: u32, offset: u64, size: u64| {
            let mut h = vec![0u8; 64];
            h[..4].copy_from_slice(&name.to_le_bytes());
            h[0x18..0x20].copy_from_slice(&offset.to_le_bytes());
            h[0x20..0x28].copy_from_slice(&size.to_le_bytes());
            h
        };
        out.extend(header(0, 0, 0));
        out.extend(header(1, strtab_off, strtab.len() as u64));
        out.extend(header(11, info_off, info.len() as u64));
        out
    }

    #[test]
    fn reads_offset_and_update_info() {
        let bytes = fake_runtime(Some("zsync|https://example.com/app.zsync"));
        let runtime = parse(&bytes).unwrap();
        assert_eq!(runtime.payload_offset, bytes.len() as u64);
        assert_eq!(
            runtime.update_info.as_deref(),
            Some("zsync|https://example.com/app.zsync")
        );
    }

    #[test]
    fn empty_update_info_is_none() {
        let runtime = parse(&fake_runtime(None)).unwrap();
        assert_eq!(runtime.update_info, None);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"<html>").is_err());
        assert!(parse(b"\x7fELF\x02\x01").is_err());
    }
}
