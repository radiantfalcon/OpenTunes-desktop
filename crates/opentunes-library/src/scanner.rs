//! Recursive local library scanner using `lofty` for audio metadata and cover art extraction.

use crate::store::LibraryStore;
use lofty::file::{AudioFile, TaggedFile, TaggedFileExt};
use lofty::picture::{Picture, PictureType};
use lofty::probe::Probe;
use lofty::read_from_path;
use lofty::tag::{Accessor, ItemKey, Tag};
use opentunes_model::{AppError, AppResult, TrackMetadata};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;
use tracing::warn;
use uuid::Uuid;

pub const SUPPORTED_AUDIO_EXTENSIONS: &[&str] = &["mp3", "flac", "opus", "wav", "m4a", "ogg"];

/// Summary counts produced by [`LibraryScanner::scan`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub total_audio_files: usize,
    pub added_or_updated: usize,
    pub skipped_unchanged: usize,
    pub lrc_paired: usize,
    pub covers_extracted: usize,
    pub pruned_missing: usize,
    pub errors: Vec<String>,
}

/// Walks an audio output directory, extracting tags & cover art via `lofty` and pairing `.lrc` sidecars.
#[derive(Debug, Clone)]
pub struct LibraryScanner {
    cache_dir: PathBuf,
}

impl LibraryScanner {
    pub fn new(cache_dir: impl AsRef<Path>) -> Self {
        Self {
            cache_dir: cache_dir.as_ref().to_path_buf(),
        }
    }

    pub fn covers_dir(&self) -> PathBuf {
        self.cache_dir.join("covers")
    }

    pub fn is_supported_audio_file(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|ext| {
                let lower = ext.to_ascii_lowercase();
                SUPPORTED_AUDIO_EXTENSIONS.contains(&lower.as_str())
            })
            .unwrap_or(false)
    }

    /// Recursively scans `output_dir`, skipping unchanged files, updating `.lrc` sidecars,
    /// caching front-cover thumbnails, associating direct-subdirectory playlists, and pruning missing files.
    pub fn scan(&self, store: &LibraryStore, output_dir: &Path) -> AppResult<ScanReport> {
        let mut report = ScanReport::default();

        if !output_dir.exists() {
            report.pruned_missing = store.prune_missing_scanned_files(output_dir, &HashSet::new())?;
            return Ok(report);
        }
        if !output_dir.is_dir() {
            return Err(AppError::Validation(format!(
                "Library output path is not a directory: {}",
                output_dir.display()
            )));
        }

        fs::create_dir_all(self.covers_dir())?;

        let canonical_root = fs::canonicalize(output_dir)?;
        let mut audio_files = Vec::new();
        collect_audio_files_recursive(
            output_dir,
            &canonical_root,
            &mut audio_files,
            &mut report.errors,
        );
        report.total_audio_files = audio_files.len();

        let stamps = store.list_scanned_stamps()?;
        let mut present_paths = HashSet::with_capacity(audio_files.len());

        for path in &audio_files {
            let local_path_str = path.to_string_lossy().to_string();
            present_paths.insert(local_path_str.clone());

            let (mtime_ns, file_size) = match read_file_stamp(path) {
                Ok(stamp) => stamp,
                Err(err) => {
                    report.errors.push(format!("{}: {err}", path.display()));
                    continue;
                }
            };

            if let Some(cached) = stamps.get(&local_path_str) {
                let stamp_matches = mtime_ns.is_some()
                    && file_size.is_some()
                    && cached.mtime_ns == mtime_ns
                    && cached.file_size == file_size;
                let cover_missing = cached
                    .cover_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| {
                        !s.is_empty() && !s.starts_with("http://") && !s.starts_with("https://")
                    })
                    .map(|p| !Path::new(p).exists())
                    .unwrap_or(false);

                if stamp_matches && !cover_missing {
                    let sibling_lrc = find_sibling_lrc(path);
                    if sibling_lrc != cached.lrc_path {
                        store.update_lrc_path_for_track(
                            &cached.track_id,
                            sibling_lrc.as_deref(),
                        )?;
                        if sibling_lrc.is_some() {
                            report.lrc_paired += 1;
                        }
                    }
                    report.skipped_unchanged += 1;
                    continue;
                }
            }

            let (track, extracted_cover) = match self.read_track_metadata_inner(path) {
                Ok(res) => res,
                Err(err) => {
                    warn!(path = %path.display(), error = %err, "Failed scanning audio metadata");
                    report.errors.push(format!("{}: {err}", path.display()));
                    continue;
                }
            };

            let saved = store.upsert_scanned_track(&track, mtime_ns, file_size)?;
            report.added_or_updated += 1;
            if saved.lrc_path.is_some() {
                report.lrc_paired += 1;
            }
            if extracted_cover {
                report.covers_extracted += 1;
            }

            if let Some(folder_playlist) = infer_direct_subdir_playlist(output_dir, path) {
                store.ensure_folder_playlist_association(&folder_playlist, &saved)?;
            }
        }

        report.pruned_missing = store.prune_missing_scanned_files(output_dir, &present_paths)?;
        Ok(report)
    }

    /// Reads tags, audio duration, front-cover thumbnail, and sibling `.lrc` sidecar for a single file.
    pub fn read_track_metadata(&self, audio_path: &Path) -> AppResult<TrackMetadata> {
        let (track, _) = self.read_track_metadata_inner(audio_path)?;
        Ok(track)
    }

    fn read_track_metadata_inner(&self, audio_path: &Path) -> AppResult<(TrackMetadata, bool)> {
        if !audio_path.is_file() {
            return Err(AppError::NotFound(format!(
                "Audio file not found: {}",
                audio_path.display()
            )));
        }

        let tagged_file = open_tagged_file(audio_path)?;
        let duration_seconds = tagged_file.properties().duration().as_secs_f64();

        let primary = tagged_file.primary_tag();
        let fallback = tagged_file.first_tag();
        let all_tags = tagged_file.tags();

        let title = pick_tag_value(primary, fallback, all_tags, |tag| {
            tag.title().map(|s| s.trim().to_string())
        })
        .unwrap_or_else(|| {
            audio_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Unknown Title")
                .to_string()
        });

        let artists = extract_artists(primary, fallback, all_tags);

        let album = pick_tag_value(primary, fallback, all_tags, |tag| {
            tag.album().map(|s| s.trim().to_string())
        })
        .unwrap_or_else(|| "Unknown Album".to_string());

        let album_artist = pick_tag_value(primary, fallback, all_tags, |tag| {
            tag.get_string(ItemKey::AlbumArtist)
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_default();

        let track_number = pick_tag_number(primary, fallback, all_tags, Accessor::track)
            .filter(|&n| n > 0)
            .unwrap_or(1);

        let total_tracks = pick_tag_number(primary, fallback, all_tags, Accessor::track_total)
            .filter(|&n| n > 0)
            .unwrap_or(1);

        let disc_number = pick_tag_number(primary, fallback, all_tags, Accessor::disk)
            .filter(|&n| n > 0)
            .unwrap_or(1);

        let release_year = pick_tag_value(primary, fallback, all_tags, |tag| {
            tag.get_string(ItemKey::RecordingDate)
                .or_else(|| tag.get_string(ItemKey::Year))
                .or_else(|| tag.get_string(ItemKey::OriginalReleaseDate))
                .map(|s| s.trim().to_string())
                .or_else(|| tag.date().map(|ts| ts.year.to_string()))
        });

        let isrc = pick_tag_value(primary, fallback, all_tags, |tag| {
            tag.get_string(ItemKey::Isrc).map(|s| s.trim().to_string())
        });

        let genre = pick_tag_value(primary, fallback, all_tags, |tag| {
            tag.genre().map(|s| s.trim().to_string())
        });

        let lyrics = pick_tag_value(primary, fallback, all_tags, |tag| {
            tag.get_string(ItemKey::Lyrics)
                .or_else(|| tag.get_string(ItemKey::UnsyncLyrics))
                .map(|s| s.trim().to_string())
        });

        let cover_url = match select_cover_picture(primary, fallback, all_tags) {
            Some(pic) => self.cache_cover_picture(pic)?,
            None => None,
        };
        let extracted_cover = cover_url.is_some();

        let local_path = Some(audio_path.to_string_lossy().to_string());
        let lrc_path = find_sibling_lrc(audio_path);

        let metadata = TrackMetadata {
            id: Uuid::new_v4().to_string(),
            title,
            artists,
            album,
            album_artist,
            duration_seconds,
            track_number,
            total_tracks,
            disc_number,
            release_year,
            isrc,
            genre,
            cover_url,
            lyrics,
            source_url: None,
            source_id: None,
            source_provider: "local".to_string(),
            stream_id: None,
            local_path,
            lrc_path,
        };

        Ok((metadata, extracted_cover))
    }

    fn cache_cover_picture(&self, picture: &Picture) -> AppResult<Option<String>> {
        let data = picture.data();
        if data.is_empty() {
            return Ok(None);
        }
        let covers_dir = self.covers_dir();
        fs::create_dir_all(&covers_dir)?;
        let hash = fnv1a_128_hex(data);
        let cover_path = covers_dir.join(format!("{hash}.jpg"));
        if !cover_path.exists() {
            let tmp_path = covers_dir.join(format!(".{hash}.{}.tmp", Uuid::new_v4()));
            fs::write(&tmp_path, data)?;
            if let Err(err) = fs::rename(&tmp_path, &cover_path) {
                let _ = fs::remove_file(&tmp_path);
                if !cover_path.exists() {
                    return Err(AppError::Io(err));
                }
            }
        }
        Ok(Some(cover_path.to_string_lossy().to_string()))
    }
}

fn open_tagged_file(audio_path: &Path) -> AppResult<TaggedFile> {
    match read_from_path(audio_path) {
        Ok(file) => Ok(file),
        Err(primary_err) => Probe::open(audio_path)
            .map_err(|e| AppError::Tagging(format!("failed to open {}: {e}", audio_path.display())))?
            .guess_file_type()
            .map_err(|e| {
                AppError::Tagging(format!(
                    "failed to probe audio container {}: {e} ({primary_err})",
                    audio_path.display()
                ))
            })?
            .read()
            .map_err(|e| {
                AppError::Tagging(format!(
                    "failed to read audio metadata {}: {e}",
                    audio_path.display()
                ))
            }),
    }
}

fn collect_audio_files_recursive(
    dir: &Path,
    canonical_root: &Path,
    out: &mut Vec<PathBuf>,
    errors: &mut Vec<String>,
) {
    let entries = match fs::read_dir(dir) {
        Ok(iter) => iter,
        Err(err) => {
            errors.push(format!("{}: {err}", dir.display()));
            return;
        }
    };

    let mut paths = Vec::new();
    for entry_res in entries {
        match entry_res {
            Ok(entry) => paths.push(entry),
            Err(err) => errors.push(format!("{}: {err}", dir.display())),
        }
    }
    paths.sort_by_key(|e| e.path());

    for entry in paths {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) => {
                errors.push(format!("{}: {err}", path.display()));
                continue;
            }
        };

        if file_type.is_dir() {
            match fs::canonicalize(&path) {
                Ok(canonical_dir) if canonical_dir.starts_with(canonical_root) => {
                    collect_audio_files_recursive(&path, canonical_root, out, errors);
                }
                Ok(canonical_dir) => {
                    warn!(
                        path = %path.display(),
                        target = %canonical_dir.display(),
                        "Skipping directory resolving outside output_dir"
                    );
                }
                Err(err) => {
                    warn!(path = %path.display(), error = %err, "Skipping unresolvable directory");
                }
            }
        } else if (file_type.is_file() || (file_type.is_symlink() && path.is_file()))
            && LibraryScanner::is_supported_audio_file(&path)
        {
            match fs::canonicalize(&path) {
                Ok(canonical_entry) if canonical_entry.starts_with(canonical_root) => {
                    out.push(path);
                }
                Ok(canonical_entry) => {
                    warn!(
                        path = %path.display(),
                        target = %canonical_entry.display(),
                        "Skipping symlink pointing outside output_dir"
                    );
                }
                Err(err) => {
                    warn!(path = %path.display(), error = %err, "Skipping unresolvable audio path");
                }
            }
        }
    }
}

fn read_file_stamp(path: &Path) -> AppResult<(Option<i64>, Option<i64>)> {
    let meta = fs::metadata(path)?;
    let file_size = i64::try_from(meta.len()).ok();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok());
    Ok((mtime_ns, file_size))
}

fn find_sibling_lrc(audio_path: &Path) -> Option<String> {
    let lower = audio_path.with_extension("lrc");
    if lower.is_file() {
        return Some(lower.to_string_lossy().to_string());
    }
    let upper = audio_path.with_extension("LRC");
    if upper.is_file() {
        return Some(upper.to_string_lossy().to_string());
    }
    None
}

fn infer_direct_subdir_playlist(output_dir: &Path, audio_path: &Path) -> Option<String> {
    let rel = audio_path.strip_prefix(output_dir).ok()?;
    let mut components = rel.components();
    let first = components.next()?;
    let second = components.next()?;
    if components.next().is_some() {
        return None;
    }
    match (first, second) {
        (Component::Normal(dir_name), Component::Normal(_)) => {
            let clean = dir_name.to_string_lossy().trim().to_string();
            if clean.is_empty() {
                None
            } else {
                Some(clean)
            }
        }
        _ => None,
    }
}

fn pick_tag_value<F>(
    primary: Option<&Tag>,
    fallback: Option<&Tag>,
    all_tags: &[Tag],
    extractor: F,
) -> Option<String>
where
    F: Fn(&Tag) -> Option<String>,
{
    for tag in primary.into_iter().chain(fallback).chain(all_tags.iter()) {
        if let Some(val) = extractor(tag).filter(|s| !s.is_empty()) {
            return Some(val);
        }
    }
    None
}

fn pick_tag_number<F>(
    primary: Option<&Tag>,
    fallback: Option<&Tag>,
    all_tags: &[Tag],
    extractor: F,
) -> Option<u32>
where
    F: Fn(&Tag) -> Option<u32>,
{
    for tag in primary.into_iter().chain(fallback).chain(all_tags.iter()) {
        if let Some(val) = extractor(tag).filter(|&n| n > 0) {
            return Some(val);
        }
    }
    None
}

fn extract_artists(primary: Option<&Tag>, fallback: Option<&Tag>, all_tags: &[Tag]) -> Vec<String> {
    for tag in primary.into_iter().chain(fallback).chain(all_tags.iter()) {
        let multi: Vec<String> = tag
            .get_strings(ItemKey::TrackArtist)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        if multi.len() > 1 {
            return multi;
        }
        if let Some(raw) = tag.artist().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            return split_artists_string(&raw);
        }
        if let Some(single) = multi.into_iter().next() {
            return split_artists_string(&single);
        }
    }
    vec!["Unknown Artist".to_string()]
}

fn split_artists_string(raw: &str) -> Vec<String> {
    let delimiter = if raw.contains("; ") {
        "; "
    } else if raw.contains(", ") {
        ", "
    } else {
        return vec![raw.to_string()];
    };
    let parts: Vec<String> = raw
        .split(delimiter)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    if parts.is_empty() {
        vec!["Unknown Artist".to_string()]
    } else {
        parts
    }
}

fn select_cover_picture<'a>(
    primary: Option<&'a Tag>,
    fallback: Option<&'a Tag>,
    all_tags: &'a [Tag],
) -> Option<&'a Picture> {
    for tag in primary.into_iter().chain(fallback).chain(all_tags.iter()) {
        if let Some(front) = tag
            .pictures()
            .iter()
            .find(|p| p.pic_type() == PictureType::CoverFront && !p.data().is_empty())
        {
            return Some(front);
        }
    }
    for tag in primary.into_iter().chain(fallback).chain(all_tags.iter()) {
        if let Some(any) = tag.pictures().iter().find(|p| !p.data().is_empty()) {
            return Some(any);
        }
    }
    None
}

fn fnv1a_128_hex(bytes: &[u8]) -> String {
    const OFFSET_BASIS: u128 = 0x6c62272e07bb0142_62b821756295c58d;
    const PRIME: u128 = 0x0000000001000000_000000000000013b;
    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:032x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::MostRepeatedTracker;
    use crate::store::LibraryPaths;
    use lofty::config::WriteOptions;
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::picture::{MimeType, Picture, PictureType};
    use lofty::probe::Probe;
    use lofty::tag::{Accessor, ItemKey, Tag};
    use std::fs;
    use uuid::Uuid;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("opentunes-{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_minimal_mp3(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut data = Vec::with_capacity(417 * 12);
        for _ in 0..12 {
            let mut frame = vec![0u8; 417];
            frame[0] = 0xFF;
            frame[1] = 0xFB;
            frame[2] = 0x90;
            frame[3] = 0x00;
            data.extend_from_slice(&frame);
        }
        fs::write(path, data).unwrap();
    }

    fn write_minimal_flac(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut data = Vec::with_capacity(42);
        data.extend_from_slice(b"fLaC");
        // Last metadata block (0x80) = STREAMINFO (0), length 34 (0x000022)
        data.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
        // min block 4096, max block 4096
        data.extend_from_slice(&4096u16.to_be_bytes());
        data.extend_from_slice(&4096u16.to_be_bytes());
        // min frame 0, max frame 0 (24-bit each)
        data.extend_from_slice(&[0u8; 6]);
        // 44100 Hz (20 bits), 2 channels -> ch-1 = 1 (3 bits), 16 bps -> bps-1 = 15 (5 bits), total_samples = 44100 (36 bits)
        // packed into 8 bytes:
        // sample_rate << 44 | (channels-1) << 41 | (bps-1) << 36 | total_samples
        let packed: u64 = (44_100u64 << 44) | (1u64 << 41) | (15u64 << 36) | 44_100u64;
        data.extend_from_slice(&packed.to_be_bytes());
        // MD5 (16 bytes)
        data.extend_from_slice(&[0u8; 16]);
        fs::write(path, data).unwrap();
    }

    fn write_minimal_wav(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let sample_rate: u32 = 44_100;
        let channels: u16 = 2;
        let bits_per_sample: u16 = 16;
        let num_samples: u32 = 4_410; // 0.1s
        let data_bytes = num_samples * channels as u32 * (bits_per_sample as u32 / 8);
        let riff_size = 36 + data_bytes;
        let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
        let block_align = channels * (bits_per_sample / 8);

        let mut data = Vec::with_capacity(44 + data_bytes as usize);
        data.extend_from_slice(b"RIFF");
        data.extend_from_slice(&riff_size.to_le_bytes());
        data.extend_from_slice(b"WAVE");
        data.extend_from_slice(b"fmt ");
        data.extend_from_slice(&16u32.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes()); // PCM
        data.extend_from_slice(&channels.to_le_bytes());
        data.extend_from_slice(&sample_rate.to_le_bytes());
        data.extend_from_slice(&byte_rate.to_le_bytes());
        data.extend_from_slice(&block_align.to_le_bytes());
        data.extend_from_slice(&bits_per_sample.to_le_bytes());
        data.extend_from_slice(b"data");
        data.extend_from_slice(&data_bytes.to_le_bytes());
        data.resize(44 + data_bytes as usize, 0);
        fs::write(path, data).unwrap();
    }

    fn tag_audio_with_lofty(
        path: &Path,
        title: &str,
        artist: &str,
        album: &str,
        cover_bytes: Option<&[u8]>,
    ) {
        let mut tagged = Probe::open(path)
            .unwrap()
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap();
        let tag_type = tagged.primary_tag_type();
        tagged.remove(tag_type);
        let mut tag = Tag::new(tag_type);
        tag.set_title(title.to_string());
        tag.set_artist(artist.to_string());
        tag.set_album(album.to_string());
        tag.insert_text(ItemKey::AlbumArtist, artist.to_string());
        tag.set_track(3);
        tag.set_track_total(12);
        tag.set_disk(2);
        tag.insert_text(ItemKey::RecordingDate, "2024".to_string());
        tag.set_genre("Electronic".to_string());
        tag.insert_text(ItemKey::Isrc, "USRC17607839".to_string());
        if let Some(bytes) = cover_bytes {
            let pic = Picture::unchecked(bytes.to_vec())
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Jpeg)
                .build();
            tag.push_picture(pic);
        }
        tagged.insert_tag(tag);
        tagged.save_to_path(path, WriteOptions::new()).unwrap();
    }

    #[test]
    fn recognizes_all_supported_audio_extensions_only() {
        for ext in ["mp3", "flac", "opus", "wav", "m4a", "ogg", "MP3", "Flac"] {
            assert!(
                LibraryScanner::is_supported_audio_file(Path::new(&format!("track.{ext}"))),
                "expected .{ext} to be supported"
            );
        }
        for ext in ["lrc", "jpg", "png", "txt", "part", "tmp"] {
            assert!(
                !LibraryScanner::is_supported_audio_file(Path::new(&format!("file.{ext}"))),
                "expected .{ext} to be ignored"
            );
        }
        assert!(!LibraryScanner::is_supported_audio_file(Path::new("README")));
    }

    #[test]
    fn scans_audio_extracts_tags_cover_lrc_and_direct_subdir_playlists() {
        let dir = TempDirGuard::new("scan-full");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        fs::create_dir_all(&paths.output_dir).unwrap();
        let store = LibraryStore::open(paths.clone()).unwrap();

        let cover_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0xFF, 0xD9];

        // 1. Root audio + .lrc + front cover
        let root_mp3 = paths.output_dir.join("Starlight Echo.mp3");
        write_minimal_mp3(&root_mp3);
        tag_audio_with_lofty(
            &root_mp3,
            "Starlight Echo",
            "Nova, Pulse",
            "Horizon",
            Some(&cover_bytes),
        );
        let root_lrc = paths.output_dir.join("Starlight Echo.lrc");
        fs::write(&root_lrc, "[00:01.00] Hello world").unwrap();

        // 2 & 3. Direct subdirectory -> inferred playlist "Night Drive"
        let night_dir = paths.output_dir.join("Night Drive");
        let sub_flac = night_dir.join("001 - Midnight.flac");
        write_minimal_flac(&sub_flac);
        tag_audio_with_lofty(&sub_flac, "Midnight", "M83", "Hurry Up", Some(&cover_bytes));

        let sub_wav = night_dir.join("002 - Outro.wav");
        write_minimal_wav(&sub_wav);
        tag_audio_with_lofty(&sub_wav, "Outro", "M83", "Hurry Up", None);

        // 4. Deep nested file (should NOT create "Artist" or "Album" playlist)
        let deep_mp3 = paths.output_dir.join("Artist").join("Album").join("Deep.mp3");
        write_minimal_mp3(&deep_mp3);
        tag_audio_with_lofty(&deep_mp3, "Deep", "Artist", "Album", None);

        // Non-audio files should be ignored cleanly
        fs::write(paths.output_dir.join("notes.txt"), b"ignore me").unwrap();

        let report = store.scan_library(None).expect("scan library");
        assert_eq!(report.total_audio_files, 4);
        assert_eq!(report.added_or_updated, 4);
        assert_eq!(report.skipped_unchanged, 0);
        assert_eq!(report.lrc_paired, 1);
        assert_eq!(report.covers_extracted, 2);
        assert_eq!(report.pruned_missing, 0);
        assert!(report.errors.is_empty());

        let tracks = store.list_downloaded_tracks().unwrap();
        assert_eq!(tracks.len(), 4);

        let echo = tracks
            .iter()
            .find(|t| t.title == "Starlight Echo")
            .expect("Starlight Echo indexed");
        assert_eq!(echo.artists, vec!["Nova".to_string(), "Pulse".to_string()]);
        assert_eq!(echo.album, "Horizon");
        assert_eq!(echo.track_number, 3);
        assert_eq!(echo.total_tracks, 12);
        assert_eq!(echo.disc_number, 2);
        assert_eq!(echo.release_year.as_deref(), Some("2024"));
        assert_eq!(echo.genre.as_deref(), Some("Electronic"));
        assert_eq!(echo.isrc.as_deref(), Some("USRC17607839"));
        assert!(echo.duration_seconds > 0.0);
        assert_eq!(echo.lrc_path.as_deref(), Some(root_lrc.to_string_lossy().as_ref()));

        let cover_path = PathBuf::from(echo.cover_url.as_deref().expect("cover_url populated"));
        assert!(cover_path.starts_with(paths.covers_dir()));
        assert_eq!(cover_path.extension().and_then(|e| e.to_str()), Some("jpg"));
        assert_eq!(fs::read(&cover_path).unwrap(), cover_bytes);

        let playlists = store.list_playlists().unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].title, "Night Drive");
        assert!(!playlists[0].is_user_created);
        assert_eq!(playlists[0].track_count, 2);
    }

    #[test]
    fn skips_unchanged_files_and_updates_changed_lrc_or_audio_tags() {
        let dir = TempDirGuard::new("scan-skip");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        fs::create_dir_all(&paths.output_dir).unwrap();
        let store = LibraryStore::open(paths.clone()).unwrap();

        let track_a = paths.output_dir.join("Track A.mp3");
        let track_b = paths.output_dir.join("Track B.flac");
        write_minimal_mp3(&track_a);
        tag_audio_with_lofty(&track_a, "Track A", "Artist A", "Album", None);
        write_minimal_flac(&track_b);
        tag_audio_with_lofty(&track_b, "Track B", "Artist B", "Album", None);

        let first = store.scan_library(None).unwrap();
        assert_eq!(first.added_or_updated, 2);
        assert_eq!(first.skipped_unchanged, 0);

        // Second scan immediately -> both skipped
        let second = store.scan_library(None).unwrap();
        assert_eq!(second.total_audio_files, 2);
        assert_eq!(second.added_or_updated, 0);
        assert_eq!(second.skipped_unchanged, 2);
        assert_eq!(second.lrc_paired, 0);

        // Drop a sibling .lrc for Track A without touching Track A.mp3
        let lrc_a = paths.output_dir.join("Track A.lrc");
        fs::write(&lrc_a, "[00:00.50] synced").unwrap();
        let third = store.scan_library(None).unwrap();
        assert_eq!(third.skipped_unchanged, 2);
        assert_eq!(third.added_or_updated, 0);
        assert_eq!(third.lrc_paired, 1);

        let loaded_a = store
            .list_downloaded_tracks()
            .unwrap()
            .into_iter()
            .find(|t| t.title == "Track A")
            .unwrap();
        assert_eq!(loaded_a.lrc_path.as_deref(), Some(lrc_a.to_string_lossy().as_ref()));

        // Modify Track B tags (changes mtime/size)
        std::thread::sleep(std::time::Duration::from_millis(20));
        tag_audio_with_lofty(&track_b, "Track B Remastered", "Artist B", "Album", None);
        let fourth = store.scan_library(None).unwrap();
        assert_eq!(fourth.added_or_updated, 1);
        assert_eq!(fourth.skipped_unchanged, 1);
        let loaded_b = store
            .list_downloaded_tracks()
            .unwrap()
            .into_iter()
            .find(|t| t.local_path.as_deref() == Some(track_b.to_string_lossy().as_ref()))
            .unwrap();
        assert_eq!(loaded_b.title, "Track B Remastered");
    }

    #[test]
    fn prunes_missing_local_files_while_keeping_streamed_playlist_items_safe() {
        let dir = TempDirGuard::new("scan-prune");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        fs::create_dir_all(&paths.output_dir).unwrap();
        let store = LibraryStore::open(paths.clone()).unwrap();

        let pl = store.create_playlist("Remote Favorites").unwrap();
        let stream_only = TrackMetadata {
            id: "stream-only-1".into(),
            title: "Stream Only Song".into(),
            artists: vec!["Cloud Artist".into()],
            album: "Cloud".into(),
            album_artist: "Cloud Artist".into(),
            duration_seconds: 180.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: Some("https://catalog.example.org/track/stream-1".into()),
            source_id: Some("stream-1".into()),
            source_provider: "catalog".into(),
            stream_id: Some("s1".into()),
            local_path: None,
            lrc_path: None,
        };

        let remote_downloaded_path = paths.output_dir.join("Downloaded Remote.mp3");
        write_minimal_mp3(&remote_downloaded_path);
        tag_audio_with_lofty(
            &remote_downloaded_path,
            "Downloaded Remote",
            "Remote Artist",
            "Album",
            None,
        );
        let remote_downloaded = TrackMetadata {
            id: "dl-remote-2".into(),
            title: "Downloaded Remote".into(),
            artists: vec!["Remote Artist".into()],
            album: "Album".into(),
            album_artist: "Remote Artist".into(),
            duration_seconds: 180.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: Some("https://catalog.example.org/track/dl-2".into()),
            source_id: Some("dl-2".into()),
            source_provider: "catalog".into(),
            stream_id: Some("s2".into()),
            local_path: Some(remote_downloaded_path.to_string_lossy().to_string()),
            lrc_path: None,
        };

        store
            .add_track_to_playlists(&stream_only, &[pl.id.clone()])
            .unwrap();
        store
            .add_track_to_playlists(&remote_downloaded, &[pl.id.clone()])
            .unwrap();

        let standalone_path = paths.output_dir.join("Standalone.mp3");
        write_minimal_mp3(&standalone_path);
        tag_audio_with_lofty(&standalone_path, "Standalone", "Solo", "Single", None);

        let folder_path = paths.output_dir.join("Roadtrip").join("Folder Song.mp3");
        write_minimal_mp3(&folder_path);
        tag_audio_with_lofty(&folder_path, "Folder Song", "Band", "LP", None);

        let scan1 = store.scan_library(None).unwrap();
        assert_eq!(scan1.total_audio_files, 3);
        assert_eq!(store.list_downloaded_tracks().unwrap().len(), 3);

        // Delete all 3 local audio files on disk
        fs::remove_file(&remote_downloaded_path).unwrap();
        fs::remove_file(&standalone_path).unwrap();
        fs::remove_file(&folder_path).unwrap();

        let scan2 = store.scan_library(None).unwrap();
        assert_eq!(scan2.total_audio_files, 0);
        assert_eq!(scan2.pruned_missing, 3);
        assert!(store.list_downloaded_tracks().unwrap().is_empty());

        // Remote Favorites keeps BOTH items as streamable (local_path = None)
        let pl_after = store.get_playlist(&pl.id).unwrap().unwrap();
        assert_eq!(pl_after.track_count, 2);
        assert_eq!(pl_after.downloaded_count, 0);

        // Folder-only track should not leave dead tracks in Roadtrip
        let roadtrip_tracks = store
            .list_playlists()
            .unwrap()
            .into_iter()
            .find(|p| p.title == "Roadtrip")
            .map(|p| p.track_count)
            .unwrap_or(0);
        assert_eq!(roadtrip_tracks, 0);
    }

    #[test]
    fn scanner_upgrades_streamed_most_repeated_track_to_offline() {
        let dir = TempDirGuard::new("scan-upgrade");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        fs::create_dir_all(&paths.output_dir).unwrap();
        let store = LibraryStore::open(paths.clone()).unwrap();
        let tracker = MostRepeatedTracker::new(store.clone());

        let streamed = TrackMetadata {
            id: "rem-99".into(),
            title: "Midnight City (Official Audio)".into(),
            artists: vec!["M83 - Topic".into()],
            album: "Unknown Album".into(),
            album_artist: String::new(),
            duration_seconds: 244.0,
            track_number: 1,
            total_tracks: 1,
            disc_number: 1,
            release_year: None,
            isrc: None,
            genre: None,
            cover_url: None,
            lyrics: None,
            source_url: Some("https://catalog.example.org/track/99".into()),
            source_id: Some("99".into()),
            source_provider: "catalog".into(),
            stream_id: Some("stream-99".into()),
            local_path: None,
            lrc_path: None,
        };
        tracker.record_play(&streamed, 100).unwrap();
        tracker.record_play(&streamed, 200).unwrap();
        tracker.record_play(&streamed, 300).unwrap();

        let mp3 = paths.output_dir.join("Midnight City - M83.mp3");
        write_minimal_mp3(&mp3);
        tag_audio_with_lofty(&mp3, "Midnight City", "M83", "Hurry Up", None);

        store.scan_library(None).unwrap();
        let top = tracker.list_most_repeated(10).unwrap();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].repeat_count, 3);
        assert!(top[0].track.is_downloaded());
        assert_eq!(top[0].track.local_path.as_deref(), Some(mp3.to_string_lossy().as_ref()));
    }

    #[test]
    fn handles_corrupt_audio_gracefully_without_stopping_scan() {
        let dir = TempDirGuard::new("scan-corrupt");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        fs::create_dir_all(&paths.output_dir).unwrap();
        let store = LibraryStore::open(paths.clone()).unwrap();

        fs::write(paths.output_dir.join("corrupt.mp3"), b"not valid mpeg audio").unwrap();
        let valid = paths.output_dir.join("valid.mp3");
        write_minimal_mp3(&valid);
        tag_audio_with_lofty(&valid, "Valid Song", "Valid Artist", "Valid Album", None);

        let report = store.scan_library(None).unwrap();
        assert_eq!(report.total_audio_files, 2);
        assert_eq!(report.added_or_updated, 1);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(store.list_downloaded_tracks().unwrap().len(), 1);
    }

    #[test]
    fn read_track_metadata_handles_untagged_fallback_and_missing_files() {
        let dir = TempDirGuard::new("scan-single");
        let scanner = LibraryScanner::new(dir.0.join("cache"));

        let missing = dir.0.join("missing.mp3");
        assert!(matches!(
            scanner.read_track_metadata(&missing),
            Err(AppError::NotFound(_))
        ));

        let untagged = dir.0.join("Raw Instrumental.wav");
        write_minimal_wav(&untagged);
        let meta = scanner.read_track_metadata(&untagged).unwrap();
        assert_eq!(meta.title, "Raw Instrumental");
        assert_eq!(meta.artists, vec!["Unknown Artist".to_string()]);
        assert_eq!(meta.album, "Unknown Album");
        assert!(meta.duration_seconds > 0.0);
        assert_eq!(meta.source_provider, "local");
        assert!(meta.cover_url.is_none());
    }

    #[test]
    fn rescan_clears_removed_lrc_and_recovers_deleted_cached_cover() {
        let dir = TempDirGuard::new("scan-recover");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        fs::create_dir_all(&paths.output_dir).unwrap();
        let store = LibraryStore::open(paths.clone()).unwrap();

        let cover_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0xFF, 0xD9];
        let mp3 = paths.output_dir.join("Cover Song.mp3");
        let lrc = paths.output_dir.join("Cover Song.lrc");
        write_minimal_mp3(&mp3);
        tag_audio_with_lofty(&mp3, "Cover Song", "Cover Artist", "Album", Some(&cover_bytes));
        fs::write(&lrc, "[00:01.00] lyric").unwrap();

        let first = store.scan_library(None).unwrap();
        assert_eq!(first.covers_extracted, 1);
        assert_eq!(first.lrc_paired, 1);

        let track = store.list_downloaded_tracks().unwrap().pop().unwrap();
        let cached_cover = PathBuf::from(track.cover_url.unwrap());
        assert!(cached_cover.exists());

        // Delete .lrc AND cached cover thumbnail without modifying .mp3
        fs::remove_file(&lrc).unwrap();
        fs::remove_file(&cached_cover).unwrap();

        let second = store.scan_library(None).unwrap();
        assert_eq!(second.added_or_updated, 1);
        assert_eq!(second.covers_extracted, 1);
        assert_eq!(second.lrc_paired, 0);
        assert!(cached_cover.exists());

        let updated = store.list_downloaded_tracks().unwrap().pop().unwrap();
        assert!(updated.lrc_path.is_none());
    }

    #[tokio::test]
    async fn scan_library_async_associates_existing_playlist_and_respects_exclusions() {
        let dir = TempDirGuard::new("scan-async");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        fs::create_dir_all(&paths.output_dir).unwrap();
        let store = LibraryStore::open(paths.clone()).unwrap();

        let existing = store.create_playlist("Chill").unwrap();
        let mp3_one = paths.output_dir.join("Chill").join("One.mp3");
        let mp3_two = paths.output_dir.join("Chill").join("Two.mp3");
        write_minimal_mp3(&mp3_one);
        write_minimal_mp3(&mp3_two);
        tag_audio_with_lofty(&mp3_one, "One", "Artist", "EP", None);
        tag_audio_with_lofty(&mp3_two, "Two", "Artist", "EP", None);

        let report = store.scan_library_async(None).await.unwrap();
        assert_eq!(report.total_audio_files, 2);
        assert_eq!(report.added_or_updated, 2);

        let pl = store.get_playlist(&existing.id).unwrap().unwrap();
        assert_eq!(pl.track_count, 2);
        assert!(pl.is_user_created);

        // Remove track "One" from playlist (adds exclusion) and touch file mtime
        let one_id = pl
            .tracks
            .iter()
            .find(|t| t.title == "One")
            .unwrap()
            .id
            .clone();
        store.remove_track_from_playlist(&existing.id, &one_id).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        tag_audio_with_lofty(&mp3_one, "One Updated", "Artist", "EP", None);

        let rescan = store.scan_library_async(None).await.unwrap();
        assert_eq!(rescan.added_or_updated, 1);
        let pl_after = store.get_playlist(&existing.id).unwrap().unwrap();
        assert_eq!(pl_after.track_count, 1);
        assert_eq!(pl_after.tracks[0].title, "Two");
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlink_pointing_outside_output_dir() {
        let dir = TempDirGuard::new("scan-symlink");
        let paths = LibraryPaths::with_base_dir(&dir.0);
        fs::create_dir_all(&paths.output_dir).unwrap();
        let store = LibraryStore::open(paths.clone()).unwrap();

        let outside_dir = dir.0.join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_mp3 = outside_dir.join("secret.mp3");
        write_minimal_mp3(&outside_mp3);
        tag_audio_with_lofty(&outside_mp3, "Outside Track", "Other", "Outside", None);

        let escaping_link = paths.output_dir.join("escape.mp3");
        std::os::unix::fs::symlink(&outside_mp3, &escaping_link).unwrap();

        let escaping_dir_link = paths.output_dir.join("outside_dir");
        std::os::unix::fs::symlink(&outside_dir, &escaping_dir_link).unwrap();

        let valid_mp3 = paths.output_dir.join("inside.mp3");
        write_minimal_mp3(&valid_mp3);
        tag_audio_with_lofty(&valid_mp3, "Inside Track", "Artist", "Inside", None);

        let report = store.scan_library(None).unwrap();
        assert_eq!(report.total_audio_files, 1);
        assert_eq!(report.added_or_updated, 1);
        let tracks = store.list_downloaded_tracks().unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Inside Track");
    }
}
