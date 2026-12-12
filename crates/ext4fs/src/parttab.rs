//! Minimal MBR/GPT partition table parser.
//!
//! `ext4-winfsp list` only needs the byte ranges of partitions to probe for an ext4
//! superblock, so this deliberately does not go through the Windows storage
//! ioctls: it reads the same on-disk structures Linux would.

use crate::error::{Error, Result};
use crate::io::Backend;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableKind {
    Mbr,
    Gpt,
    None,
}

#[derive(Debug, Clone)]
pub struct Partition {
    /// 1-based partition number as Windows/Linux would show it.
    pub number: u32,
    pub offset: u64,
    pub size: u64,
    pub kind: TableKind,
    /// GPT partition name, if any.
    pub name: String,
    /// MBR type byte, or the GPT type GUID.
    pub type_id: String,
    pub bootable: bool,
}

/// Parse the partition table at the start of `backend`.
pub fn parse(backend: &mut dyn Backend) -> Result<(TableKind, Vec<Partition>)> {
    let mut mbr = [0u8; 512];
    if backend.read_exact_at(0, &mut mbr).is_err() {
        return Ok((TableKind::None, Vec::new()));
    }
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Ok((TableKind::None, Vec::new()));
    }

    let mut primary = Vec::new();
    for i in 0..4 {
        let e = &mbr[446 + i * 16..446 + (i + 1) * 16];
        let status = e[0];
        let ptype = e[4];
        let lba = u32::from_le_bytes(e[8..12].try_into().unwrap()) as u64;
        let sectors = u32::from_le_bytes(e[12..16].try_into().unwrap()) as u64;
        if ptype == 0 || sectors == 0 {
            continue;
        }
        primary.push(Partition {
            number: (i + 1) as u32,
            offset: lba * 512,
            size: sectors * 512,
            kind: TableKind::Mbr,
            name: String::new(),
            type_id: format!("0x{ptype:02x}"),
            bootable: status == 0x80,
        });
    }

    let gpt_protective = primary.iter().any(|p| p.type_id == "0xee");
    if gpt_protective {
        if let Ok(parts) = parse_gpt(backend) {
            if !parts.is_empty() {
                return Ok((TableKind::Gpt, parts));
            }
        }
    }

    // Follow the extended partition chain for logical volumes.
    if let Some(ext) = primary
        .iter()
        .find(|p| matches!(p.type_id.as_str(), "0x05" | "0x0f" | "0x85"))
    {
        let mut ebr_lba = ext.offset / 512;
        let mut number = 5u32;
        for _ in 0..128 {
            let mut ebr = [0u8; 512];
            if backend.read_exact_at(ebr_lba * 512, &mut ebr).is_err() {
                break;
            }
            if ebr[510] != 0x55 || ebr[511] != 0xAA {
                break;
            }
            let e = &ebr[446..462];
            let ptype = e[4];
            let lba = u32::from_le_bytes(e[8..12].try_into().unwrap()) as u64;
            let sectors = u32::from_le_bytes(e[12..16].try_into().unwrap()) as u64;
            if ptype != 0 && sectors != 0 {
                primary.push(Partition {
                    number,
                    offset: (ebr_lba + lba) * 512,
                    size: sectors * 512,
                    kind: TableKind::Mbr,
                    name: String::new(),
                    type_id: format!("0x{ptype:02x}"),
                    bootable: false,
                });
                number += 1;
            }
            let next = &ebr[462..478];
            let next_lba = u32::from_le_bytes(next[8..12].try_into().unwrap()) as u64;
            if next_lba == 0 {
                break;
            }
            ebr_lba += next_lba;
        }
    }

    if primary.is_empty() {
        Ok((TableKind::None, Vec::new()))
    } else {
        Ok((TableKind::Mbr, primary))
    }
}

fn parse_gpt(backend: &mut dyn Backend) -> Result<Vec<Partition>> {
    let mut hdr = [0u8; 512];
    backend.read_exact_at(512, &mut hdr)?;
    if &hdr[0..8] != b"EFI PART" {
        return Err(Error::Invalid("missing GPT header".into()));
    }
    let entries_lba = u64::from_le_bytes(hdr[72..80].try_into().unwrap());
    let num_entries = u32::from_le_bytes(hdr[80..84].try_into().unwrap());
    let entry_size = u32::from_le_bytes(hdr[84..88].try_into().unwrap()) as usize;
    let num_entries = num_entries.min(256) as usize;
    if !(128..=4096).contains(&entry_size) {
        return Err(Error::Invalid("bad GPT entry size".into()));
    }
    let total = num_entries * entry_size;
    let mut table = vec![0u8; total];
    backend.read_exact_at(entries_lba * 512, &mut table)?;

    let mut parts = Vec::new();
    for i in 0..num_entries {
        let e = &table[i * entry_size..(i + 1) * entry_size];
        let type_guid = &e[0..16];
        if type_guid.iter().all(|&b| b == 0) {
            continue;
        }
        let first_lba = u64::from_le_bytes(e[32..40].try_into().unwrap());
        let last_lba = u64::from_le_bytes(e[40..48].try_into().unwrap());
        let name_utf16: Vec<u16> = e[56..128]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        parts.push(Partition {
            number: (i + 1) as u32,
            offset: first_lba * 512,
            size: (last_lba + 1).saturating_sub(first_lba) * 512,
            kind: TableKind::Gpt,
            name: String::from_utf16_lossy(&name_utf16),
            type_id: format!(
                "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                u32::from_le_bytes(type_guid[0..4].try_into().unwrap()),
                u16::from_le_bytes(type_guid[4..6].try_into().unwrap()),
                u16::from_le_bytes(type_guid[6..8].try_into().unwrap()),
                type_guid[8],
                type_guid[9],
                type_guid[10],
                type_guid[11],
                type_guid[12],
                type_guid[13],
                type_guid[14],
                type_guid[15]
            ),
            bootable: false,
        });
    }
    Ok(parts)
}
