//! Fast scan of a whole NTFS volume by reading its Master File Table
//! directly, the way WizTree does. Needs administrator rights (raw volume
//! access). One thread streams the table off the disk in large sequential
//! reads while the calling thread parses it.

use std::fs::{File, OpenOptions};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
use windows_sys::Win32::System::Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::ntfs::{self, Record, Run};
use super::tree::{DiskTree, ScanInfo, TreeBuilder, NONE};
use super::Progress;

/// Bytes per sequential read. A multiple of every cluster size.
const CHUNK: usize = 4 << 20;
/// Record number of the volume's root directory.
const ROOT_RECORD: usize = 5;

const IN_USE: u8 = 1;
const IS_DIR: u8 = 2;

/// Per-record data collected while reading; 32 bytes, indexed by record number.
#[derive(Clone, Copy, Default)]
struct Rec {
    size: u64,
    alloc: u64,
    parent: u32,
    name_off: u32,
    parent_seq: u16,
    seq: u16,
    name_len: u16,
    name_rank: u8,
    flags: u8,
}

struct Volume {
    file: File,
    sector: usize,
    cluster: u64,
    record_size: usize,
    mft_valid: u64,
    mft_start_lcn: u64,
}

pub fn scan(root: &Path, progress: &Progress) -> Result<DiskTree, String> {
    let started = Instant::now();
    let vol = open_volume(root)?;
    let extents = mft_extents(&vol)?;
    let total = usize::try_from(vol.mft_valid / vol.record_size as u64)
        .map_err(|_| "MFT too large".to_string())?
        .min(NONE as usize - 1);
    progress.total.store(total as u64, Ordering::Relaxed);

    let mut recs = vec![Rec::default(); total];
    let mut pool = String::new();
    read_records(&vol, &extents, total, progress, |number, rec| {
        collect(&mut recs, &mut pool, number, rec);
    })?;
    if progress.cancelled() {
        return Err("Cancelled.".into());
    }

    progress.building.store(true, Ordering::Relaxed);
    let tree = build(&recs, &pool, root, started);
    drop(recs);
    drop(pool);
    tree
}

fn open_volume(root: &Path) -> Result<Volume, String> {
    let s = root.to_string_lossy();
    let letter = s.trim_end_matches('\\');
    if letter.len() != 2 || !letter.ends_with(':') {
        return Err(format!("{s} is not a drive root"));
    }
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(format!(r"\\.\{letter}"))
        .map_err(|e| format!("could not open {letter} for reading: {e}"))?;

    let mut data: NTFS_VOLUME_DATA_BUFFER = unsafe { std::mem::zeroed() };
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as _,
            FSCTL_GET_NTFS_VOLUME_DATA,
            std::ptr::null(),
            0,
            std::ptr::from_mut(&mut data).cast(),
            size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(format!("{letter} is not an NTFS volume"));
    }
    let vol = Volume {
        file,
        sector: data.BytesPerSector as usize,
        cluster: u64::from(data.BytesPerCluster),
        record_size: data.BytesPerFileRecordSegment as usize,
        mft_valid: data.MftValidDataLength as u64,
        mft_start_lcn: data.MftStartLcn as u64,
    };
    if vol.sector < 512
        || vol.record_size < vol.sector
        || !vol.record_size.is_multiple_of(vol.sector)
        || vol.cluster == 0
        || !(CHUNK as u64).is_multiple_of(vol.cluster)
    {
        return Err("unexpected NTFS geometry".into());
    }
    Ok(vol)
}

/// Reads `len` bytes at byte `offset`. Raw volume reads must be whole
/// sectors, so this rounds the read up and trims the result.
fn read_at(vol: &Volume, offset: u64, len: usize) -> Result<Vec<u8>, String> {
    let padded = len.div_ceil(vol.sector) * vol.sector;
    let mut buf = vec![0u8; padded];
    read_exact_at(&vol.file, &mut buf, offset)?;
    buf.truncate(len);
    Ok(buf)
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> Result<(), String> {
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err("unexpected end of volume".into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) => return Err(format!("read failed: {e}")),
        }
    }
    Ok(())
}

/// Where `$MFT` lives on disk, as (LCN, clusters) extents in VCN order.
fn mft_extents(vol: &Volume) -> Result<Vec<(u64, u64)>, String> {
    let mut rec0 = read_at(vol, vol.mft_start_lcn * vol.cluster, vol.record_size)?;
    if !ntfs::apply_fixups(&mut rec0, vol.sector) {
        return Err("$MFT record is unreadable".into());
    }
    let (vcn, runs) = ntfs::data_runs(&rec0).ok_or("$MFT has no data runs")?;
    if vcn != 0 {
        return Err("$MFT data runs are malformed".into());
    }
    let mut pieces = vec![(0u64, runs)];

    // A very fragmented $MFT continues its runs in extension records listed
    // in its attribute list. Those records lie in the part already mapped.
    let mapped = |pieces: &[(u64, Vec<Run>)]| -> u64 {
        pieces.iter().flat_map(|(_, r)| r).map(|r| r.len).sum::<u64>() * vol.cluster
    };
    if mapped(&pieces) < vol.mft_valid {
        let extra = ntfs::attribute_list_data_records(&rec0, 0).ok_or("$MFT attribute list is not supported")?;
        for record in extra {
            let offset = record * vol.record_size as u64;
            let byte = locate(&pieces[0].1, vol.cluster, offset).ok_or("$MFT extension record is unmapped")?;
            let mut rec = read_at(vol, byte, vol.record_size)?;
            if !ntfs::apply_fixups(&mut rec, vol.sector) {
                return Err("$MFT extension record is unreadable".into());
            }
            if let Some(piece) = ntfs::data_runs(&rec) {
                pieces.push(piece);
            }
        }
        pieces.sort_by_key(|(vcn, _)| *vcn);
    }

    let mut extents = Vec::new();
    for (_, runs) in pieces {
        for run in runs {
            let lcn = run.lcn.ok_or("$MFT has a sparse run")?;
            extents.push((lcn, run.len));
        }
    }
    let total: u64 = extents.iter().map(|e| e.1).sum::<u64>() * vol.cluster;
    if total < vol.mft_valid {
        return Err("$MFT is only partly mapped".into());
    }
    Ok(extents)
}

/// Translates a byte offset within the stream described by `runs` (starting
/// at VCN 0) to a byte offset on the volume.
fn locate(runs: &[Run], cluster: u64, offset: u64) -> Option<u64> {
    let mut vcn_start = 0u64;
    let vcn = offset / cluster;
    for run in runs {
        if vcn < vcn_start + run.len {
            return Some(run.lcn? * cluster + (vcn - vcn_start) * cluster + offset % cluster);
        }
        vcn_start += run.len;
    }
    None
}

/// Streams the MFT off disk on a reader thread and calls `each` with every
/// record (fixups applied) in record-number order.
fn read_records(
    vol: &Volume,
    extents: &[(u64, u64)],
    total: usize,
    progress: &Progress,
    mut each: impl FnMut(usize, &[u8]),
) -> Result<(), String> {
    let wanted = total as u64 * vol.record_size as u64;
    let (full_tx, full_rx) = mpsc::sync_channel::<Result<Vec<u8>, String>>(3);
    let (free_tx, free_rx) = mpsc::channel::<Vec<u8>>();

    thread::scope(|s| {
        s.spawn(move || {
            let mut remaining = wanted;
            'extents: for &(lcn, clusters) in extents {
                let mut offset = lcn * vol.cluster;
                let mut left = clusters * vol.cluster;
                while left > 0 && remaining > 0 {
                    if progress.cancelled() {
                        break 'extents;
                    }
                    let len = (CHUNK as u64).min(left).min(remaining.next_multiple_of(vol.sector as u64));
                    let mut buf = free_rx.try_recv().unwrap_or_default();
                    buf.resize(len as usize, 0);
                    if let Err(e) = read_exact_at(&vol.file, &mut buf, offset) {
                        let _ = full_tx.send(Err(e));
                        return;
                    }
                    buf.truncate(len.min(remaining) as usize);
                    remaining -= buf.len() as u64;
                    offset += len;
                    left -= len;
                    if full_tx.send(Ok(buf)).is_err() {
                        return;
                    }
                }
                if remaining == 0 {
                    break;
                }
            }
        });

        // Records can straddle extents when clusters are smaller than
        // records; `carry` holds the partial record between chunks.
        let mut carry: Vec<u8> = Vec::with_capacity(vol.record_size);
        let mut number = 0usize;
        let mut process = |rec: &mut [u8], number: usize| {
            if ntfs::apply_fixups(rec, vol.sector) {
                each(number, rec);
            }
        };
        for chunk in full_rx {
            let mut chunk = chunk?;
            let mut data = &mut chunk[..];
            if !carry.is_empty() {
                let need = vol.record_size - carry.len();
                let take = need.min(data.len());
                carry.extend_from_slice(&data[..take]);
                data = &mut data[take..];
                if carry.len() == vol.record_size {
                    process(&mut carry, number);
                    number += 1;
                    carry.clear();
                }
            }
            let whole = data.len() / vol.record_size * vol.record_size;
            for rec in data[..whole].chunks_exact_mut(vol.record_size) {
                process(rec, number);
                number += 1;
            }
            carry.extend_from_slice(&data[whole..]);
            progress.done.store(number as u64, Ordering::Relaxed);
            let _ = free_tx.send(chunk);
        }
        Ok(())
    })
}

fn collect(recs: &mut [Rec], pool: &mut String, number: usize, bytes: &[u8]) {
    thread_local! {
        static RECORD: std::cell::RefCell<Record> = std::cell::RefCell::new(Record::default());
    }
    RECORD.with_borrow_mut(|r| {
        if !ntfs::parse_record(bytes, r) || !r.in_use {
            return;
        }
        // Extension records add their attributes to the base record.
        let owner = r.base.map_or(number, |b| b as usize);
        let Some(e) = recs.get_mut(owner) else { return };
        if r.base.is_none() {
            e.flags |= IN_USE | if r.is_dir { IS_DIR } else { 0 };
            e.seq = r.seq;
        }
        if r.name_rank > e.name_rank {
            let start = pool.len();
            pool.extend(char::decode_utf16(r.name.iter().copied()).map(|c| c.unwrap_or('\u{FFFD}')));
            e.name_off = start as u32;
            e.name_len = (pool.len() - start).min(usize::from(u16::MAX)) as u16;
            e.name_rank = r.name_rank;
            e.parent = ntfs::ref_record(r.parent).min(u64::from(NONE)) as u32;
            e.parent_seq = ntfs::ref_seq(r.parent);
        }
        for d in &r.data {
            if !d.has_sizes {
                continue;
            }
            // Sparse alternate streams (e.g. $UsnJrnl:$J, $BadClus:$Bad)
            // have huge logical sizes; count what they really occupy.
            e.size += if d.named && d.sparse { d.on_disk } else { d.size };
            e.alloc += d.on_disk;
        }
    });
}

fn build(recs: &[Rec], pool: &str, root: &Path, started: Instant) -> Result<DiskTree, String> {
    let live = |r: &Rec| r.flags & IN_USE != 0 && r.name_rank > 0;
    if recs.len() <= ROOT_RECORD || !live(&recs[ROOT_RECORD]) {
        return Err("the root directory record is missing".into());
    }
    let count = recs.iter().filter(|r| live(r)).count();
    let root_name = root.to_string_lossy();
    let mut b = TreeBuilder::with_capacity(&root_name, count, pool.len());
    let mut map = vec![NONE; recs.len()];
    map[ROOT_RECORD] = 0;
    for (i, r) in recs.iter().enumerate() {
        if i == ROOT_RECORD || !live(r) {
            continue;
        }
        let name = pool.get(r.name_off as usize..r.name_off as usize + usize::from(r.name_len)).unwrap_or("?");
        map[i] = b.add(NONE, name, r.flags & IS_DIR != 0, r.size, r.alloc);
    }
    for (i, r) in recs.iter().enumerate() {
        if map[i] == NONE || i == ROOT_RECORD {
            continue;
        }
        let p = r.parent as usize;
        // The parent must still be the same directory: a reused record has a
        // different sequence number.
        let parent = recs
            .get(p)
            .filter(|pr| pr.flags & IS_DIR != 0 && (r.parent_seq == 0 || pr.seq == r.parent_seq))
            .map_or(NONE, |_| map[p]);
        b.set_parent(map[i], parent);
    }
    drop(map);
    let info = ScanInfo {
        method: "NTFS MFT",
        elapsed: started.elapsed(),
        errors: 0,
    };
    Ok(b.finish(root.to_path_buf(), info))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locate_maps_offsets_through_runs() {
        let runs = [Run { lcn: Some(100), len: 2 }, Run { lcn: Some(10), len: 3 }];
        assert_eq!(locate(&runs, 4096, 0), Some(100 * 4096));
        assert_eq!(locate(&runs, 4096, 4096 + 5), Some(101 * 4096 + 5));
        assert_eq!(locate(&runs, 4096, 2 * 4096), Some(10 * 4096));
        assert_eq!(locate(&runs, 4096, 5 * 4096), None);
    }
}
