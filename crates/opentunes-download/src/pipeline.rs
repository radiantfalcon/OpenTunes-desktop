//! Pure-Rust audio conversion (`rusty_mp3`, `flacenc`, `hound`, `ogg`, `opentunes-audio`),
//! cover scaling (`image`), and metadata tagging (`lofty`).

use async_trait::async_trait;
use flacenc::bitsink::ByteSink;
use flacenc::component::BitRepr;
use flacenc::error::Verify;
use hound::{SampleFormat, WavSpec, WavWriter};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ExtendedColorType, GenericImageView, ImageEncoder};
use lofty::config::WriteOptions;
use lofty::file::{AudioFile, FileType, TaggedFileExt};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, Tag, TagType};
use mousiki::{Application as OpusApp, Bitrate as OpusBitrate, Channels as OpusChannels, Encoder as OpusEncoder, Signal as OpusSignal};
use ogg::{PacketWriteEndInfo, PacketWriter};
use opentunes_audio::decoder::SymphoniaOpusSource;
use opentunes_model::{AppError, AppResult, AudioFormat, AudioPipeline, DownloadOptions, TrackMetadata};
use rodio::Source;
use rusty_mp3::{Mp3Encoder, Mp3EncoderConfig};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use symphonia::core::codecs::{CODEC_TYPE_NULL, CODEC_TYPE_OPUS};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

const MAX_COVER_DIMENSION_PX: u32 = 640;
const COVER_JPEG_QUALITY: u8 = 88;

const MPEG_SUPPORTED_RATES: &[u32] = &[
    8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000,
];

/// Downscales cover artwork to `<= 1000px` on its longest side and encodes as JPEG.
pub fn optimize_cover_image(raw_bytes: &[u8]) -> AppResult<Vec<u8>> {
    let img = image::load_from_memory(raw_bytes)
        .map_err(|e| AppError::Tagging(format!("invalid cover image: {e}")))?;

    let (w, h) = img.dimensions();
    let resized = if w > MAX_COVER_DIMENSION_PX || h > MAX_COVER_DIMENSION_PX {
        img.resize(
            MAX_COVER_DIMENSION_PX,
            MAX_COVER_DIMENSION_PX,
            FilterType::Lanczos3,
        )
    } else {
        img
    };

    let rgb = resized.to_rgb8();
    let (out_w, out_h) = rgb.dimensions();
    let mut out = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut out, COVER_JPEG_QUALITY);
    encoder
        .write_image(rgb.as_raw(), out_w, out_h, ExtendedColorType::Rgb8)
        .map_err(|e| AppError::Tagging(format!("failed to encode JPEG cover: {e}")))?;
    Ok(out)
}

/// Pure-Rust audio conversion and metadata tagging pipeline (zero external CLI tools).
#[derive(Debug, Default, Clone, Copy)]
pub struct PureRustAudioPipeline;

impl PureRustAudioPipeline {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl AudioPipeline for PureRustAudioPipeline {
    async fn process_and_tag(
        &self,
        raw_audio_path: &Path,
        dest_audio_path: &Path,
        track: &TrackMetadata,
        options: &DownloadOptions,
        cover_bytes: Option<&[u8]>,
        plain_lyrics: Option<&str>,
    ) -> AppResult<PathBuf> {
        let raw_owned = raw_audio_path.to_path_buf();
        let dest_owned = dest_audio_path.to_path_buf();
        let track_owned = track.clone();
        let options_owned = options.clone();
        let cover_owned = cover_bytes.map(|b| b.to_vec());
        let lyrics_owned = plain_lyrics.map(str::to_string);

        tokio::task::spawn_blocking(move || {
            process_and_tag_sync(
                &raw_owned,
                &dest_owned,
                &track_owned,
                &options_owned,
                cover_owned.as_deref(),
                lyrics_owned.as_deref(),
            )
        })
        .await
        .map_err(|e| AppError::Tagging(format!("audio pipeline worker panicked: {e}")))?
    }
}

fn process_and_tag_sync(
    raw_audio_path: &Path,
    dest_audio_path: &Path,
    track: &TrackMetadata,
    options: &DownloadOptions,
    cover_bytes: Option<&[u8]>,
    plain_lyrics: Option<&str>,
) -> AppResult<PathBuf> {
    if !raw_audio_path.is_file() {
        return Err(AppError::NotFound(format!(
            "source audio file missing: {}",
            raw_audio_path.display()
        )));
    }

    if let Some(parent) = dest_audio_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    match options.format {
        AudioFormat::Wav => {
            if is_wav_file(raw_audio_path) {
                copy_if_distinct(raw_audio_path, dest_audio_path)?;
            } else {
                transcode_to_wav(raw_audio_path, dest_audio_path)?;
            }
        }
        AudioFormat::Flac => {
            if is_flac_file(raw_audio_path) {
                copy_if_distinct(raw_audio_path, dest_audio_path)?;
            } else {
                transcode_to_flac(raw_audio_path, dest_audio_path)?;
            }
        }
        AudioFormat::Mp3 => {
            if is_mp3_file(raw_audio_path) {
                copy_if_distinct(raw_audio_path, dest_audio_path)?;
            } else {
                transcode_to_mp3(raw_audio_path, dest_audio_path, options.mp3_bitrate_kbps())?;
            }
        }
        AudioFormat::Opus => {
            if is_ogg_opus_file(raw_audio_path) {
                copy_if_distinct(raw_audio_path, dest_audio_path)?;
            } else {
                transcode_or_remux_opus(raw_audio_path, dest_audio_path)?;
            }
        }
        AudioFormat::M4a => {
            if is_mp4_file(raw_audio_path) {
                crate::mp4_remux::remux_fmp4_to_flat_m4a(raw_audio_path, dest_audio_path)?;
            } else {
                return Err(AppError::AudioDecode(format!(
                    "downloaded stream for M4A is not an MP4/AAC container: {}",
                    raw_audio_path.display()
                )));
            }
        }
    }

    tag_audio_file(dest_audio_path, track, options, cover_bytes, plain_lyrics)?;
    Ok(dest_audio_path.to_path_buf())
}

fn copy_if_distinct(src: &Path, dest: &Path) -> AppResult<()> {
    if src == dest {
        return Ok(());
    }
    std::fs::copy(src, dest)?;
    Ok(())
}

fn read_magic<const N: usize>(path: &Path) -> Option<[u8; N]> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; N];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn is_wav_file(path: &Path) -> bool {
    matches!(
        read_magic::<12>(path),
        Some(b) if &b[..4] == b"RIFF" && &b[8..12] == b"WAVE"
    )
}

fn is_flac_file(path: &Path) -> bool {
    matches!(read_magic::<4>(path), Some(b) if &b == b"fLaC")
}

fn is_ogg_opus_file(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 96];
    let Ok(n) = file.read(&mut buf) else {
        return false;
    };
    n >= 36 && &buf[..4] == b"OggS" && buf[..n].windows(8).any(|w| w == b"OpusHead")
}

fn is_mp4_file(path: &Path) -> bool {
    matches!(
        read_magic::<12>(path),
        Some(b) if &b[4..8] == b"ftyp"
    )
}

fn is_mp3_file(path: &Path) -> bool {
    matches!(
        read_magic::<3>(path),
        Some(b) if &b == b"ID3" || (b[0] == 0xFF && (b[1] & 0xE0) == 0xE0)
    )
}

fn open_decoded_pcm_stream(src: &Path) -> AppResult<SymphoniaOpusSource> {
    let file = File::open(src)?;
    let ext = src.extension().and_then(|e| e.to_str());
    SymphoniaOpusSource::open_media_source(Box::new(file), ext)
}

/// Decodes any supported source audio (`MP4/AAC`, `WebM/Opus`, `Ogg`, `FLAC`, `WAV`, `MP3`)
/// and encodes pure-Rust MPEG Layer III at `bitrate_kbps` (`320`, `256`, `192`, `128`).
pub fn transcode_to_mp3(src: &Path, dest: &Path, bitrate_kbps: u32) -> AppResult<()> {
    let mut source = open_decoded_pcm_stream(src)?;
    let in_channels = source.channels().max(1);
    let in_rate = source.sample_rate().max(8_000);

    let out_channels = in_channels.min(2);
    let target_rate = if MPEG_SUPPORTED_RATES.contains(&in_rate) {
        in_rate
    } else {
        44_100
    };

    let mut encoder = Mp3Encoder::new(Mp3EncoderConfig {
        bitrate_kbps,
        vbr_quality: None,
    });

    let mut frame_batch: Vec<f32> = Vec::with_capacity(4096 * usize::from(out_channels));
    let mut resample_pos: f64 = 0.0;
    let step: f64 = in_rate as f64 / target_rate as f64;
    let mut prev_frame: Vec<f32> = vec![0.0; usize::from(out_channels)];
    let mut has_prev = false;
    let mut sample_count_pushed = 0usize;

    loop {
        // Pull one interleaved frame from rodio::Source
        let mut cur_frame = vec![0.0f32; usize::from(in_channels)];
        let mut got_any = false;
        for slot in &mut cur_frame {
            match source.next() {
                Some(s) => {
                    *slot = s;
                    got_any = true;
                }
                None => break,
            }
        }
        if !got_any {
            break;
        }

        let mapped_frame: [f32; 2] = if out_channels == 1 {
            [cur_frame[0], 0.0]
        } else {
            [cur_frame[0], *cur_frame.get(1).unwrap_or(&cur_frame[0])]
        };

        if in_rate == target_rate {
            for ch in 0..usize::from(out_channels) {
                frame_batch.push(mapped_frame[ch]);
            }
        } else {
            if !has_prev {
                for ch in 0..usize::from(out_channels) {
                    prev_frame[ch] = mapped_frame[ch];
                }
                has_prev = true;
            }
            while resample_pos < 1.0 {
                let frac = resample_pos as f32;
                for ch in 0..usize::from(out_channels) {
                    let interp = prev_frame[ch] + (mapped_frame[ch] - prev_frame[ch]) * frac;
                    frame_batch.push(interp);
                }
                resample_pos += step;
            }
            resample_pos -= 1.0;
            for ch in 0..usize::from(out_channels) {
                prev_frame[ch] = mapped_frame[ch];
            }
        }

        if frame_batch.len() >= 2304 * usize::from(out_channels) {
            encoder
                .push_pcm_f32(&frame_batch, out_channels, target_rate)
                .map_err(|e| AppError::AudioDecode(format!("MP3 encode failed: {e:?}")))?;
            sample_count_pushed += frame_batch.len();
            frame_batch.clear();
        }
    }

    if !frame_batch.is_empty() {
        encoder
            .push_pcm_f32(&frame_batch, out_channels, target_rate)
            .map_err(|e| AppError::AudioDecode(format!("MP3 final frame failed: {e:?}")))?;
        sample_count_pushed += frame_batch.len();
    }

    if sample_count_pushed == 0 {
        return Err(AppError::AudioDecode(format!(
            "decoded zero audio samples from {}",
            src.display()
        )));
    }

    // Drop decoder buffers before draining encoded frames cleanly to disk.
    drop(source);

    // Finish first so the Info/Xing header packet at the head of the queue is completed in place.
    encoder.finish();

    let mut out = BufWriter::new(File::create(dest)?);
    loop {
        match encoder.next_packet() {
            Ok(pkt) => out.write_all(&pkt)?,
            Err(rusty_mp3::Error::Eof | rusty_mp3::Error::Again) => break,
            Err(e) => return Err(AppError::AudioDecode(format!("MP3 drain error: {e:?}"))),
        }
    }
    out.flush()?;
    Ok(())
}

/// Losslessly remuxes Opus packets from WebM/Matroska containers into a standard `.opus`
/// (Ogg Opus) file, or resamples and encodes PCM at 48 kHz via pure-Rust `mousiki` when the
/// upstream track only provides AAC/MP4, MP3, FLAC, or WAV.
pub fn transcode_or_remux_opus(src: &Path, dest: &Path) -> AppResult<()> {
    let mut hint = Hint::new();
    if let Some(ext) = src.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probed = {
        let file = File::open(src)?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        match symphonia::default::get_probe().format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        ) {
            Ok(p) => p,
            Err(_) => {
                let file_retry = File::open(src)?;
                let mss_retry = MediaSourceStream::new(Box::new(file_retry), Default::default());
                symphonia::default::get_probe()
                    .format(
                        &Hint::new(),
                        mss_retry,
                        &FormatOptions::default(),
                        &MetadataOptions::default(),
                    )
                    .map_err(|e| AppError::AudioDecode(format!("failed probing Opus source: {e}")))?
            }
        }
    };

    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| AppError::AudioDecode("no audio track found for Opus remux".into()))?;

    if track.codec_params.codec != CODEC_TYPE_OPUS {
        drop(format);
        return transcode_pcm_to_ogg_opus(src, dest);
    }

    let track_id = track.id;
    let channels = track
        .codec_params
        .channels
        .map(|c| c.count() as u8)
        .unwrap_or(2)
        .clamp(1, 2);
    let sample_rate = track.codec_params.sample_rate.unwrap_or(48_000);
    let head_packet = track
        .codec_params
        .extra_data
        .as_ref()
        .filter(|b| b.len() >= 19 && &b[..8] == b"OpusHead")
        .map(|b| b.to_vec())
        .unwrap_or_else(|| build_opus_head(channels, sample_rate));

    let out_file = BufWriter::new(File::create(dest)?);
    let mut writer = PacketWriter::new(out_file);
    let serial = 0x4F50_5455u32;

    writer
        .write_packet(head_packet, serial, PacketWriteEndInfo::EndPage, 0)
        .map_err(|e| AppError::AudioDecode(format!("failed writing OpusHead: {e}")))?;
    writer
        .write_packet(
            build_opus_tags(),
            serial,
            PacketWriteEndInfo::EndPage,
            0,
        )
        .map_err(|e| AppError::AudioDecode(format!("failed writing OpusTags: {e}")))?;

    let mut granule: u64 = 0;
    let mut packet_buf: Option<Vec<u8>> = None;

    loop {
        match format.next_packet() {
            Ok(pkt) => {
                if pkt.track_id() != track_id || pkt.data.is_empty() {
                    continue;
                }
                if let Some(prev) = packet_buf.replace(pkt.buf().to_vec()) {
                    let samples = opus_packet_samples_48k(&prev);
                    granule = granule.saturating_add(samples);
                    writer
                        .write_packet(prev, serial, PacketWriteEndInfo::NormalPacket, granule)
                        .map_err(|e| {
                            AppError::AudioDecode(format!("failed writing Opus packet: {e}"))
                        })?;
                }
            }
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(e) => return Err(AppError::AudioDecode(format!("Opus demux error: {e}"))),
        }
    }

    if let Some(last) = packet_buf {
        let samples = opus_packet_samples_48k(&last);
        granule = granule.saturating_add(samples);
        writer
            .write_packet(last, serial, PacketWriteEndInfo::EndStream, granule)
            .map_err(|e| AppError::AudioDecode(format!("failed writing final Opus packet: {e}")))?;
    } else {
        return Err(AppError::AudioDecode("Opus source contained zero audio frames".into()));
    }

    Ok(())
}

/// Decodes any non-Opus audio source (`AAC/M4A`, `MP3`, `FLAC`, `WAV`, `Vorbis`), streams
/// linear 48 kHz resampling in O(1) RAM, and encodes pure-Rust Ogg Opus via `mousiki`.
pub fn transcode_pcm_to_ogg_opus(src: &Path, dest: &Path) -> AppResult<()> {
    const OPUS_TARGET_RATE: u32 = 48_000;
    const OPUS_FRAME_SAMPLES: usize = 960; // 20ms @ 48 kHz

    let mut source = open_decoded_pcm_stream(src)?;
    let in_rate = source.sample_rate().max(8_000);
    let in_ch = usize::from(source.channels().max(1));
    let out_ch = in_ch.min(2);
    let opus_ch = if out_ch == 1 {
        OpusChannels::Mono
    } else {
        OpusChannels::Stereo
    };

    let mut encoder = OpusEncoder::builder(OPUS_TARGET_RATE, opus_ch, OpusApp::Audio)
        .bitrate(OpusBitrate::Bits(160_000))
        .signal(OpusSignal::Music)
        .vbr(true)
        .build()
        .map_err(|e| AppError::AudioDecode(format!("failed to initialize Opus encoder: {e:?}")))?;

    let pull_frame = |src_iter: &mut SymphoniaOpusSource| -> Option<[f32; 2]> {
        let s0 = src_iter.next()?;
        let s1 = if in_ch > 1 {
            let v = src_iter.next().unwrap_or(s0);
            for _ in 2..in_ch {
                let _ = src_iter.next();
            }
            v
        } else {
            s0
        };
        Some([s0, s1])
    };

    let Some(mut prev_in) = pull_frame(&mut source) else {
        return Err(AppError::AudioDecode(format!(
            "decoded zero audio samples from {}",
            src.display()
        )));
    };

    let out_file = BufWriter::new(File::create(dest)?);
    let mut writer = PacketWriter::new(out_file);
    let serial = 0x4F50_5456u32;

    writer
        .write_packet(
            build_opus_head(out_ch as u8, in_rate),
            serial,
            PacketWriteEndInfo::EndPage,
            0,
        )
        .map_err(|e| AppError::AudioDecode(format!("failed writing OpusHead: {e}")))?;
    writer
        .write_packet(build_opus_tags(), serial, PacketWriteEndInfo::EndPage, 0)
        .map_err(|e| AppError::AudioDecode(format!("failed writing OpusTags: {e}")))?;

    let frame_samples = OPUS_FRAME_SAMPLES * out_ch;
    let mut frame_buf: Vec<f32> = Vec::with_capacity(frame_samples);
    let mut pkt_scratch = vec![0u8; 4096];
    let mut prev_pkt: Option<Vec<u8>> = None;
    let mut granule: u64 = 0;

    let mut flush_encoded_frame =
        |buf: &mut Vec<f32>,
         encoder: &mut OpusEncoder,
         writer: &mut PacketWriter<BufWriter<File>>,
         prev_pkt: &mut Option<Vec<u8>>,
         granule: &mut u64|
         -> AppResult<()> {
            let encoded_len = encoder
                .encode_float(buf, &mut pkt_scratch)
                .map_err(|e| AppError::AudioDecode(format!("Opus frame encode failed: {e:?}")))?;
            buf.clear();
            let pkt = pkt_scratch[..encoded_len].to_vec();
            if let Some(prev) = prev_pkt.replace(pkt) {
                *granule = granule.saturating_add(OPUS_FRAME_SAMPLES as u64);
                writer
                    .write_packet(prev, serial, PacketWriteEndInfo::NormalPacket, *granule)
                    .map_err(|e| {
                        AppError::AudioDecode(format!("failed writing encoded Opus packet: {e}"))
                    })?;
            }
            Ok(())
        };

    if in_rate == OPUS_TARGET_RATE {
        let push_frame = |buf: &mut Vec<f32>, f: [f32; 2]| {
            buf.push(f[0]);
            if out_ch == 2 {
                buf.push(f[1]);
            }
        };
        push_frame(&mut frame_buf, prev_in);
        while let Some(f) = pull_frame(&mut source) {
            push_frame(&mut frame_buf, f);
            if frame_buf.len() == frame_samples {
                flush_encoded_frame(
                    &mut frame_buf,
                    &mut encoder,
                    &mut writer,
                    &mut prev_pkt,
                    &mut granule,
                )?;
            }
        }
    } else {
        let mut curr_opt = pull_frame(&mut source);
        let step = f64::from(in_rate) / f64::from(OPUS_TARGET_RATE);
        let mut phase = 0.0f64;

        loop {
            let curr = match curr_opt {
                Some(c) => c,
                None => prev_in,
            };
            let t = phase.clamp(0.0, 1.0) as f32;
            frame_buf.push(prev_in[0] + (curr[0] - prev_in[0]) * t);
            if out_ch == 2 {
                frame_buf.push(prev_in[1] + (curr[1] - prev_in[1]) * t);
            }
            if frame_buf.len() == frame_samples {
                flush_encoded_frame(
                    &mut frame_buf,
                    &mut encoder,
                    &mut writer,
                    &mut prev_pkt,
                    &mut granule,
                )?;
            }

            phase += step;
            while phase >= 1.0 {
                phase -= 1.0;
                match curr_opt {
                    Some(c) => {
                        prev_in = c;
                        curr_opt = pull_frame(&mut source);
                    }
                    None => break,
                }
            }
            if curr_opt.is_none() && phase >= 1.0 - step * 0.5 {
                break;
            }
        }
    }

    if !frame_buf.is_empty() {
        frame_buf.resize(frame_samples, 0.0);
        flush_encoded_frame(
            &mut frame_buf,
            &mut encoder,
            &mut writer,
            &mut prev_pkt,
            &mut granule,
        )?;
    }

    if let Some(last) = prev_pkt {
        granule = granule.saturating_add(OPUS_FRAME_SAMPLES as u64);
        writer
            .write_packet(last, serial, PacketWriteEndInfo::EndStream, granule)
            .map_err(|e| AppError::AudioDecode(format!("failed writing final Opus packet: {e}")))?;
    } else {
        return Err(AppError::AudioDecode(
            "Opus transcoding produced zero encoded packets".into(),
        ));
    }

    Ok(())
}

fn build_opus_head(channels: u8, input_rate: u32) -> Vec<u8> {
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(channels);
    head.extend_from_slice(&312u16.to_le_bytes()); // standard pre-skip
    head.extend_from_slice(&input_rate.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    head.push(0); // channel mapping 0
    head
}

fn build_opus_tags() -> Vec<u8> {
    let vendor = b"OpenTunes";
    let mut tags = Vec::with_capacity(16 + vendor.len());
    tags.extend_from_slice(b"OpusTags");
    tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    tags.extend_from_slice(vendor);
    tags.extend_from_slice(&0u32.to_le_bytes());
    tags
}

fn opus_packet_samples_48k(pkt: &[u8]) -> u64 {
    if pkt.is_empty() {
        return 960;
    }
    let toc = pkt[0];
    let config = (toc >> 3) & 0x1F;
    let frame_samples: u64 = match config {
        16 | 20 | 24 | 28 => 120,
        17 | 21 | 25 | 29 => 240,
        0 | 4 | 8 | 12 | 14 | 18 | 22 | 26 | 30 => 480,
        1 | 5 | 9 | 13 | 15 | 19 | 23 | 27 | 31 => 960,
        2 | 6 | 10 => 1920,
        3 | 7 | 11 => 2880,
        _ => 960,
    };
    let code = toc & 0x03;
    let frames: u64 = match code {
        0 => 1,
        1 | 2 => 2,
        3 => pkt.get(1).map(|b| u64::from(b & 0x3F)).unwrap_or(1).max(1),
        _ => 1,
    };
    frame_samples * frames
}

struct StreamingFlacSource {
    source: SymphoniaOpusSource,
    channels: usize,
    sample_rate: usize,
    pending_i32: VecDeque<i32>,
    eof: bool,
}

impl StreamingFlacSource {
    fn new(source: SymphoniaOpusSource) -> Self {
        let channels = usize::from(source.channels()).max(1);
        let sample_rate = usize::try_from(source.sample_rate()).unwrap_or(44_100);
        Self {
            source,
            channels,
            sample_rate,
            pending_i32: VecDeque::new(),
            eof: false,
        }
    }
}

impl flacenc::source::Source for StreamingFlacSource {
    fn channels(&self) -> usize {
        self.channels
    }

    fn bits_per_sample(&self) -> usize {
        16
    }

    fn sample_rate(&self) -> usize {
        self.sample_rate
    }

    fn read_samples<F: flacenc::source::Fill>(
        &mut self,
        block_size: usize,
        dest: &mut F,
    ) -> Result<usize, flacenc::error::SourceError> {
        let needed_samples = block_size.saturating_mul(self.channels);
        while !self.eof && self.pending_i32.len() < needed_samples {
            match self.source.next() {
                Some(sample) => {
                    let clamped = (sample.clamp(-1.0, 1.0) * 32767.0).round() as i32;
                    self.pending_i32.push_back(clamped);
                }
                None => self.eof = true,
            }
        }

        // Pad a final partial EOF block up to fixed `block_size` so STREAMINFO keeps
        // `min_block_size == max_block_size` (required by strict FLAC fixed-blocking decoders).
        if self.eof && !self.pending_i32.is_empty() && self.pending_i32.len() < needed_samples {
            self.pending_i32.resize(needed_samples, 0);
        }

        let available_frames = self.pending_i32.len() / self.channels;
        let frames_to_emit = available_frames.min(block_size);
        if frames_to_emit == 0 {
            return Ok(0);
        }
        let sample_count = frames_to_emit * self.channels;
        let block: Vec<i32> = self.pending_i32.drain(..sample_count).collect();
        dest.fill_interleaved(&block)?;
        Ok(frames_to_emit)
    }
}

/// Decodes any supported source audio (`MP4`, `WebM/Opus`, `Ogg`, `MP3`, `FLAC`) and writes WAV.
pub fn transcode_to_wav(src: &Path, dest: &Path) -> AppResult<()> {
    let mut source = open_decoded_pcm_stream(src)?;
    let channels = source.channels().max(1);
    let sample_rate = source.sample_rate().max(8_000);

    let first_sample = source.next().ok_or_else(|| {
        AppError::AudioDecode(format!("decoded zero audio samples from {}", src.display()))
    })?;

    let spec = WavSpec {
        channels,
        sample_rate,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };

    let out_file = BufWriter::new(File::create(dest)?);
    let mut writer = WavWriter::new(out_file, spec)
        .map_err(|e| AppError::AudioDecode(format!("failed to create WAV writer: {e}")))?;

    let to_i16 = |s: f32| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
    writer
        .write_sample(to_i16(first_sample))
        .map_err(|e| AppError::AudioDecode(format!("WAV sample write error: {e}")))?;
    for sample in source {
        writer
            .write_sample(to_i16(sample))
            .map_err(|e| AppError::AudioDecode(format!("WAV sample write error: {e}")))?;
    }

    writer
        .finalize()
        .map_err(|e| AppError::AudioDecode(format!("WAV finalize error: {e}")))?;
    Ok(())
}

/// Decodes any supported source audio and writes a pure-Rust FLAC file.
pub fn transcode_to_flac(src: &Path, dest: &Path) -> AppResult<()> {
    let source = StreamingFlacSource::new(open_decoded_pcm_stream(src)?);

    let mut enc_cfg = flacenc::config::Encoder::default();
    enc_cfg.multithread = false;
    let config = enc_cfg
        .into_verified()
        .map_err(|(_, e)| AppError::AudioDecode(format!("invalid FLAC encoder config: {e:?}")))?;

    let flac_stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| AppError::AudioDecode(format!("FLAC encoding failed: {e:?}")))?;

    let mut sink = ByteSink::new();
    flac_stream
        .write(&mut sink)
        .map_err(|e| AppError::AudioDecode(format!("FLAC bitstream serialization failed: {e:?}")))?;
    drop(flac_stream);

    {
        let mut out = BufWriter::new(File::create(dest)?);
        out.write_all(sink.as_slice())?;
        out.flush()?;
    }
    Ok(())
}

/// Embeds full metadata and optional cover artwork into `dest_path` using `lofty 0.26`.
pub fn tag_audio_file(
    dest_path: &Path,
    track: &TrackMetadata,
    options: &DownloadOptions,
    cover_bytes: Option<&[u8]>,
    plain_lyrics: Option<&str>,
) -> AppResult<()> {
    let mut tagged_file = match Probe::open(dest_path)
        .map_err(|e| AppError::Tagging(format!("failed to open {}: {e}", dest_path.display())))?
        .guess_file_type()
    {
        Ok(p) if p.file_type().is_some() => p,
        _ if is_mp4_file(dest_path) => {
            let f = std::io::BufReader::new(File::open(dest_path)?);
            Probe::with_file_type(f, FileType::Mp4)
        }
        Ok(p) => p,
        Err(e) => {
            return Err(AppError::Tagging(format!(
                "failed to probe {}: {e}",
                dest_path.display()
            )));
        }
    }
    .read()
    .map_err(|e| AppError::Tagging(format!("failed to read tags {}: {e}", dest_path.display())))?;

    let primary_type = tagged_file.primary_tag_type();
    tagged_file.remove(primary_type);

    let mut tag = Tag::new(primary_type);
    tag.set_title(track.title.clone());
    tag.set_artist(track.artist_str());
    tag.set_album(track.album.clone());
    tag.insert_text(
        ItemKey::AlbumArtist,
        track.resolved_album_artist().to_string(),
    );

    if track.track_number > 0 {
        tag.set_track(track.track_number);
    }
    if track.total_tracks > 0 {
        tag.set_track_total(track.total_tracks);
    }
    if track.disc_number > 0 {
        tag.set_disk(track.disc_number);
    }
    if let Some(year) = track
        .release_year
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tag.insert_text(ItemKey::RecordingDate, year.to_string());
    }
    if let Some(genre) = track
        .genre
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tag.set_genre(genre.to_string());
    }
    if let Some(isrc) = track
        .isrc
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tag.insert_text(ItemKey::Isrc, isrc.to_string());
    }

    if let Some(lyrics) = plain_lyrics
        .or(track.lyrics.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let key = if primary_type == TagType::Id3v2 {
            ItemKey::UnsyncLyrics
        } else {
            ItemKey::Lyrics
        };
        tag.insert_text(key, lyrics.to_string());
    }

    if options.embed_cover {
        if let Some(raw_cover) = cover_bytes.filter(|b| !b.is_empty()) {
            let jpeg = optimize_cover_image(raw_cover)?;
            let picture = Picture::unchecked(jpeg)
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Jpeg)
                .build();
            tag.push_picture(picture);
        }
    }

    tagged_file.insert_tag(tag);
    tagged_file
        .save_to_path(dest_path, WriteOptions::new())
        .map_err(|e| AppError::Tagging(format!("failed to save tags to {}: {e}", dest_path.display())))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, GenericImageView, ImageFormat, Rgb, RgbImage};
    use lofty::file::TaggedFileExt;
    use lofty::picture::PictureType;
    use lofty::probe::Probe;
    use lofty::tag::{Accessor, ItemKey};
    use opentunes_model::AudioFormat;
    use std::io::Cursor;
    use uuid::Uuid;

    fn make_test_png(width: u32, height: u32) -> Vec<u8> {
        let mut img = RgbImage::new(width, height);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgb([(x % 255) as u8, (y % 255) as u8, 180]);
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    fn make_test_wav(path: &Path) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        for i in 0..8_820 {
            let sample = ((i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 12_000.0)
                as i16;
            writer.write_sample(sample).unwrap();
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
    }

    fn make_minimal_mp3(path: &Path) {
        let mut data = Vec::with_capacity(417 * 6);
        for _ in 0..6 {
            let mut frame = vec![0u8; 417];
            frame[0] = 0xFF;
            frame[1] = 0xFB;
            frame[2] = 0x90;
            frame[3] = 0x00;
            data.extend_from_slice(&frame);
        }
        std::fs::write(path, data).unwrap();
    }

    fn rich_track() -> TrackMetadata {
        TrackMetadata {
            id: "track-42".into(),
            title: "Starlight Echo".into(),
            artists: vec!["Nova".into(), "Pulse".into()],
            album: "Horizon".into(),
            album_artist: "Nova".into(),
            duration_seconds: 195.0,
            track_number: 3,
            total_tracks: 12,
            disc_number: 2,
            release_year: Some("2024".into()),
            isrc: Some("USRC17607839".into()),
            genre: Some("Electronic".into()),
            cover_url: None,
            lyrics: None,
            source_url: None,
            source_id: None,
            source_provider: "catalog".into(),
            stream_id: None,
            local_path: None,
            lrc_path: None,
        }
    }

    #[test]
    fn downscales_large_cover_to_max_640px_jpeg() {
        let large_png = make_test_png(1600, 1200);
        let jpeg = optimize_cover_image(&large_png).unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        let decoded = image::load_from_memory(&jpeg).unwrap();
        let (w, h) = decoded.dimensions();
        assert!(w <= 640 && h <= 640, "unexpected dimensions: {w}x{h}");
        assert_eq!(w, 640);
        assert_eq!(h, 480);
    }

    #[tokio::test]
    async fn transcodes_wav_to_mp3_honoring_bitrate_and_id3_tags() {
        let dir = std::env::temp_dir().join(format!("opentunes_pipe_encode_mp3_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw_wav = dir.join("raw.wav");
        let mp3_128 = dir.join("out_128.mp3");
        let mp3_320 = dir.join("out_320.mp3");
        make_test_wav(&raw_wav);

        let cover = make_test_png(600, 600);
        let track = rich_track();
        let pipeline = PureRustAudioPipeline::new();

        let opts_128 = DownloadOptions {
            format: AudioFormat::Mp3,
            bitrate: "128k".into(),
            embed_cover: false,
            ..Default::default()
        };
        pipeline
            .process_and_tag(&raw_wav, &mp3_128, &track, &opts_128, None, Some("Sync words"))
            .await
            .unwrap();

        let opts_320 = DownloadOptions {
            format: AudioFormat::Mp3,
            bitrate: "320k".into(),
            embed_cover: false,
            ..Default::default()
        };
        pipeline
            .process_and_tag(&raw_wav, &mp3_320, &track, &opts_320, None, None)
            .await
            .unwrap();

        let mp3_tagged = dir.join("out_tagged.mp3");
        let opts_tagged = DownloadOptions {
            format: AudioFormat::Mp3,
            bitrate: "192k".into(),
            embed_cover: true,
            ..Default::default()
        };
        pipeline
            .process_and_tag(
                &raw_wav,
                &mp3_tagged,
                &track,
                &opts_tagged,
                Some(&cover),
                Some("Sync words"),
            )
            .await
            .unwrap();

        let tagged = Probe::open(&mp3_tagged)
            .unwrap()
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap();
        let tag = tagged.primary_tag().expect("id3v2 tag present");
        assert_eq!(tag.title().as_deref(), Some("Starlight Echo"));
        assert_eq!(tag.get_string(ItemKey::UnsyncLyrics), Some("Sync words"));
        assert_eq!(tag.pictures().len(), 1);

        let size_128 = std::fs::metadata(&mp3_128).unwrap().len();
        let size_320 = std::fs::metadata(&mp3_320).unwrap().len();
        assert!(
            size_128 > 2_000 && size_320 > size_128,
            "expected size_320 ({size_320}) > size_128 ({size_128}) > 2000"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn transcodes_wav_to_flac_and_roundtrips_full_lofty_metadata_and_cover() {
        let dir = std::env::temp_dir().join(format!("opentunes_pipe_flac_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw_wav = dir.join("raw.wav");
        let dest_flac = dir.join("final.flac");
        make_test_wav(&raw_wav);

        let cover = make_test_png(1400, 1400);
        let track = rich_track();
        let opts = DownloadOptions {
            format: AudioFormat::Flac,
            embed_cover: true,
            ..Default::default()
        };

        let pipeline = PureRustAudioPipeline::new();
        let out = pipeline
            .process_and_tag(
                &raw_wav,
                &dest_flac,
                &track,
                &opts,
                Some(&cover),
                Some("Line one\nLine two"),
            )
            .await
            .unwrap();
        assert_eq!(out, dest_flac);
        assert!(dest_flac.exists());

        let tagged = Probe::open(&dest_flac)
            .unwrap()
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap();
        let tag = tagged.primary_tag().expect("vorbis tag present");
        assert_eq!(tag.title().as_deref(), Some("Starlight Echo"));
        assert_eq!(tag.artist().as_deref(), Some("Nova, Pulse"));
        assert_eq!(tag.album().as_deref(), Some("Horizon"));
        assert_eq!(tag.get_string(ItemKey::AlbumArtist), Some("Nova"));
        assert_eq!(tag.track(), Some(3));
        assert_eq!(tag.track_total(), Some(12));
        assert_eq!(tag.disk(), Some(2));
        assert_eq!(tag.get_string(ItemKey::RecordingDate), Some("2024"));
        assert_eq!(tag.genre().as_deref(), Some("Electronic"));
        assert_eq!(
            tag.get_string(ItemKey::Lyrics),
            Some("Line one\nLine two")
        );
        assert_eq!(tag.pictures().len(), 1);
        assert_eq!(tag.pictures()[0].pic_type(), PictureType::CoverFront);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn preserves_mp3_container_and_roundtrips_id3v2_metadata_and_wav_transcode() {
        let dir = std::env::temp_dir().join(format!("opentunes_pipe_mp3_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw_mp3 = dir.join("raw.mp3");
        let dest_mp3 = dir.join("tagged.mp3");
        make_minimal_mp3(&raw_mp3);

        let cover = make_test_png(600, 600);
        let track = rich_track();
        let opts = DownloadOptions {
            format: AudioFormat::Mp3,
            embed_cover: true,
            ..Default::default()
        };

        let pipeline = PureRustAudioPipeline::new();
        pipeline
            .process_and_tag(
                &raw_mp3,
                &dest_mp3,
                &track,
                &opts,
                Some(&cover),
                Some("Hello MP3"),
            )
            .await
            .unwrap();

        let tagged = Probe::open(&dest_mp3)
            .unwrap()
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap();
        let tag = tagged.primary_tag().expect("id3v2 tag present");
        assert_eq!(tag.title().as_deref(), Some("Starlight Echo"));
        assert_eq!(tag.artist().as_deref(), Some("Nova, Pulse"));
        assert_eq!(tag.track(), Some(3));
        assert_eq!(tag.track_total(), Some(12));
        assert_eq!(tag.disk(), Some(2));
        assert_eq!(tag.get_string(ItemKey::UnsyncLyrics), Some("Hello MP3"));
        assert_eq!(tag.pictures()[0].pic_type(), PictureType::CoverFront);

        // Also test WAV conversion via PureRustAudioPipeline
        let raw_wav = dir.join("raw2.wav");
        let dest_wav = dir.join("converted.wav");
        make_test_wav(&raw_wav);
        let wav_opts = DownloadOptions {
            format: AudioFormat::Wav,
            embed_cover: true,
            ..Default::default()
        };
        pipeline
            .process_and_tag(&raw_wav, &dest_wav, &track, &wav_opts, Some(&cover), None)
            .await
            .unwrap();
        let wav_tagged = Probe::open(&dest_wav)
            .unwrap()
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap();
        let wav_tag = wav_tagged.primary_tag().expect("wav id3v2 tag");
        assert_eq!(wav_tag.title().as_deref(), Some("Starlight Echo"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn flac_transcode_keeps_fixed_block_header_and_decodes_cleanly() {
        let dir = std::env::temp_dir().join(format!("opentunes_pipe_flac_dec_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw_wav = dir.join("raw.wav");
        let dest_flac = dir.join("out.flac");
        make_test_wav(&raw_wav); // 8,820 frames (not divisible by 4096)

        let pipeline = PureRustAudioPipeline::new();
        let opts = DownloadOptions {
            format: AudioFormat::Flac,
            embed_cover: true,
            ..Default::default()
        };
        let cover = make_test_png(300, 300);
        pipeline
            .process_and_tag(&raw_wav, &dest_flac, &rich_track(), &opts, Some(&cover), None)
            .await
            .unwrap();

        let header_bytes = std::fs::read(&dest_flac).unwrap();
        assert_eq!(&header_bytes[..4], b"fLaC");
        assert_eq!(header_bytes[8..10], header_bytes[10..12]);

        let mut dec = SymphoniaOpusSource::open_path(&dest_flac).expect("decode generated flac");
        dec.try_seek(std::time::Duration::from_millis(80)).expect("seek flac");
        let remaining: Vec<f32> = dec.collect();
        assert!(!remaining.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn transcodes_non_opus_wav_to_ogg_opus_via_mousiki_and_tags_roundtrip() {
        let dir = std::env::temp_dir().join(format!("opentunes_pipe_opus_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw_wav = dir.join("raw.wav");
        let dest_opus = dir.join("out.opus");
        make_test_wav(&raw_wav);

        let cover = make_test_png(400, 400);
        let pipeline = PureRustAudioPipeline::new();
        let opts = DownloadOptions {
            format: AudioFormat::Opus,
            embed_cover: true,
            ..Default::default()
        };
        pipeline
            .process_and_tag(
                &raw_wav,
                &dest_opus,
                &rich_track(),
                &opts,
                Some(&cover),
                Some("Line A"),
            )
            .await
            .unwrap();

        assert!(is_ogg_opus_file(&dest_opus));
        let tagged = Probe::open(&dest_opus)
            .unwrap()
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap();
        let tag = tagged.primary_tag().expect("vorbis opus tag");
        assert_eq!(tag.title().as_deref(), Some("Starlight Echo"));
        assert_eq!(tag.pictures().len(), 1);

        let dec = SymphoniaOpusSource::open_path(&dest_opus).expect("decode encoded ogg opus");
        assert_eq!(dec.sample_rate(), 48_000);
        let samples: Vec<f32> = dec.collect();
        assert!(samples.len() > 8_000);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_synthetic_fragmented_dash_mp4(path: &Path) {
        fn mk_box(fourcc: [u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut v = Vec::with_capacity(8 + payload.len());
            v.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            v.extend_from_slice(&fourcc);
            v.extend_from_slice(payload);
            v
        }

        let mut ftyp_pl = Vec::new();
        ftyp_pl.extend_from_slice(b"dash");
        ftyp_pl.extend_from_slice(&0u32.to_be_bytes());
        ftyp_pl.extend_from_slice(b"iso6");
        ftyp_pl.extend_from_slice(b"mp41");
        let ftyp = mk_box(*b"ftyp", &ftyp_pl);

        // Minimal mvhd v0
        let mut mvhd_pl = vec![0u8; 100];
        mvhd_pl[12..16].copy_from_slice(&44_100u32.to_be_bytes());
        let mvhd = mk_box(*b"mvhd", &mvhd_pl);

        // mvex -> trex
        let mut trex_pl = vec![0u8; 24];
        trex_pl[4..8].copy_from_slice(&1u32.to_be_bytes());
        trex_pl[8..12].copy_from_slice(&1u32.to_be_bytes());
        trex_pl[12..16].copy_from_slice(&1024u32.to_be_bytes());
        let mvex = mk_box(*b"mvex", &mk_box(*b"trex", &trex_pl));

        // trak -> tkhd + mdia(mdhd, hdlr, minf(smhd, stbl(stsd, stts, stsc, stco, stsz)))
        let mut tkhd_pl = vec![0u8; 84];
        tkhd_pl[12..16].copy_from_slice(&1u32.to_be_bytes());
        let tkhd = mk_box(*b"tkhd", &tkhd_pl);

        let mut mdhd_pl = vec![0u8; 24];
        mdhd_pl[12..16].copy_from_slice(&44_100u32.to_be_bytes());
        let mdhd = mk_box(*b"mdhd", &mdhd_pl);

        let mut hdlr_pl = vec![0u8; 25];
        hdlr_pl[8..12].copy_from_slice(b"soun");
        let hdlr = mk_box(*b"hdlr", &hdlr_pl);

        // Minimal mp4a stsd entry
        let mut mp4a_pl = vec![0u8; 28];
        mp4a_pl[6..8].copy_from_slice(&1u16.to_be_bytes());
        let mp4a = mk_box(*b"mp4a", &mp4a_pl);
        let mut stsd_pl = vec![0u8; 8];
        stsd_pl[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_pl.extend_from_slice(&mp4a);
        let stsd = mk_box(*b"stsd", &stsd_pl);

        let empty_tbl = [0u8; 8];
        let mut stbl_pl = Vec::new();
        stbl_pl.extend_from_slice(&stsd);
        stbl_pl.extend_from_slice(&mk_box(*b"stts", &empty_tbl));
        stbl_pl.extend_from_slice(&mk_box(*b"stsc", &empty_tbl));
        stbl_pl.extend_from_slice(&mk_box(*b"stco", &empty_tbl));
        stbl_pl.extend_from_slice(&mk_box(*b"stsz", &[0u8; 12]));
        let stbl = mk_box(*b"stbl", &stbl_pl);

        let mut minf_pl = mk_box(*b"smhd", &[0u8; 8]);
        minf_pl.extend_from_slice(&stbl);
        let minf = mk_box(*b"minf", &minf_pl);

        let mut mdia_pl = mdhd;
        mdia_pl.extend_from_slice(&hdlr);
        mdia_pl.extend_from_slice(&minf);
        let mdia = mk_box(*b"mdia", &mdia_pl);

        let mut trak_pl = tkhd;
        trak_pl.extend_from_slice(&mdia);
        let trak = mk_box(*b"trak", &trak_pl);

        let mut moov_pl = mvhd;
        moov_pl.extend_from_slice(&mvex);
        moov_pl.extend_from_slice(&trak);
        let moov = mk_box(*b"moov", &moov_pl);

        let build_frag = |seq: u32, payload: &[u8]| -> Vec<u8> {
            let mfhd = mk_box(*b"mfhd", &[0, 0, 0, 0, (seq >> 24) as u8, (seq >> 16) as u8, (seq >> 8) as u8, seq as u8]);
            // tfhd flags=0x020000 (default_base_is_moof)
            let tfhd = mk_box(*b"tfhd", &[0, 0x02, 0, 0, 0, 0, 0, 1]);
            // trun flags=0x000201 (data_offset + sample_size) with 2 equal chunks of half payload
            let half = (payload.len() / 2) as u32;
            let trun_placeholder = mk_box(
                *b"trun",
                &[
                    0, 0, 0x02, 0x01, 0, 0, 0, 2, 0, 0, 0, 0, // data_offset patched below
                    (half >> 24) as u8, (half >> 16) as u8, (half >> 8) as u8, half as u8,
                    (half >> 24) as u8, (half >> 16) as u8, (half >> 8) as u8, half as u8,
                ],
            );
            let mut traf_pl = tfhd;
            traf_pl.extend_from_slice(&trun_placeholder);
            let traf = mk_box(*b"traf", &traf_pl);
            let mut moof_pl = mfhd;
            moof_pl.extend_from_slice(&traf);
            let mut moof = mk_box(*b"moof", &moof_pl);
            let data_off = (moof.len() + 8) as i32;
            // data_offset is the last 12..8 bytes from moof end
            let off_pos = moof.len() - 12;
            moof[off_pos..off_pos + 4].copy_from_slice(&data_off.to_be_bytes());
            let mut out = moof;
            out.extend_from_slice(&mk_box(*b"mdat", payload));
            out
        };

        let mut full = Vec::new();
        full.extend_from_slice(&ftyp);
        full.extend_from_slice(&moov);
        full.extend_from_slice(&build_frag(1, &[0x21u8; 32]));
        full.extend_from_slice(&build_frag(2, &[0x22u8; 32]));
        std::fs::write(path, full).unwrap();
    }

    #[tokio::test]
    async fn remuxes_fragmented_dash_mp4_to_flat_m4a_and_tags_roundtrip() {
        let dir = std::env::temp_dir().join(format!("opentunes_pipe_m4a_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw_fmp4 = dir.join("raw.m4a");
        let dest_m4a = dir.join("flat.m4a");
        make_synthetic_fragmented_dash_mp4(&raw_fmp4);

        let cover = make_test_png(320, 320);
        let pipeline = PureRustAudioPipeline::new();
        let opts = DownloadOptions {
            format: AudioFormat::M4a,
            embed_cover: true,
            ..Default::default()
        };
        pipeline
            .process_and_tag(
                &raw_fmp4,
                &dest_m4a,
                &rich_track(),
                &opts,
                Some(&cover),
                Some("Synced text"),
            )
            .await
            .unwrap();

        let bytes = std::fs::read(&dest_m4a).unwrap();
        assert_eq!(&bytes[4..12], b"ftypM4A ");
        assert!(
            !bytes.windows(4).any(|w| w == b"moof"),
            "flat remuxed M4A must contain zero moof atoms"
        );

        let tagged = Probe::open(&dest_m4a)
            .unwrap()
            .guess_file_type()
            .unwrap()
            .read()
            .unwrap();
        let tag = tagged.primary_tag().expect("mp4 ilst tag present");
        assert_eq!(tag.title().as_deref(), Some("Starlight Echo"));
        assert_eq!(tag.artist().as_deref(), Some("Nova, Pulse"));
        assert_eq!(tag.get_string(ItemKey::Lyrics), Some("Synced text"));
        assert_eq!(tag.pictures().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
