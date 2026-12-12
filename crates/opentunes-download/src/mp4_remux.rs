//! Pure-Rust streaming MP4/fMP4 -> flat non-fragmented `.m4a` remuxer.
//!
//! Converts segmented/fragmented DASH MP4 (`ftypdash` with `moof` + `mdat` fragments)
//! into a standard contiguous ISOBMFF `M4A ` container (`ftyp` + flat `moov` w/
//! `stts`/`stsc`/`stsz`/`stco` + single `mdat`) without buffering full audio files in RAM.

use opentunes_model::{AppError, AppResult};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const COPY_BUF_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy)]
struct TopBox {
    fourcc: [u8; 4],
    start: u64,
    data_start: u64,
    end: u64,
}

#[derive(Debug, Default, Clone, Copy)]
struct TrexDefaults {
    track_id: u32,
    sample_desc_index: u32,
    sample_duration: u32,
    sample_size: u32,
}

fn read_u32_be(buf: &[u8], off: usize) -> Option<u32> {
    buf.get(off..off + 4)
        .and_then(|s| s.try_into().ok())
        .map(u32::from_be_bytes)
}

fn read_i32_be(buf: &[u8], off: usize) -> Option<i32> {
    buf.get(off..off + 4)
        .and_then(|s| s.try_into().ok())
        .map(i32::from_be_bytes)
}

fn read_u64_be(buf: &[u8], off: usize) -> Option<u64> {
    buf.get(off..off + 8)
        .and_then(|s| s.try_into().ok())
        .map(u64::from_be_bytes)
}

fn wrap_box(fourcc: [u8; 4], payload: &[u8]) -> AppResult<Vec<u8>> {
    let total = 8u64
        .checked_add(payload.len() as u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| AppError::AudioDecode("MP4 atom exceeds 4 GiB limit".into()))?;
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&fourcc);
    out.extend_from_slice(payload);
    Ok(out)
}

fn wrap_children(fourcc: [u8; 4], children: &[Vec<u8>]) -> AppResult<Vec<u8>> {
    let payload_len: usize = children.iter().map(Vec::len).sum();
    let total = 8u64
        .checked_add(payload_len as u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| AppError::AudioDecode("MP4 container exceeds 4 GiB limit".into()))?;
    let mut out = Vec::with_capacity(8 + payload_len);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&fourcc);
    for child in children {
        out.extend_from_slice(child);
    }
    Ok(out)
}

struct ChildBoxIter<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ChildBoxIter<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
}

impl<'a> Iterator for ChildBoxIter<'a> {
    type Item = ([u8; 4], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos + 8 > self.buf.len() {
            return None;
        }
        let raw_size = read_u32_be(self.buf, self.pos)?;
        let fourcc: [u8; 4] = self.buf[self.pos + 4..self.pos + 8].try_into().ok()?;
        let (hdr_len, box_size) = if raw_size == 1 {
            if self.pos + 16 > self.buf.len() {
                return None;
            }
            let ext = read_u64_be(self.buf, self.pos + 8)? as usize;
            (16, ext)
        } else if raw_size == 0 {
            (8, self.buf.len() - self.pos)
        } else {
            (8, raw_size as usize)
        };
        if box_size < hdr_len || self.pos + box_size > self.buf.len() {
            return None;
        }
        let data = &self.buf[self.pos + hdr_len..self.pos + box_size];
        self.pos += box_size;
        Some((fourcc, data))
    }
}

fn scan_top_level_boxes(file: &mut File, file_len: u64) -> AppResult<Vec<TopBox>> {
    let mut out = Vec::new();
    let mut pos = 0u64;
    let mut hdr = [0u8; 16];

    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut hdr[..8])?;
        let raw_size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let fourcc: [u8; 4] = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (hdr_len, box_size) = if raw_size == 1 {
            if pos + 16 > file_len {
                break;
            }
            file.read_exact(&mut hdr[8..16])?;
            (16u64, u64::from_be_bytes(hdr[8..16].try_into().unwrap()))
        } else if raw_size == 0 {
            (8u64, file_len - pos)
        } else {
            (8u64, u64::from(raw_size))
        };
        if box_size < hdr_len || pos + box_size > file_len {
            break;
        }
        out.push(TopBox {
            fourcc,
            start: pos,
            data_start: pos + hdr_len,
            end: pos + box_size,
        });
        pos += box_size;
    }

    Ok(out)
}

fn read_box_bytes(file: &mut File, b: TopBox) -> AppResult<Vec<u8>> {
    let len = (b.end - b.data_start) as usize;
    if len > 32 * 1024 * 1024 {
        return Err(AppError::AudioDecode(format!(
            "MP4 metadata box {:?} exceeds 32 MiB",
            std::str::from_utf8(&b.fourcc).unwrap_or("????")
        )));
    }
    let mut buf = vec![0u8; len];
    file.seek(SeekFrom::Start(b.data_start))?;
    file.read_exact(&mut buf)?;
    Ok(buf)
}

fn find_child<'a>(payload: &'a [u8], target: [u8; 4]) -> Option<&'a [u8]> {
    ChildBoxIter::new(payload).find_map(|(cc, data)| (cc == target).then_some(data))
}

fn patch_mvhd_duration(payload: &mut [u8], new_dur: u64) -> Option<u32> {
    let ver = *payload.first()?;
    if ver == 0 && payload.len() >= 20 {
        let ts = read_u32_be(payload, 12)?;
        if new_dur > 0 {
            payload[16..20].copy_from_slice(&(new_dur.min(u32::MAX as u64) as u32).to_be_bytes());
        }
        Some(ts)
    } else if ver == 1 && payload.len() >= 32 {
        let ts = read_u32_be(payload, 20)?;
        if new_dur > 0 {
            payload[24..32].copy_from_slice(&new_dur.to_be_bytes());
        }
        Some(ts)
    } else {
        None
    }
}

fn patch_mdhd_duration(payload: &mut [u8], new_dur: u64) -> Option<u32> {
    let ver = *payload.first()?;
    if ver == 0 && payload.len() >= 20 {
        let ts = read_u32_be(payload, 12)?;
        if new_dur > 0 {
            payload[16..20].copy_from_slice(&(new_dur.min(u32::MAX as u64) as u32).to_be_bytes());
        }
        Some(ts)
    } else if ver == 1 && payload.len() >= 32 {
        let ts = read_u32_be(payload, 20)?;
        if new_dur > 0 {
            payload[24..32].copy_from_slice(&new_dur.to_be_bytes());
        }
        Some(ts)
    } else {
        None
    }
}

fn read_tkhd_track_id(payload: &[u8]) -> Option<u32> {
    let ver = *payload.first()?;
    if ver == 0 && payload.len() >= 24 {
        read_u32_be(payload, 12)
    } else if ver == 1 && payload.len() >= 36 {
        read_u32_be(payload, 20)
    } else {
        None
    }
}

fn patch_tkhd_duration(payload: &mut [u8], new_dur: u64) {
    let Some(&ver) = payload.first() else { return };
    if ver == 0 && payload.len() >= 24 {
        if new_dur > 0 {
            payload[20..24].copy_from_slice(&(new_dur.min(u32::MAX as u64) as u32).to_be_bytes());
        }
    } else if ver == 1 && payload.len() >= 36 && new_dur > 0 {
        payload[28..36].copy_from_slice(&new_dur.to_be_bytes());
    }
}

fn parse_trex_list(mvex: &[u8]) -> Vec<TrexDefaults> {
    let mut out = Vec::new();
    for (cc, data) in ChildBoxIter::new(mvex) {
        if cc == *b"trex" && data.len() >= 24 {
            out.push(TrexDefaults {
                track_id: read_u32_be(data, 4).unwrap_or(1),
                sample_desc_index: read_u32_be(data, 8).unwrap_or(1).max(1),
                sample_duration: read_u32_be(data, 12).unwrap_or(1024),
                sample_size: read_u32_be(data, 16).unwrap_or(0),
            });
        }
    }
    out
}

fn stsz_has_samples(stsz: &[u8]) -> bool {
    let Some(sample_count) = read_u32_be(stsz, 8) else {
        return false;
    };
    sample_count > 0
}

fn build_stts(durations: &[u32]) -> AppResult<Vec<u8>> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in durations {
        if let Some(last) = runs.last_mut() {
            if last.1 == d {
                last.0 += 1;
                continue;
            }
        }
        runs.push((1, d));
    }
    let mut payload = Vec::with_capacity(8 + runs.len() * 8);
    payload.extend_from_slice(&0u32.to_be_bytes()); // version + flags
    payload.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (cnt, dur) in runs {
        payload.extend_from_slice(&cnt.to_be_bytes());
        payload.extend_from_slice(&dur.to_be_bytes());
    }
    wrap_box(*b"stts", &payload)
}

fn build_stsc(sample_count: u32, sdi: u32) -> AppResult<Vec<u8>> {
    let mut payload = Vec::with_capacity(20);
    payload.extend_from_slice(&0u32.to_be_bytes()); // version + flags
    if sample_count == 0 {
        payload.extend_from_slice(&0u32.to_be_bytes());
    } else {
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.extend_from_slice(&1u32.to_be_bytes()); // first_chunk
        payload.extend_from_slice(&sample_count.to_be_bytes()); // samples_per_chunk
        payload.extend_from_slice(&sdi.max(1).to_be_bytes()); // sample_description_index
    }
    wrap_box(*b"stsc", &payload)
}

fn build_stsz(sizes: &[u32]) -> AppResult<Vec<u8>> {
    let mut payload = Vec::with_capacity(12 + sizes.len() * 4);
    payload.extend_from_slice(&0u32.to_be_bytes()); // version + flags
    payload.extend_from_slice(&0u32.to_be_bytes()); // sample_size = 0 -> per-entry table
    payload.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
    for &sz in sizes {
        payload.extend_from_slice(&sz.to_be_bytes());
    }
    wrap_box(*b"stsz", &payload)
}

fn build_stco_or_co64(offset: u64) -> AppResult<Vec<u8>> {
    if let Ok(off32) = u32::try_from(offset) {
        let mut payload = Vec::with_capacity(12);
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.extend_from_slice(&off32.to_be_bytes());
        wrap_box(*b"stco", &payload)
    } else {
        let mut payload = Vec::with_capacity(16);
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.extend_from_slice(&offset.to_be_bytes());
        wrap_box(*b"co64", &payload)
    }
}

fn build_ftyp_m4a() -> AppResult<Vec<u8>> {
    let mut payload = Vec::with_capacity(20);
    payload.extend_from_slice(b"M4A ");
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(b"M4A ");
    payload.extend_from_slice(b"mp42");
    payload.extend_from_slice(b"isom");
    wrap_box(*b"ftyp", &payload)
}

fn push_copy_span(spans: &mut Vec<(u64, u64)>, offset: u64, len: u64) {
    if len == 0 {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if last.0.saturating_add(last.1) == offset {
            last.1 = last.1.saturating_add(len);
            return;
        }
    }
    spans.push((offset, len));
}

/// Remuxes fragmented fMP4/DASH (`ftypdash`, `moof`/`mdat`) streams into a clean,
/// non-fragmented `M4A ` container so `lofty` tagging and all players succeed consistently.
pub fn remux_fmp4_to_flat_m4a(src: &Path, dest: &Path) -> AppResult<()> {
    let mut in_file = File::open(src)?;
    let file_len = in_file.metadata()?.len();
    let top_boxes = scan_top_level_boxes(&mut in_file, file_len)?;

    let Some(ftyp_box) = top_boxes.iter().find(|b| b.fourcc == *b"ftyp") else {
        return Err(AppError::AudioDecode(format!(
            "source file is not an MP4/M4A container: {}",
            src.display()
        )));
    };
    let _ = ftyp_box;

    let moov_box = top_boxes
        .iter()
        .copied()
        .find(|b| b.fourcc == *b"moov")
        .ok_or_else(|| AppError::AudioDecode("MP4 stream is missing `moov` atom".into()))?;
    let moov_raw = read_box_bytes(&mut in_file, moov_box)?;

    let has_moof = top_boxes.iter().any(|b| b.fourcc == *b"moof");

    let mut mvhd_payload: Option<Vec<u8>> = None;
    let mut mvex_defaults: Vec<TrexDefaults> = Vec::new();
    let mut chosen_audio: Option<(u32, Vec<u8>, Option<Vec<u8>>, Vec<u8>)> = None;
    let mut already_flat = false;

    for (cc, data) in ChildBoxIter::new(&moov_raw) {
        if cc == *b"mvhd" {
            mvhd_payload = Some(data.to_vec());
        } else if cc == *b"mvex" {
            mvex_defaults = parse_trex_list(data);
        } else if cc == *b"trak" && chosen_audio.is_none() {
            let Some(tkhd) = find_child(data, *b"tkhd") else {
                continue;
            };
            let Some(mdia) = find_child(data, *b"mdia") else {
                continue;
            };
            let is_soun = find_child(mdia, *b"hdlr")
                .is_some_and(|h| h.get(8..12) == Some(b"soun"));
            if !is_soun {
                continue;
            }
            if !has_moof {
                if let Some(minf) = find_child(mdia, *b"minf") {
                    if let Some(stbl) = find_child(minf, *b"stbl") {
                        if find_child(stbl, *b"stsz").is_some_and(stsz_has_samples)
                            && (find_child(stbl, *b"stco").is_some()
                                || find_child(stbl, *b"co64").is_some())
                        {
                            already_flat = true;
                        }
                    }
                }
            }
            let tid = read_tkhd_track_id(tkhd).unwrap_or(1);
            let edts = find_child(data, *b"edts").map(|e| e.to_vec());
            chosen_audio = Some((tid, tkhd.to_vec(), edts, mdia.to_vec()));
        }
    }

    if already_flat && !has_moof {
        if src != dest {
            std::fs::copy(src, dest)?;
        }
        return Ok(());
    }

    let (track_id, mut tkhd_payload, edts_payload, mdia_raw) = chosen_audio.ok_or_else(|| {
        AppError::AudioDecode("MP4 `moov` does not contain an audio (`soun`) track".into())
    })?;
    let mut mvhd_payload =
        mvhd_payload.ok_or_else(|| AppError::AudioDecode("MP4 missing `mvhd` atom".into()))?;

    let trex = mvex_defaults
        .iter()
        .copied()
        .find(|t| t.track_id == track_id)
        .or_else(|| mvex_defaults.first().copied())
        .unwrap_or(TrexDefaults {
            track_id,
            sample_desc_index: 1,
            sample_duration: 1024,
            sample_size: 0,
        });

    let mut mdhd_payload: Option<Vec<u8>> = None;
    let mut hdlr_payload: Option<Vec<u8>> = None;
    let mut minf_other: Vec<Vec<u8>> = Vec::new();
    let mut stsd_box: Option<Vec<u8>> = None;

    for (cc, data) in ChildBoxIter::new(&mdia_raw) {
        if cc == *b"mdhd" {
            mdhd_payload = Some(data.to_vec());
        } else if cc == *b"hdlr" {
            hdlr_payload = Some(data.to_vec());
        } else if cc == *b"minf" {
            for (mcc, mdata) in ChildBoxIter::new(data) {
                if mcc == *b"stbl" {
                    if let Some(stsd) = find_child(mdata, *b"stsd") {
                        stsd_box = Some(wrap_box(*b"stsd", stsd)?);
                    }
                } else {
                    minf_other.push(wrap_box(mcc, mdata)?);
                }
            }
        }
    }

    let mut mdhd_payload =
        mdhd_payload.ok_or_else(|| AppError::AudioDecode("MP4 missing `mdhd` atom".into()))?;
    let hdlr_payload =
        hdlr_payload.ok_or_else(|| AppError::AudioDecode("MP4 missing `hdlr` atom".into()))?;
    let stsd_box =
        stsd_box.ok_or_else(|| AppError::AudioDecode("MP4 missing `stsd` sample entry".into()))?;

    let mut sample_durations: Vec<u32> = Vec::new();
    let mut sample_sizes: Vec<u32> = Vec::new();
    let mut copy_spans: Vec<(u64, u64)> = Vec::new();
    let mut total_mdat_bytes: u64 = 0;

    for (idx, b) in top_boxes.iter().enumerate() {
        if b.fourcc != *b"moof" {
            continue;
        }
        let moof_raw = read_box_bytes(&mut in_file, *b)?;
        let following_mdat = top_boxes[idx + 1..]
            .iter()
            .find(|nb| nb.fourcc == *b"mdat")
            .copied();

        for (cc, traf_data) in ChildBoxIter::new(&moof_raw) {
            if cc != *b"traf" {
                continue;
            }
            let Some(tfhd) = find_child(traf_data, *b"tfhd") else {
                continue;
            };
            if tfhd.len() < 8 {
                continue;
            }
            let tf_track_id = read_u32_be(tfhd, 4).unwrap_or(track_id);
            if tf_track_id != track_id {
                continue;
            }
            let tf_flags = ((tfhd[1] as u32) << 16) | ((tfhd[2] as u32) << 8) | (tfhd[3] as u32);
            let mut off = 8usize;
            let base_data_offset = if (tf_flags & 0x000001) != 0 {
                let v = read_u64_be(tfhd, off).unwrap_or(b.start);
                off += 8;
                Some(v)
            } else if (tf_flags & 0x020000) != 0 {
                Some(b.start)
            } else {
                None
            };
            if (tf_flags & 0x000002) != 0 {
                off += 4; // sample_description_index
            }
            let def_dur = if (tf_flags & 0x000008) != 0 {
                let v = read_u32_be(tfhd, off).unwrap_or(trex.sample_duration);
                off += 4;
                v
            } else {
                trex.sample_duration
            };
            let def_size = if (tf_flags & 0x000010) != 0 {
                let v = read_u32_be(tfhd, off).unwrap_or(trex.sample_size);
                off += 4;
                v
            } else {
                trex.sample_size
            };
            let _ = off;

            let mut running_cursor = following_mdat.map(|m| m.data_start).unwrap_or(b.end + 8);
            for (tcc, trun) in ChildBoxIter::new(traf_data) {
                if tcc != *b"trun" || trun.len() < 8 {
                    continue;
                }
                let tr_flags = ((trun[1] as u32) << 16) | ((trun[2] as u32) << 8) | (trun[3] as u32);
                let count = read_u32_be(trun, 4).unwrap_or(0);
                let mut pos = 8usize;

                if (tr_flags & 0x000001) != 0 {
                    if let Some(rel) = read_i32_be(trun, pos) {
                        let base = base_data_offset.unwrap_or(b.start) as i128;
                        running_cursor = (base + i128::from(rel)).max(0) as u64;
                    }
                    pos += 4;
                }
                if (tr_flags & 0x000004) != 0 {
                    pos += 4; // first_sample_flags
                }

                for _ in 0..count {
                    let dur = if (tr_flags & 0x000100) != 0 {
                        let d = read_u32_be(trun, pos).unwrap_or(def_dur);
                        pos += 4;
                        d
                    } else {
                        def_dur
                    };
                    let size = if (tr_flags & 0x000200) != 0 {
                        let s = read_u32_be(trun, pos).unwrap_or(def_size);
                        pos += 4;
                        s
                    } else {
                        def_size
                    };
                    if (tr_flags & 0x000400) != 0 {
                        pos += 4; // sample_flags
                    }
                    if (tr_flags & 0x000800) != 0 {
                        pos += 4; // sample_composition_time_offset
                    }
                    if running_cursor.saturating_add(u64::from(size)) > file_len {
                        return Err(AppError::AudioDecode(
                            "MP4 fragment sample offset exceeds file length".into(),
                        ));
                    }
                    sample_durations.push(dur);
                    sample_sizes.push(size);
                    push_copy_span(&mut copy_spans, running_cursor, u64::from(size));
                    running_cursor = running_cursor.saturating_add(u64::from(size));
                    total_mdat_bytes = total_mdat_bytes.saturating_add(u64::from(size));
                }
            }
        }
    }

    if sample_sizes.is_empty() || total_mdat_bytes == 0 {
        return Err(AppError::AudioDecode(
            "fragmented MP4 contained zero audio samples".into(),
        ));
    }

    let total_mdhd_dur: u64 = sample_durations.iter().map(|&d| u64::from(d)).sum();
    let mdhd_ts = patch_mdhd_duration(&mut mdhd_payload, total_mdhd_dur).unwrap_or(44_100);
    let mvhd_ts = read_u32_be(&mvhd_payload, 12).unwrap_or(mdhd_ts);
    let scaled_dur = if mdhd_ts > 0 {
        total_mdhd_dur
            .saturating_mul(u64::from(mvhd_ts))
            / u64::from(mdhd_ts)
    } else {
        total_mdhd_dur
    };
    patch_mvhd_duration(&mut mvhd_payload, scaled_dur);
    patch_tkhd_duration(&mut tkhd_payload, scaled_dur);

    let ftyp_out = build_ftyp_m4a()?;
    let stts_box = build_stts(&sample_durations)?;
    let stsc_box = build_stsc(sample_sizes.len() as u32, trex.sample_desc_index)?;
    let stsz_box = build_stsz(&sample_sizes)?;
    let use_64bit_mdat = total_mdat_bytes + 8 > u64::from(u32::MAX);
    let mdat_hdr_len = if use_64bit_mdat { 16u64 } else { 8u64 };

    // Build once with dummy 0 offset to measure exact `moov` byte size, then finalize `stco`/`co64`.
    let build_moov_with_offset = |mdat_data_offset: u64| -> AppResult<Vec<u8>> {
        let chunk_off_box = build_stco_or_co64(mdat_data_offset)?;
        let stbl_box = wrap_children(
            *b"stbl",
            &[stsd_box.clone(), stts_box.clone(), stsc_box.clone(), stsz_box.clone(), chunk_off_box],
        )?;
        let mut minf_children = minf_other.clone();
        minf_children.push(stbl_box);
        let minf_box = wrap_children(*b"minf", &minf_children)?;
        let mdia_box = wrap_children(
            *b"mdia",
            &[
                wrap_box(*b"mdhd", &mdhd_payload)?,
                wrap_box(*b"hdlr", &hdlr_payload)?,
                minf_box,
            ],
        )?;
        let mut trak_children = vec![wrap_box(*b"tkhd", &tkhd_payload)?];
        if let Some(ref edts) = edts_payload {
            trak_children.push(wrap_box(*b"edts", edts)?);
        }
        trak_children.push(mdia_box);
        let trak_box = wrap_children(*b"trak", &trak_children)?;
        wrap_children(*b"moov", &[wrap_box(*b"mvhd", &mvhd_payload)?, trak_box])
    };

    let probe_moov = build_moov_with_offset(0)?;
    let mdat_payload_offset = (ftyp_out.len() + probe_moov.len()) as u64 + mdat_hdr_len;
    let final_moov = build_moov_with_offset(mdat_payload_offset)?;
    debug_assert_eq!(probe_moov.len(), final_moov.len());

    let actual_dest = if src == dest {
        dest.with_extension("m4a.remux.tmp")
    } else {
        dest.to_path_buf()
    };

    {
        let mut reader = BufReader::new(in_file);
        let mut writer = BufWriter::new(File::create(&actual_dest)?);
        writer.write_all(&ftyp_out)?;
        writer.write_all(&final_moov)?;
        if use_64bit_mdat {
            writer.write_all(&1u32.to_be_bytes())?;
            writer.write_all(b"mdat")?;
            writer.write_all(&(total_mdat_bytes + 16).to_be_bytes())?;
        } else {
            writer.write_all(&((total_mdat_bytes + 8) as u32).to_be_bytes())?;
            writer.write_all(b"mdat")?;
        }

        let mut copy_buf = vec![0u8; COPY_BUF_BYTES];
        for (start, len) in copy_spans {
            reader.seek(SeekFrom::Start(start))?;
            let mut rem = len;
            while rem > 0 {
                let to_read = (rem as usize).min(copy_buf.len());
                reader.read_exact(&mut copy_buf[..to_read])?;
                writer.write_all(&copy_buf[..to_read])?;
                rem -= to_read as u64;
            }
        }
        writer.flush()?;
    }

    if actual_dest != dest {
        std::fs::rename(&actual_dest, dest)?;
    }

    Ok(())
}
