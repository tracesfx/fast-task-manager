//! Parsing of NTFS Master File Table records. Pure byte parsing with no I/O,
//! so it is unit-tested against hand-built records.
//!
//! Only what a disk-usage scan needs is read: the in-use and directory
//! flags, the base record (for extension records), `$FILE_NAME` (parent and
//! name) and the sizes of `$DATA` streams. For `$MFT` itself the data runs
//! are decoded too, to find where the table lives on disk.

pub const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
pub const ATTR_FILE_NAME: u32 = 0x30;
pub const ATTR_DATA: u32 = 0x80;
const ATTR_END: u32 = 0xFFFF_FFFF;

const RECORD_IN_USE: u16 = 0x01;
const RECORD_IS_DIR: u16 = 0x02;

const FLAG_COMPRESSED: u16 = 0x0001;
const FLAG_SPARSE: u16 = 0x8000;

/// Record number part of a 64-bit file reference.
pub fn ref_record(r: u64) -> u64 {
    r & 0x0000_FFFF_FFFF_FFFF
}

/// Sequence number part of a 64-bit file reference.
pub fn ref_seq(r: u64) -> u16 {
    (r >> 48) as u16
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

/// Applies the update sequence ("fixups") to a record read from disk: the
/// last two bytes of every sector were replaced by a check value when the
/// record was written. Returns false for a torn or corrupt record.
pub fn apply_fixups(rec: &mut [u8], sector_size: usize) -> bool {
    if rec.len() < 48 || &rec[0..4] != b"FILE" || sector_size < 2 {
        return false;
    }
    let (Some(usa_off), Some(usa_count)) = (u16_at(rec, 4), u16_at(rec, 6)) else {
        return false;
    };
    let (usa_off, usa_count) = (usize::from(usa_off), usize::from(usa_count));
    // One check value plus one saved pair per sector.
    if usa_count < 2 || usa_off + usa_count * 2 > rec.len() || (usa_count - 1) * sector_size > rec.len() {
        return false;
    }
    let check = [rec[usa_off], rec[usa_off + 1]];
    for i in 1..usa_count {
        let end = i * sector_size;
        if rec[end - 2..end] != check {
            return false;
        }
        let saved = [rec[usa_off + 2 * i], rec[usa_off + 2 * i + 1]];
        rec[end - 2..end].copy_from_slice(&saved);
    }
    true
}

/// Size information of one `$DATA` attribute instance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DataAttr {
    /// Named stream (alternate data stream) rather than the main one.
    pub named: bool,
    /// Logical size of the stream.
    pub size: u64,
    /// Clusters actually allocated, in bytes (excludes sparse holes and
    /// compression savings).
    pub on_disk: u64,
    /// Whether this instance carries the sizes. A non-resident stream split
    /// over extension records only has them in the instance starting at VCN 0.
    pub has_sizes: bool,
    pub sparse: bool,
}

/// What we keep of a parsed record. Reused between records to avoid
/// allocating; `parse_record` clears it.
#[derive(Debug, Default)]
pub struct Record {
    pub in_use: bool,
    pub is_dir: bool,
    pub seq: u16,
    /// Base record number for an extension record; `None` for a base record.
    pub base: Option<u64>,
    /// The best `$FILE_NAME` in this record: parent reference, namespace rank
    /// (higher is better) and the name in UTF-16.
    pub parent: u64,
    pub name_rank: u8,
    pub name: Vec<u16>,
    pub data: Vec<DataAttr>,
    pub has_attribute_list: bool,
}

/// Win32 and POSIX names are what Explorer shows; a DOS 8.3 name is only
/// used if there is nothing else.
fn namespace_rank(ns: u8) -> u8 {
    match ns {
        1 | 3 => 3, // Win32, Win32 & DOS
        0 => 2,     // POSIX
        2 => 1,     // DOS only
        _ => 0,
    }
}

/// Parses a record that already had its fixups applied. Returns false if it
/// isn't a valid record.
pub fn parse_record(rec: &[u8], out: &mut Record) -> bool {
    out.in_use = false;
    out.is_dir = false;
    out.base = None;
    out.parent = 0;
    out.name_rank = 0;
    out.name.clear();
    out.data.clear();
    out.has_attribute_list = false;

    if rec.len() < 48 || &rec[0..4] != b"FILE" {
        return false;
    }
    let (Some(seq), Some(attrs_off), Some(flags), Some(used), Some(base)) = (
        u16_at(rec, 0x10),
        u16_at(rec, 0x14),
        u16_at(rec, 0x16),
        u32_at(rec, 0x18),
        u64_at(rec, 0x20),
    ) else {
        return false;
    };
    out.seq = seq;
    out.in_use = flags & RECORD_IN_USE != 0;
    out.is_dir = flags & RECORD_IS_DIR != 0;
    let base = ref_record(base);
    out.base = (base != 0).then_some(base);

    let end = (used as usize).min(rec.len());
    let mut off = usize::from(attrs_off);
    while off + 16 <= end {
        let Some(kind) = u32_at(rec, off) else { break };
        if kind == ATTR_END {
            break;
        }
        let Some(len) = u32_at(rec, off + 4) else { break };
        let len = len as usize;
        if len < 16 || off + len > end {
            break;
        }
        let attr = &rec[off..off + len];
        match kind {
            ATTR_FILE_NAME => parse_file_name(attr, out),
            ATTR_DATA => {
                if let Some(d) = parse_data(attr) {
                    out.data.push(d);
                }
            }
            ATTR_ATTRIBUTE_LIST => out.has_attribute_list = true,
            _ => {}
        }
        off += len;
    }
    true
}

fn parse_file_name(attr: &[u8], out: &mut Record) {
    // $FILE_NAME is always resident.
    if attr[8] != 0 {
        return;
    }
    let (Some(vlen), Some(voff)) = (u32_at(attr, 0x10), u16_at(attr, 0x14)) else { return };
    let (vlen, voff) = (vlen as usize, usize::from(voff));
    let Some(value) = attr.get(voff..voff + vlen) else { return };
    if value.len() < 0x42 {
        return;
    }
    let name_len = usize::from(value[0x40]);
    let rank = namespace_rank(value[0x41]);
    // Keep the first name of the best rank (a hard link's other names in
    // other folders are ignored, so the file is counted once).
    if rank <= out.name_rank {
        return;
    }
    let Some(name) = value.get(0x42..0x42 + name_len * 2) else { return };
    let Some(parent) = u64_at(value, 0) else { return };
    out.parent = parent;
    out.name_rank = rank;
    out.name.clear();
    out.name
        .extend(name.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])));
}

fn parse_data(attr: &[u8]) -> Option<DataAttr> {
    let non_resident = attr[8] != 0;
    let named = attr[9] != 0;
    let flags = u16_at(attr, 0x0C)?;
    let sparse = flags & FLAG_SPARSE != 0;
    if !non_resident {
        let size = u64::from(u32_at(attr, 0x10)?);
        return Some(DataAttr { named, size, on_disk: 0, has_sizes: true, sparse });
    }
    let lowest_vcn = u64_at(attr, 0x10)?;
    if lowest_vcn != 0 {
        return Some(DataAttr { named, has_sizes: false, sparse, ..Default::default() });
    }
    let allocated = u64_at(attr, 0x28)?;
    let size = u64_at(attr, 0x30)?;
    // Compressed and sparse streams also store the clusters really in use.
    let on_disk = if flags & (FLAG_COMPRESSED | FLAG_SPARSE) != 0 {
        u64_at(attr, 0x40).unwrap_or(allocated)
    } else {
        allocated
    };
    Some(DataAttr { named, size, on_disk, has_sizes: true, sparse })
}

/// One run of a non-resident attribute: `len` clusters at `lcn`, or a sparse
/// hole when `lcn` is `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub lcn: Option<u64>,
    pub len: u64,
}

/// Finds the unnamed `$DATA` attribute of a record and decodes its runs.
/// Returns (lowest VCN, runs). Used for `$MFT`'s own location.
pub fn data_runs(rec: &[u8]) -> Option<(u64, Vec<Run>)> {
    let attrs_off = usize::from(u16_at(rec, 0x14)?);
    let end = (u32_at(rec, 0x18)? as usize).min(rec.len());
    let mut off = attrs_off;
    while off + 16 <= end {
        let kind = u32_at(rec, off)?;
        if kind == ATTR_END {
            break;
        }
        let len = u32_at(rec, off + 4)? as usize;
        if len < 16 || off + len > end {
            break;
        }
        let attr = &rec[off..off + len];
        if kind == ATTR_DATA && attr[8] != 0 && attr[9] == 0 {
            let lowest_vcn = u64_at(attr, 0x10)?;
            let runs_off = usize::from(u16_at(attr, 0x20)?);
            return Some((lowest_vcn, decode_runs(attr.get(runs_off..)?)?));
        }
        off += len;
    }
    None
}

/// Decodes an NTFS mapping-pairs array.
pub fn decode_runs(mut b: &[u8]) -> Option<Vec<Run>> {
    let mut runs = Vec::new();
    let mut lcn: i64 = 0;
    loop {
        let header = *b.first()?;
        if header == 0 {
            return Some(runs);
        }
        let len_size = usize::from(header & 0x0F);
        let off_size = usize::from(header >> 4);
        if len_size == 0 || len_size > 8 || off_size > 8 || b.len() < 1 + len_size + off_size {
            return None;
        }
        let len = read_le(&b[1..1 + len_size], false) as u64;
        if off_size == 0 {
            runs.push(Run { lcn: None, len });
        } else {
            lcn = lcn.checked_add(read_le(&b[1 + len_size..1 + len_size + off_size], true))?;
            if lcn < 0 {
                return None;
            }
            runs.push(Run { lcn: Some(lcn as u64), len });
        }
        b = &b[1 + len_size + off_size..];
    }
}

fn read_le(bytes: &[u8], signed: bool) -> i64 {
    let mut v: i64 = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        v |= i64::from(byte) << (8 * i);
    }
    if signed && !bytes.is_empty() && bytes.len() < 8 && bytes[bytes.len() - 1] & 0x80 != 0 {
        v -= 1i64 << (8 * bytes.len());
    }
    v
}

/// Record numbers of the extension records holding pieces of `$DATA`,
/// from a resident `$ATTRIBUTE_LIST` (for a heavily fragmented `$MFT`).
pub fn attribute_list_data_records(rec: &[u8], own_record: u64) -> Option<Vec<u64>> {
    let attrs_off = usize::from(u16_at(rec, 0x14)?);
    let end = (u32_at(rec, 0x18)? as usize).min(rec.len());
    let mut off = attrs_off;
    while off + 16 <= end {
        let kind = u32_at(rec, off)?;
        if kind == ATTR_END {
            break;
        }
        let len = u32_at(rec, off + 4)? as usize;
        if len < 16 || off + len > end {
            break;
        }
        let attr = &rec[off..off + len];
        if kind == ATTR_ATTRIBUTE_LIST {
            if attr[8] != 0 {
                return None; // non-resident list: not supported
            }
            let vlen = u32_at(attr, 0x10)? as usize;
            let voff = usize::from(u16_at(attr, 0x14)?);
            let list = attr.get(voff..voff + vlen)?;
            let mut records = Vec::new();
            let mut p = 0;
            while p + 0x1A <= list.len() {
                let kind = u32_at(list, p)?;
                let entry_len = usize::from(u16_at(list, p + 4)?);
                if entry_len == 0 {
                    break;
                }
                let record = ref_record(u64_at(list, p + 0x10)?);
                if kind == ATTR_DATA && record != own_record && !records.contains(&record) {
                    records.push(record);
                }
                p += entry_len;
            }
            return Some(records);
        }
        off += len;
    }
    Some(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECTOR: usize = 512;
    const RECORD: usize = 1024;

    /// Builds a 1 KiB record with the given attributes and applies the
    /// on-disk update sequence, as NTFS would write it.
    fn record(flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; RECORD];
        r[0..4].copy_from_slice(b"FILE");
        r[4..6].copy_from_slice(&0x30u16.to_le_bytes()); // usa offset
        r[6..8].copy_from_slice(&3u16.to_le_bytes()); // 1 + 2 sectors
        r[0x10..0x12].copy_from_slice(&7u16.to_le_bytes()); // seq
        r[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        r[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        r[0x20..0x28].copy_from_slice(&base.to_le_bytes());
        let mut off = 0x38;
        for a in attrs {
            r[off..off + a.len()].copy_from_slice(a);
            off += a.len();
        }
        r[off..off + 4].copy_from_slice(&ATTR_END.to_le_bytes());
        off += 8;
        r[0x18..0x1C].copy_from_slice(&(off as u32).to_le_bytes());
        r[0x1C..0x20].copy_from_slice(&(RECORD as u32).to_le_bytes());
        // Update sequence: save sector tails, stamp the check value.
        let check = [0xAB, 0xCD];
        r[0x30..0x32].copy_from_slice(&check);
        for i in 1..=2 {
            let end = i * SECTOR;
            let saved = [r[end - 2], r[end - 1]];
            r[0x30 + 2 * i..0x32 + 2 * i].copy_from_slice(&saved);
            r[end - 2..end].copy_from_slice(&check);
        }
        r
    }

    fn pad8(mut v: Vec<u8>) -> Vec<u8> {
        while !v.len().is_multiple_of(8) {
            v.push(0);
        }
        let len = v.len() as u32;
        v[4..8].copy_from_slice(&len.to_le_bytes());
        v
    }

    fn resident(kind: u32, name: &[u16], value: &[u8]) -> Vec<u8> {
        let name_off = 0x18usize;
        let value_off = (name_off + name.len() * 2 + 7) & !7;
        let mut a = vec![0u8; value_off];
        a[0..4].copy_from_slice(&kind.to_le_bytes());
        a[9] = name.len() as u8;
        a[0x0A..0x0C].copy_from_slice(&(name_off as u16).to_le_bytes());
        a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[0x14..0x16].copy_from_slice(&(value_off as u16).to_le_bytes());
        for (i, c) in name.iter().enumerate() {
            a[name_off + 2 * i..name_off + 2 * i + 2].copy_from_slice(&c.to_le_bytes());
        }
        a.extend_from_slice(value);
        pad8(a)
    }

    fn file_name(parent: u64, ns: u8, name: &str) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut v = vec![0u8; 0x42];
        v[0..8].copy_from_slice(&parent.to_le_bytes());
        v[0x40] = units.len() as u8;
        v[0x41] = ns;
        for c in units {
            v.extend_from_slice(&c.to_le_bytes());
        }
        resident(ATTR_FILE_NAME, &[], &v)
    }

    #[allow(clippy::too_many_arguments)]
    fn non_resident_data(
        named: bool,
        flags: u16,
        lowest_vcn: u64,
        allocated: u64,
        size: u64,
        compressed: u64,
        runs: &[u8],
    ) -> Vec<u8> {
        let header = if flags != 0 { 0x48 } else { 0x40 };
        let name: &[u16] = if named { &[0x24, 0x4A] } else { &[] }; // "$J"
        let name_off = header;
        let runs_off = (name_off + name.len() * 2 + 7) & !7;
        let mut a = vec![0u8; runs_off];
        a[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
        a[8] = 1;
        a[9] = name.len() as u8;
        a[0x0A..0x0C].copy_from_slice(&(name_off as u16).to_le_bytes());
        a[0x0C..0x0E].copy_from_slice(&flags.to_le_bytes());
        a[0x10..0x18].copy_from_slice(&lowest_vcn.to_le_bytes());
        a[0x20..0x22].copy_from_slice(&(runs_off as u16).to_le_bytes());
        a[0x28..0x30].copy_from_slice(&allocated.to_le_bytes());
        a[0x30..0x38].copy_from_slice(&size.to_le_bytes());
        a[0x38..0x40].copy_from_slice(&size.to_le_bytes());
        if flags != 0 {
            a[0x40..0x48].copy_from_slice(&compressed.to_le_bytes());
        }
        for (i, c) in name.iter().enumerate() {
            a[name_off + 2 * i..name_off + 2 * i + 2].copy_from_slice(&c.to_le_bytes());
        }
        a.extend_from_slice(runs);
        a.push(0);
        pad8(a)
    }

    #[test]
    fn fixups_restore_sector_tails() {
        let mut r = record(RECORD_IN_USE, 0, &[]);
        assert_eq!(&r[SECTOR - 2..SECTOR], &[0xAB, 0xCD]);
        assert!(apply_fixups(&mut r, SECTOR));
        assert_eq!(&r[SECTOR - 2..SECTOR], &[0, 0]);
    }

    #[test]
    fn torn_record_is_rejected() {
        let mut r = record(RECORD_IN_USE, 0, &[]);
        r[2 * SECTOR - 1] = 0x00; // second sector not written
        assert!(!apply_fixups(&mut r, SECTOR));
        let mut junk = vec![0u8; RECORD];
        assert!(!apply_fixups(&mut junk, SECTOR));
    }

    #[test]
    fn parses_names_and_sizes() {
        let parent = (3u64 << 48) | 42;
        let mut r = record(
            RECORD_IN_USE,
            0,
            &[
                file_name(parent, 2, "LONGFI~1.TXT"),
                file_name(parent, 1, "long file name.txt"),
                file_name(99, 1, "hard link.txt"),
                non_resident_data(false, 0, 0, 8192, 5000, 0, &[0x11, 0x02, 0x10]),
            ],
        );
        assert!(apply_fixups(&mut r, SECTOR));
        let mut rec = Record::default();
        assert!(parse_record(&r, &mut rec));
        assert!(rec.in_use && !rec.is_dir);
        assert_eq!(rec.seq, 7);
        assert_eq!(rec.base, None);
        assert_eq!(String::from_utf16_lossy(&rec.name), "long file name.txt");
        assert_eq!(ref_record(rec.parent), 42);
        assert_eq!(ref_seq(rec.parent), 3);
        assert_eq!(
            rec.data,
            [DataAttr { named: false, size: 5000, on_disk: 8192, has_sizes: true, sparse: false }]
        );
    }

    #[test]
    fn resident_data_and_directories() {
        let mut r = record(
            RECORD_IN_USE | RECORD_IS_DIR,
            0,
            &[file_name(5, 3, "Users"), resident(ATTR_DATA, &[], &[1, 2, 3])],
        );
        assert!(apply_fixups(&mut r, SECTOR));
        let mut rec = Record::default();
        assert!(parse_record(&r, &mut rec));
        assert!(rec.is_dir);
        assert_eq!(rec.data[0].size, 3);
        assert_eq!(rec.data[0].on_disk, 0);
    }

    #[test]
    fn sparse_named_stream_reports_real_allocation() {
        let mut r = record(
            RECORD_IN_USE,
            0,
            &[non_resident_data(true, FLAG_SPARSE, 0, 1 << 30, 1 << 30, 65536, &[0x01, 0x10])],
        );
        assert!(apply_fixups(&mut r, SECTOR));
        let mut rec = Record::default();
        parse_record(&r, &mut rec);
        let d = rec.data[0];
        assert!(d.named && d.sparse);
        assert_eq!(d.on_disk, 65536);
    }

    #[test]
    fn extension_record_points_at_base() {
        let mut r = record(
            RECORD_IN_USE,
            (1u64 << 48) | 1234,
            &[non_resident_data(false, 0, 100, 0, 0, 0, &[0x11, 0x02, 0x10])],
        );
        assert!(apply_fixups(&mut r, SECTOR));
        let mut rec = Record::default();
        parse_record(&r, &mut rec);
        assert_eq!(rec.base, Some(1234));
        assert!(!rec.data[0].has_sizes);
    }

    #[test]
    fn decodes_runs() {
        // 0x21: 1-byte length, 2-byte offset.
        // run 1: 0x18 clusters at 0x5634; run 2: 0x10 clusters at -0x10
        // relative; run 3: sparse 4 clusters.
        let bytes = [0x21, 0x18, 0x34, 0x56, 0x11, 0x10, 0xF0, 0x01, 0x04, 0x00];
        let runs = decode_runs(&bytes).unwrap();
        assert_eq!(
            runs,
            [
                Run { lcn: Some(0x5634), len: 0x18 },
                Run { lcn: Some(0x5624), len: 0x10 },
                Run { lcn: None, len: 4 },
            ]
        );
        assert!(decode_runs(&[0x21, 0x18]).is_none());
    }

    #[test]
    fn finds_mft_runs() {
        let mut r = record(
            RECORD_IN_USE,
            0,
            &[
                file_name(5, 3, "$MFT"),
                non_resident_data(false, 0, 0, 0x30 * 4096, 0x30 * 4096, 0, &[0x21, 0x30, 0x00, 0x0C]),
            ],
        );
        assert!(apply_fixups(&mut r, SECTOR));
        let (vcn, runs) = data_runs(&r).unwrap();
        assert_eq!(vcn, 0);
        assert_eq!(runs, [Run { lcn: Some(0x0C00), len: 0x30 }]);
    }

    #[test]
    fn reads_attribute_list() {
        let entry = |kind: u32, record: u64| {
            let mut e = vec![0u8; 0x20];
            e[0..4].copy_from_slice(&kind.to_le_bytes());
            e[4..6].copy_from_slice(&0x20u16.to_le_bytes());
            e[0x10..0x18].copy_from_slice(&record.to_le_bytes());
            e
        };
        let mut list = entry(0x10, 0);
        list.extend(entry(ATTR_DATA, 0));
        list.extend(entry(ATTR_DATA, (2u64 << 48) | 17));
        list.extend(entry(ATTR_DATA, 17));
        let mut r = record(RECORD_IN_USE, 0, &[resident(ATTR_ATTRIBUTE_LIST, &[], &list)]);
        assert!(apply_fixups(&mut r, SECTOR));
        assert_eq!(attribute_list_data_records(&r, 0), Some(vec![17]));
        let mut rec = Record::default();
        parse_record(&r, &mut rec);
        assert!(rec.has_attribute_list);
    }
}
