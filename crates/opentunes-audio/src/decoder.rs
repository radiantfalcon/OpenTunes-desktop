//! Pure-Rust multi-codec audio decoder (`symphonia` 0.5 + `mousiki` Opus + `ogg`) implementing `rodio::Source`.

use mousiki::{Channels as OpusChannels, Decoder as OpusDecoder};
use ogg::PacketReader as OggPacketReader;
use opentunes_model::{AppError, AppResult};
use rodio::source::SeekError;
use rodio::Source;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use parking_lot::Mutex;
use std::time::Duration;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer, SignalSpec};
use symphonia::core::codecs::{Decoder as SymphoniaDecoder, DecoderOptions, CODEC_TYPE_NULL, CODEC_TYPE_OPUS};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{self, Time};

const MAX_DECODE_RETRIES: usize = 8;
const OPUS_SAMPLE_RATE: u32 = 48_000;
const OPUS_MAX_FRAME_SAMPLES: usize = 5760; // 120ms @ 48kHz

/// Lock-free telemetry exposed by `SymphoniaOpusSource` for `PlaybackClockAnchor` synchronization.
#[derive(Debug)]
pub struct DecoderTelemetry {
    sample_rate: u32,
    channels: u16,
    duration_ms: AtomicU64,
    played_samples: AtomicU64,
    position_frames: AtomicU64,
    finished: AtomicBool,
}

impl DecoderTelemetry {
    pub fn new(sample_rate: u32, channels: u16, duration_ms: u64) -> Self {
        Self {
            sample_rate: sample_rate.max(1),
            channels: channels.max(1),
            duration_ms: AtomicU64::new(duration_ms),
            played_samples: AtomicU64::new(0),
            position_frames: AtomicU64::new(0),
            finished: AtomicBool::new(false),
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn duration_ms(&self) -> u64 {
        self.duration_ms.load(Ordering::Acquire)
    }

    pub fn played_samples(&self) -> u64 {
        self.played_samples.load(Ordering::Acquire)
    }

    pub fn position_frames(&self) -> u64 {
        self.position_frames.load(Ordering::Acquire)
    }

    pub fn position_ms(&self) -> u64 {
        let frames = self.position_frames.load(Ordering::Acquire);
        frames.saturating_mul(1000) / u64::from(self.sample_rate)
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
}

fn normalize_probe_extension(hint: Option<&str>) -> Option<&'static str> {
    let raw = hint?.trim().to_ascii_lowercase();
    if raw.contains("webm") || raw.contains("matroska") || raw == "mkv" {
        Some("webm")
    } else if raw.contains("ogg") || raw.contains("vorbis") {
        Some("ogg")
    } else if raw == "opus" {
        Some("ogg")
    } else if raw.contains("mp4") || raw.contains("m4a") || raw.contains("aac") {
        Some("m4a")
    } else if raw.contains("flac") {
        Some("flac")
    } else if raw.contains("wav") || raw.contains("wave") {
        Some("wav")
    } else if raw.contains("mp3") || raw.contains("mpeg") {
        Some("mp3")
    } else {
        None
    }
}

fn parse_opus_head(extra_data: &[u8]) -> Option<(usize, u16)> {
    if extra_data.len() >= 19 && &extra_data[..8] == b"OpusHead" {
        let channels = usize::from(extra_data[9]).max(1);
        let pre_skip = u16::from_le_bytes([extra_data[10], extra_data[11]]);
        return Some((channels, pre_skip));
    }
    None
}

fn symphonia_time_to_duration(time: Time) -> Duration {
    let nanos = (time.frac * 1_000_000_000.0).clamp(0.0, 999_999_999.0).round() as u32;
    Duration::new(time.seconds, nanos)
}

enum SymphoniaPacketDecoder {
    Standard {
        decoder: Box<dyn SymphoniaDecoder>,
        spec: SignalSpec,
    },
    Opus {
        decoder: OpusDecoder,
        channels: usize,
        scratch: Vec<f32>,
        remaining_preskip_frames: usize,
    },
}

struct SymphoniaBackend {
    format: Box<dyn FormatReader>,
    track_id: u32,
    codec: SymphoniaPacketDecoder,
    samples: Vec<f32>,
    offset: usize,
}

struct OggOpusBackend {
    reader: OggPacketReader<Box<dyn MediaSource>>,
    decoder: OpusDecoder,
    channels: usize,
    scratch: Vec<f32>,
    samples: Vec<f32>,
    offset: usize,
    remaining_preskip_frames: usize,
}

enum DecoderBackend {
    Symphonia(SymphoniaBackend),
    OggOpus(OggOpusBackend),
}

/// Pure-Rust `rodio::Source` decoding Symphonia codecs and MKV/WebM/Ogg Opus via `mousiki`.
pub struct SymphoniaOpusSource {
    backend: DecoderBackend,
    telemetry: Arc<DecoderTelemetry>,
    partial_channel_idx: usize,
}

struct SharedSeekMediaSource {
    inner: Arc<Mutex<Box<dyn MediaSource>>>,
    byte_len: Option<u64>,
    seekable: bool,
}

impl Read for SharedSeekMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.lock().read(buf)
    }
}

impl Seek for SharedSeekMediaSource {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.lock().seek(pos)
    }
}

impl MediaSource for SharedSeekMediaSource {
    fn is_seekable(&self) -> bool {
        self.seekable
    }

    fn byte_len(&self) -> Option<u64> {
        self.byte_len
    }
}

/// Patches FLAC `STREAMINFO` `min_block_size` (bytes 8..10) to match `max_block_size`
/// when fixed-blocking FLAC files end with a shorter final audio block (which trips
/// `symphonia-bundle-flac`'s `is_fixed` invariant check during header validation).
struct FlacFixedBlockHeaderShim {
    inner: SharedSeekMediaSource,
    max_blk: [u8; 2],
    pos: u64,
}

impl Read for FlacFixedBlockHeaderShim {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let start_pos = self.pos;
        let n = self.inner.read(buf)?;
        self.pos = start_pos.saturating_add(n as u64);
        if start_pos < 10 && self.pos > 8 {
            for (i, byte) in buf[..n].iter_mut().enumerate() {
                match start_pos.saturating_add(i as u64) {
                    8 => *byte = self.max_blk[0],
                    9 => *byte = self.max_blk[1],
                    _ => {}
                }
            }
        }
        Ok(n)
    }
}

impl Seek for FlacFixedBlockHeaderShim {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let new_pos = self.inner.seek(pos)?;
        self.pos = new_pos;
        Ok(new_pos)
    }
}

impl MediaSource for FlacFixedBlockHeaderShim {
    fn is_seekable(&self) -> bool {
        self.inner.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.inner.byte_len()
    }
}

impl SymphoniaOpusSource {
    /// Opens a `MediaSource` (local file or `ProgressiveRangeReader`) with optional extension/codec hint.
    pub fn open_media_source(
        mut source: Box<dyn MediaSource>,
        extension_hint: Option<&str>,
    ) -> AppResult<Self> {
        let mut hint = Hint::new();
        let norm_ext = normalize_probe_extension(extension_hint);
        if let Some(ext) = norm_ext {
            hint.with_extension(ext);
        }

        let format_opts = FormatOptions {
            enable_gapless: true,
            ..Default::default()
        };

        // Check whether a seekable FLAC stream has mismatched min/max block sizes in STREAMINFO.
        let mismatched_flac_max_blk = if source.is_seekable() && matches!(norm_ext, None | Some("flac")) {
            let mut hdr = [0u8; 12];
            let got = source.read_exact(&mut hdr).is_ok();
            let _ = source.seek(SeekFrom::Start(0));
            if got
                && &hdr[..4] == b"fLaC"
                && (hdr[4] & 0x7F) == 0
                && hdr[8..10] != hdr[10..12]
                && hdr[10..12] != [0, 0]
            {
                Some([hdr[10], hdr[11]])
            } else {
                None
            }
        } else {
            None
        };

        if let Some(max_blk) = mismatched_flac_max_blk {
            let byte_len = source.byte_len();
            let shared = Arc::new(Mutex::new(source));
            let first_src = SharedSeekMediaSource {
                inner: Arc::clone(&shared),
                byte_len,
                seekable: true,
            };
            let mss = MediaSourceStream::new(Box::new(first_src), Default::default());
            match symphonia::default::get_probe().format(&hint, mss, &format_opts, &MetadataOptions::default()) {
                Ok(probed) => return Self::from_symphonia_format(probed.format),
                Err(_) => {
                    let _ = shared.lock().seek(SeekFrom::Start(0));
                    let shim = FlacFixedBlockHeaderShim {
                        inner: SharedSeekMediaSource {
                            inner: shared,
                            byte_len,
                            seekable: true,
                        },
                        max_blk,
                        pos: 0,
                    };
                    let mss2 = MediaSourceStream::new(Box::new(shim), Default::default());
                    let probed2 = symphonia::default::get_probe()
                        .format(&hint, mss2, &format_opts, &MetadataOptions::default())
                        .map_err(|e| AppError::AudioDecode(format!("audio probe failed: {e}")))?;
                    return Self::from_symphonia_format(probed2.format);
                }
            }
        }

        let mss = MediaSourceStream::new(source, Default::default());

        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &format_opts, &MetadataOptions::default())
            .map_err(|e| AppError::AudioDecode(format!("audio probe failed: {e}")))?;

        Self::from_symphonia_format(probed.format)
    }

    /// Opens an Ogg Opus stream directly via `ogg::PacketReader` and `mousiki::Decoder`.
    pub fn open_ogg_opus_direct(source: Box<dyn MediaSource>) -> AppResult<Self> {
        let mut reader = OggPacketReader::new(source);
        let mut channels = 2usize;
        let mut pre_skip = 0usize;
        let mut found_head = false;

        while let Some(packet) = reader
            .read_packet()
            .map_err(|e| AppError::AudioDecode(format!("ogg packet read failed: {e}")))?
        {
            if !found_head {
                if let Some((ch, ps)) = parse_opus_head(&packet.data) {
                    channels = ch;
                    pre_skip = usize::from(ps);
                    found_head = true;
                    continue;
                }
            } else if packet.data.starts_with(b"OpusTags") {
                break;
            } else {
                break;
            }
        }

        if !found_head {
            return Err(AppError::AudioDecode("missing OpusHead packet in Ogg stream".into()));
        }

        let opus_channels = match channels {
            1 => OpusChannels::Mono,
            2 => OpusChannels::Stereo,
            other => {
                return Err(AppError::AudioDecode(format!(
                    "unsupported Opus channel count: {other}"
                )));
            }
        };

        let decoder = OpusDecoder::new(OPUS_SAMPLE_RATE, opus_channels)
            .map_err(|e| AppError::AudioDecode(format!("opus decoder init failed: {e:?}")))?;

        let telemetry = Arc::new(DecoderTelemetry::new(OPUS_SAMPLE_RATE, channels as u16, 0));
        let mut src = Self {
            backend: DecoderBackend::OggOpus(OggOpusBackend {
                reader,
                decoder,
                channels,
                scratch: vec![0.0f32; OPUS_MAX_FRAME_SAMPLES * channels],
                samples: Vec::new(),
                offset: 0,
                remaining_preskip_frames: pre_skip,
            }),
            telemetry,
            partial_channel_idx: 0,
        };

        // Pre-decode first audio packet to confirm stream validity.
        src.decode_next_chunk()?;
        Ok(src)
    }

    /// Opens a local audio file by path, inferring the probe hint from its extension.
    pub fn open_path(path: &Path) -> AppResult<Self> {
        let file = std::fs::File::open(path)?;
        let ext = path.extension().and_then(|e| e.to_str());
        Self::open_media_source(Box::new(file), ext)
    }

    /// Returns shared atomic playback telemetry for `PlaybackClockAnchor`.
    pub fn telemetry(&self) -> Arc<DecoderTelemetry> {
        self.telemetry.clone()
    }

    fn from_symphonia_format(mut format: Box<dyn FormatReader>) -> AppResult<Self> {
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| AppError::AudioDecode("no supported audio track found".into()))?
            .clone();

        let track_id = track.id;
        let duration_ms = track
            .codec_params
            .time_base
            .zip(track.codec_params.n_frames)
            .map(|(tb, frames)| symphonia_time_to_duration(tb.calc_time(frames)).as_millis() as u64)
            .unwrap_or(0);

        if track.codec_params.codec == CODEC_TYPE_OPUS {
            let extra = track.codec_params.extra_data.as_deref().unwrap_or(&[]);
            let parsed_head = parse_opus_head(extra);
            let channels = track
                .codec_params
                .channels
                .map(|c| c.count())
                .or_else(|| parsed_head.map(|(ch, _)| ch))
                .unwrap_or(2);
            let opus_channels = match channels {
                1 => OpusChannels::Mono,
                2 => OpusChannels::Stereo,
                other => {
                    return Err(AppError::AudioDecode(format!(
                        "unsupported Opus channel count: {other}"
                    )));
                }
            };
            let pre_skip = track
                .codec_params
                .delay
                .map(|d| d as usize)
                .or_else(|| parsed_head.map(|(_, ps)| usize::from(ps)))
                .unwrap_or(0);

            let decoder = OpusDecoder::new(OPUS_SAMPLE_RATE, opus_channels)
                .map_err(|e| AppError::AudioDecode(format!("opus init failed: {e:?}")))?;

            let telemetry = Arc::new(DecoderTelemetry::new(
                OPUS_SAMPLE_RATE,
                channels as u16,
                duration_ms,
            ));

            let mut src = Self {
                backend: DecoderBackend::Symphonia(SymphoniaBackend {
                    format,
                    track_id,
                    codec: SymphoniaPacketDecoder::Opus {
                        decoder,
                        channels,
                        scratch: vec![0.0f32; OPUS_MAX_FRAME_SAMPLES * channels],
                        remaining_preskip_frames: pre_skip,
                    },
                    samples: Vec::new(),
                    offset: 0,
                }),
                telemetry,
                partial_channel_idx: 0,
            };
            let _ = src.decode_next_chunk()?;
            return Ok(src);
        }

        let mut decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .map_err(|e| AppError::AudioDecode(format!("unsupported codec: {e}")))?;

        let mut initial_samples = Vec::new();
        let first_spec = decode_first_symphonia_packet(
            &mut format,
            track_id,
            decoder.as_mut(),
            &mut initial_samples,
        )
        .or_else(|e| {
            if let (Some(rate), Some(ch)) =
                (track.codec_params.sample_rate, track.codec_params.channels)
            {
                Ok(SignalSpec::new(rate, ch))
            } else {
                Err(e)
            }
        })?;

        let telemetry = Arc::new(DecoderTelemetry::new(
            first_spec.rate,
            first_spec.channels.count() as u16,
            duration_ms,
        ));

        Ok(Self {
            backend: DecoderBackend::Symphonia(SymphoniaBackend {
                format,
                track_id,
                codec: SymphoniaPacketDecoder::Standard {
                    decoder,
                    spec: first_spec,
                },
                samples: initial_samples,
                offset: 0,
            }),
            telemetry,
            partial_channel_idx: 0,
        })
    }

    fn decode_next_chunk(&mut self) -> AppResult<bool> {
        match &mut self.backend {
            DecoderBackend::Symphonia(b) => decode_symphonia_chunk(b),
            DecoderBackend::OggOpus(o) => decode_ogg_opus_chunk(o),
        }
    }
}

fn copy_audio_buffer_f32(decoded: AudioBufferRef<'_>, out: &mut Vec<f32>) {
    let spec = *decoded.spec();
    let duration = units::Duration::from(decoded.capacity() as u64);
    let mut sample_buf = SampleBuffer::<f32>::new(duration, spec);
    sample_buf.copy_interleaved_ref(decoded);
    out.clear();
    out.extend_from_slice(sample_buf.samples());
}

fn decode_first_symphonia_packet(
    format: &mut Box<dyn FormatReader>,
    track_id: u32,
    decoder: &mut dyn SymphoniaDecoder,
    out: &mut Vec<f32>,
) -> AppResult<SignalSpec> {
    let mut retries = 0usize;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e)) => {
                return Err(AppError::AudioDecode(format!("empty audio stream: {e}")));
            }
            Err(e) => return Err(AppError::AudioDecode(format!("demux error: {e}"))),
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => {
                let spec = *decoded.spec();
                copy_audio_buffer_f32(decoded, out);
                return Ok(spec);
            }
            Err(SymphoniaError::DecodeError(_)) if retries < MAX_DECODE_RETRIES => {
                retries += 1;
            }
            Err(e) => return Err(AppError::AudioDecode(format!("decode error: {e}"))),
        }
    }
}

fn decode_symphonia_chunk(b: &mut SymphoniaBackend) -> AppResult<bool> {
    let mut retries = 0usize;
    b.samples.clear();
    b.offset = 0;

    loop {
        let packet = match b.format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(_)) => return Ok(false),
            Err(SymphoniaError::ResetRequired) => {
                if let SymphoniaPacketDecoder::Standard { decoder, .. } = &mut b.codec {
                    decoder.reset();
                } else if let SymphoniaPacketDecoder::Opus { decoder, .. } = &mut b.codec {
                    let _ = decoder.reset_state();
                }
                continue;
            }
            Err(e) => return Err(AppError::AudioDecode(format!("demux failed: {e}"))),
        };

        if packet.track_id() != b.track_id {
            continue;
        }

        match &mut b.codec {
            SymphoniaPacketDecoder::Standard { decoder, spec } => match decoder.decode(&packet) {
                Ok(decoded) => {
                    *spec = *decoded.spec();
                    copy_audio_buffer_f32(decoded, &mut b.samples);
                    if b.samples.is_empty() {
                        continue;
                    }
                    return Ok(true);
                }
                Err(SymphoniaError::DecodeError(_)) if retries < MAX_DECODE_RETRIES => {
                    retries += 1;
                }
                Err(e) => return Err(AppError::AudioDecode(format!("codec decode failed: {e}"))),
            },
            SymphoniaPacketDecoder::Opus {
                decoder,
                channels,
                scratch,
                remaining_preskip_frames,
            } => {
                let payload = packet.buf();
                if payload.starts_with(b"OpusHead") || payload.starts_with(b"OpusTags") {
                    continue;
                }
                match decoder.decode_float(payload, scratch, false) {
                    Ok(frames_decoded) => {
                        let ch = *channels;
                        let mut start_frame = 0usize;
                        let mut end_frame = frames_decoded;

                        if packet.trim_start > 0 {
                            let skip = (packet.trim_start as usize).min(end_frame);
                            start_frame += skip;
                            *remaining_preskip_frames =
                                remaining_preskip_frames.saturating_sub(skip);
                        } else if packet.ts == 0 && *remaining_preskip_frames > 0 {
                            let skip = (*remaining_preskip_frames).min(end_frame);
                            start_frame += skip;
                            *remaining_preskip_frames -= skip;
                        }

                        if packet.trim_end > 0 {
                            let trim = (packet.trim_end as usize).min(end_frame - start_frame);
                            end_frame -= trim;
                        }

                        if end_frame <= start_frame {
                            continue;
                        }

                        b.samples
                            .extend_from_slice(&scratch[start_frame * ch..end_frame * ch]);
                        return Ok(true);
                    }
                    Err(_) if retries < MAX_DECODE_RETRIES => {
                        retries += 1;
                    }
                    Err(e) => {
                        return Err(AppError::AudioDecode(format!("opus decode failed: {e:?}")));
                    }
                }
            }
        }
    }
}

fn decode_ogg_opus_chunk(o: &mut OggOpusBackend) -> AppResult<bool> {
    o.samples.clear();
    o.offset = 0;

    while let Some(packet) = o
        .reader
        .read_packet()
        .map_err(|e| AppError::AudioDecode(format!("ogg packet read failed: {e}")))?
    {
        if packet.data.starts_with(b"OpusHead") || packet.data.starts_with(b"OpusTags") {
            continue;
        }
        let frames_decoded = o
            .decoder
            .decode_float(&packet.data, &mut o.scratch, false)
            .map_err(|e| AppError::AudioDecode(format!("ogg opus decode failed: {e:?}")))?;
        let skip = o.remaining_preskip_frames.min(frames_decoded);
        o.remaining_preskip_frames -= skip;
        if frames_decoded > skip {
            o.samples
                .extend_from_slice(&o.scratch[skip * o.channels..frames_decoded * o.channels]);
            return Ok(true);
        }
    }

    Ok(false)
}

impl Iterator for SymphoniaOpusSource {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let sample = match &mut self.backend {
                DecoderBackend::Symphonia(b) => {
                    if b.offset < b.samples.len() {
                        let s = b.samples[b.offset];
                        b.offset += 1;
                        Some(s)
                    } else {
                        None
                    }
                }
                DecoderBackend::OggOpus(o) => {
                    if o.offset < o.samples.len() {
                        let s = o.samples[o.offset];
                        o.offset += 1;
                        Some(s)
                    } else {
                        None
                    }
                }
            };

            if let Some(s) = sample {
                self.telemetry.played_samples.fetch_add(1, Ordering::Relaxed);
                self.partial_channel_idx += 1;
                if self.partial_channel_idx >= usize::from(self.telemetry.channels()) {
                    self.partial_channel_idx = 0;
                    self.telemetry.position_frames.fetch_add(1, Ordering::Relaxed);
                }
                return Some(s);
            }

            match self.decode_next_chunk() {
                Ok(true) => continue,
                Ok(false) | Err(_) => {
                    self.telemetry.finished.store(true, Ordering::Release);
                    return None;
                }
            }
        }
    }
}

impl Source for SymphoniaOpusSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        self.telemetry.channels()
    }

    fn sample_rate(&self) -> u32 {
        self.telemetry.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        let ms = self.telemetry.duration_ms();
        if ms > 0 {
            Some(Duration::from_millis(ms))
        } else {
            None
        }
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        let clamped_pos = match self.total_duration() {
            Some(dur) if pos >= dur => dur.saturating_sub(Duration::from_millis(1)),
            _ => pos,
        };

        let sample_rate = self.telemetry.sample_rate();
        let channels = usize::from(self.telemetry.channels());
        let target_frames = ((clamped_pos.as_secs_f64()) * f64::from(sample_rate)).round() as u64;

        match &mut self.backend {
            DecoderBackend::Symphonia(b) => {
                let time = Time::from(clamped_pos.as_secs_f64());
                let seek_res = b
                    .format
                    .seek(
                        SeekMode::Accurate,
                        SeekTo::Time {
                            time,
                            track_id: Some(b.track_id),
                        },
                    )
                    .map_err(|e| SeekError::Other(Box::new(e)))?;

                match &mut b.codec {
                    SymphoniaPacketDecoder::Standard { decoder, .. } => decoder.reset(),
                    SymphoniaPacketDecoder::Opus {
                        decoder,
                        remaining_preskip_frames,
                        ..
                    } => {
                        let _ = decoder.reset_state();
                        *remaining_preskip_frames = 0;
                    }
                }

                b.samples.clear();
                b.offset = 0;

                let time_base = b
                    .format
                    .tracks()
                    .iter()
                    .find(|t| t.id == b.track_id)
                    .and_then(|t| t.codec_params.time_base);
                let ts_delta = seek_res.required_ts.saturating_sub(seek_res.actual_ts);
                let mut to_skip_frames = if let Some(tb) = time_base {
                    let delta_time = tb.calc_time(ts_delta);
                    let secs = delta_time.seconds as f64 + delta_time.frac;
                    (secs * f64::from(sample_rate)).round().max(0.0) as u64
                } else {
                    ts_delta
                };
                loop {
                    if !decode_symphonia_chunk(b)
                        .map_err(|e| SeekError::Other(Box::new(std::io::Error::other(e.to_string()))))?
                    {
                        break;
                    }
                    let chunk_frames = (b.samples.len() / channels) as u64;
                    if chunk_frames > to_skip_frames {
                        b.offset = (to_skip_frames as usize) * channels;
                        break;
                    }
                    to_skip_frames -= chunk_frames;
                }

                self.partial_channel_idx = 0;
                self.telemetry
                    .position_frames
                    .store(target_frames, Ordering::Release);
                self.telemetry.finished.store(false, Ordering::Release);
                Ok(())
            }
            DecoderBackend::OggOpus(o) => {
                if clamped_pos.is_zero() {
                    o.reader
                        .seek_bytes(SeekFrom::Start(0))
                        .map_err(|e| SeekError::Other(Box::new(e)))?;
                    let _ = o.decoder.reset_state();
                    o.samples.clear();
                    o.offset = 0;
                    self.partial_channel_idx = 0;
                    self.telemetry.position_frames.store(0, Ordering::Release);
                    self.telemetry.finished.store(false, Ordering::Release);
                    Ok(())
                } else {
                    Err(SeekError::NotSupported {
                        underlying_source: "OggOpusBackend",
                    })
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mousiki::{Application, Channels as OpusChannels, Encoder as OpusEncoder};
    use ogg::{PacketWriteEndInfo, PacketWriter};
    use std::io::Cursor;

    fn build_wav_bytes(sample_rate: u32, channels: u16, frames: usize) -> Vec<u8> {
        let bits_per_sample = 16u16;
        let block_align = channels * (bits_per_sample / 8);
        let byte_rate = sample_rate * u32::from(block_align);
        let data_len = (frames * usize::from(block_align)) as u32;
        let mut out = Vec::with_capacity(44 + data_len as usize);

        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());

        for frame in 0..frames {
            let t = frame as f32 / sample_rate as f32;
            let sample = ((t * 440.0 * std::f32::consts::TAU).sin() * 12_000.0) as i16;
            for _ in 0..channels {
                out.extend_from_slice(&sample.to_le_bytes());
            }
        }
        out
    }

    fn build_opus_head(channels: u8, pre_skip: u16) -> Vec<u8> {
        let mut head = Vec::with_capacity(19);
        head.extend_from_slice(b"OpusHead");
        head.push(1);
        head.push(channels);
        head.extend_from_slice(&pre_skip.to_le_bytes());
        head.extend_from_slice(&48_000u32.to_le_bytes());
        head.extend_from_slice(&0u16.to_le_bytes());
        head.push(0);
        head
    }

    fn encode_opus_packets(frame_count: usize) -> Vec<Vec<u8>> {
        let mut encoder =
            OpusEncoder::new(48_000, OpusChannels::Stereo, Application::Audio).expect("opus enc");
        let frame_size = 960usize; // 20ms at 48kHz
        let mut packets = Vec::with_capacity(frame_count);
        let mut pcm = vec![0i16; frame_size * 2];
        let mut out_buf = vec![0u8; 4000];

        for idx in 0..frame_count {
            for i in 0..frame_size {
                let sample_idx = idx * frame_size + i;
                let val = (((sample_idx as f32 / 48_000.0) * 440.0 * std::f32::consts::TAU).sin()
                    * 10_000.0) as i16;
                pcm[i * 2] = val;
                pcm[i * 2 + 1] = val;
            }
            let len = encoder.encode(&pcm, &mut out_buf).expect("encode opus");
            packets.push(out_buf[..len].to_vec());
        }
        packets
    }

    fn build_ogg_opus_bytes(packet_count: usize, pre_skip: u16) -> Vec<u8> {
        let packets = encode_opus_packets(packet_count);
        let mut buf = Cursor::new(Vec::new());
        let mut writer = PacketWriter::new(&mut buf);
        let serial = 0x1234_5678u32;

        writer
            .write_packet(build_opus_head(2, pre_skip), serial, PacketWriteEndInfo::EndPage, 0)
            .expect("write head");

        let mut tags = Vec::new();
        tags.extend_from_slice(b"OpusTags");
        tags.extend_from_slice(&9u32.to_le_bytes());
        tags.extend_from_slice(b"OpenTunes");
        tags.extend_from_slice(&0u32.to_le_bytes());
        writer
            .write_packet(tags, serial, PacketWriteEndInfo::EndPage, 0)
            .expect("write tags");

        let mut granule = 0u64;
        for (i, pkt) in packets.into_iter().enumerate() {
            granule += 960;
            let end_info = if i + 1 == packet_count {
                PacketWriteEndInfo::EndStream
            } else {
                PacketWriteEndInfo::NormalPacket
            };
            writer
                .write_packet(pkt, serial, end_info, granule)
                .expect("write audio");
        }

        buf.into_inner()
    }

    fn ebml_vint_size(len: usize) -> Vec<u8> {
        if len < 127 {
            vec![0x80 | (len as u8)]
        } else if len < 16_383 {
            let v = 0x4000u16 | (len as u16);
            v.to_be_bytes().to_vec()
        } else {
            let v = 0x2000_0000u32 | (len as u32);
            v.to_be_bytes().to_vec()
        }
    }

    fn ebml_elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::from(id);
        out.extend_from_slice(&ebml_vint_size(payload.len()));
        out.extend_from_slice(payload);
        out
    }

    fn build_webm_opus_bytes(packet_count: usize) -> Vec<u8> {
        let packets = encode_opus_packets(packet_count);
        let mut ebml_body = Vec::new();
        ebml_body.extend_from_slice(&ebml_elem(&[0x42, 0x86], &[1]));
        ebml_body.extend_from_slice(&ebml_elem(&[0x42, 0xF7], &[1]));
        ebml_body.extend_from_slice(&ebml_elem(&[0x42, 0xF2], &[4]));
        ebml_body.extend_from_slice(&ebml_elem(&[0x42, 0xF3], &[8]));
        ebml_body.extend_from_slice(&ebml_elem(&[0x42, 0x82], b"webm"));
        ebml_body.extend_from_slice(&ebml_elem(&[0x42, 0x87], &[2]));
        ebml_body.extend_from_slice(&ebml_elem(&[0x42, 0x85], &[2]));
        let ebml_header = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_body);

        let mut info_body = Vec::new();
        info_body.extend_from_slice(&ebml_elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes()));
        info_body.extend_from_slice(&ebml_elem(&[0x44, 0x89], &((packet_count as f64) * 20.0).to_be_bytes()));
        let info = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &info_body);

        let mut audio_body = Vec::new();
        audio_body.extend_from_slice(&ebml_elem(&[0xB5], &48_000.0f64.to_be_bytes()));
        audio_body.extend_from_slice(&ebml_elem(&[0x9F], &[2]));
        let audio = ebml_elem(&[0xE1], &audio_body);

        let mut track_entry_body = Vec::new();
        track_entry_body.extend_from_slice(&ebml_elem(&[0xD7], &[1]));
        track_entry_body.extend_from_slice(&ebml_elem(&[0x73, 0xC5], &[1]));
        track_entry_body.extend_from_slice(&ebml_elem(&[0x83], &[2]));
        track_entry_body.extend_from_slice(&ebml_elem(&[0x23, 0xE3, 0x83], &20_000_000u32.to_be_bytes()));
        track_entry_body.extend_from_slice(&ebml_elem(&[0x86], b"A_OPUS"));
        track_entry_body.extend_from_slice(&ebml_elem(&[0x63, 0xA2], &build_opus_head(2, 0)));
        track_entry_body.extend_from_slice(&audio);
        let tracks = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &ebml_elem(&[0xAE], &track_entry_body));

        let mut cluster_body = Vec::new();
        cluster_body.extend_from_slice(&ebml_elem(&[0xE7], &[0]));
        for (i, pkt) in packets.into_iter().enumerate() {
            let rel_ts = ((i * 20) as i16).to_be_bytes();
            let mut sb = Vec::with_capacity(4 + pkt.len());
            sb.push(0x81); // track number 1
            sb.extend_from_slice(&rel_ts);
            sb.push(0x80); // keyframe flag
            sb.extend_from_slice(&pkt);
            cluster_body.extend_from_slice(&ebml_elem(&[0xA3], &sb));
        }
        let cluster = ebml_elem(&[0x1F, 0x43, 0xB6, 0x75], &cluster_body);

        let mut segment_body = Vec::new();
        segment_body.extend_from_slice(&info);
        segment_body.extend_from_slice(&tracks);
        segment_body.extend_from_slice(&cluster);
        let segment = ebml_elem(&[0x18, 0x53, 0x80, 0x67], &segment_body);

        let mut out = Vec::new();
        out.extend_from_slice(&ebml_header);
        out.extend_from_slice(&segment);
        out
    }

    #[test]
    fn decodes_wav_tracks_and_tracks_atomic_played_samples_and_seek() {
        let wav = build_wav_bytes(44_100, 2, 44_100); // 1 second stereo
        let mut source = SymphoniaOpusSource::open_media_source(Box::new(Cursor::new(wav)), Some("wav"))
            .expect("open wav");
        let telemetry = source.telemetry();
        assert_eq!(source.sample_rate(), 44_100);
        assert_eq!(source.channels(), 2);
        assert_eq!(source.total_duration(), Some(Duration::from_millis(1000)));
        assert_eq!(telemetry.duration_ms(), 1000);

        let first_half: Vec<f32> = source.by_ref().take(44_100).collect(); // 0.5s * 2ch = 44100 samples
        assert_eq!(first_half.len(), 44_100);
        assert_eq!(telemetry.played_samples(), 44_100);
        assert!(telemetry.position_ms() >= 490 && telemetry.position_ms() <= 510);

        source.try_seek(Duration::from_millis(250)).expect("seek wav");
        assert!(telemetry.position_ms() >= 240 && telemetry.position_ms() <= 260);
    }

    #[test]
    fn decodes_ogg_opus_via_mousiki_with_accurate_duration_and_preskip() {
        let ogg = build_ogg_opus_bytes(15, 312); // 15 * 20ms = 300ms minus 312 pre-skip
        let source = SymphoniaOpusSource::open_media_source(Box::new(Cursor::new(ogg)), Some("ogg"))
            .expect("open ogg opus");
        let telemetry = source.telemetry();
        assert_eq!(source.sample_rate(), 48_000);
        assert_eq!(source.channels(), 2);
        assert!(telemetry.duration_ms() >= 280 && telemetry.duration_ms() <= 310);

        let samples: Vec<f32> = source.collect();
        // 15 * 960 - 312 = 14088 frames * 2 channels = 28176 samples
        assert!(samples.len() >= 27_000 && samples.len() <= 29_000);
        assert!(telemetry.is_finished());
        assert!(samples.iter().any(|&s| s.abs() > 0.01));
    }

    #[test]
    fn decodes_mkv_webm_opus_packets_via_mousiki() {
        let webm = build_webm_opus_bytes(10); // 10 * 20ms = 200ms
        let source = SymphoniaOpusSource::open_media_source(Box::new(Cursor::new(webm)), Some("webm"))
            .expect("open webm opus");
        let telemetry = source.telemetry();
        assert_eq!(source.sample_rate(), 48_000);
        assert_eq!(source.channels(), 2);
        assert_eq!(telemetry.duration_ms(), 200);

        let samples: Vec<f32> = source.collect();
        assert_eq!(samples.len(), 10 * 960 * 2);
        assert!(telemetry.is_finished());
        assert!(samples.iter().any(|&s| s.abs() > 0.01));
    }

    #[test]
    fn ogg_opus_direct_and_file_open_and_seek_work() {
        let ogg = build_ogg_opus_bytes(20, 312); // ~400ms
        let direct =
            SymphoniaOpusSource::open_ogg_opus_direct(Box::new(Cursor::new(ogg.clone())))
                .expect("direct ogg opus");
        assert_eq!(direct.sample_rate(), 48_000);
        assert_eq!(direct.channels(), 2);
        let direct_samples: Vec<f32> = direct.collect();
        assert!(direct_samples.len() > 30_000);

        // Test Symphonia Ogg Opus seek + open_path from temp file.
        let dir = std::env::temp_dir().join(format!("opentunes_decoder_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let ogg_path = dir.join("test.ogg");
        std::fs::write(&ogg_path, &ogg).expect("write ogg");

        let mut from_disk = SymphoniaOpusSource::open_path(&ogg_path).expect("open_path");
        from_disk.try_seek(Duration::from_millis(120)).expect("seek ogg");
        assert!(from_disk.telemetry().position_ms() >= 110);
        let remaining: Vec<f32> = from_disk.collect();
        assert!(!remaining.is_empty());

        let _ = std::fs::remove_file(&ogg_path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn seeks_accurately_with_non_sample_rate_time_base_in_webm_opus() {
        // 20 packets * 20ms = 400ms total in WebM (1/1000 ms time base, 48kHz Opus output).
        let webm = build_webm_opus_bytes(20);
        let mut source =
            SymphoniaOpusSource::open_media_source(Box::new(Cursor::new(webm)), Some("webm"))
                .expect("open webm");
        assert_eq!(source.sample_rate(), 48_000);
        assert_eq!(source.channels(), 2);

        // Seek to 250ms (mid-packet: packet at 240ms covers 240..260ms, leaving 10ms = 480 frames to trim).
        // Remaining 150ms = 7200 frames * 2 channels = 14400 samples.
        source
            .try_seek(Duration::from_millis(250))
            .expect("seek webm opus");
        let remaining: Vec<f32> = source.collect();
        assert_eq!(
            remaining.len(),
            14_400,
            "10ms time-base delta must trim 480 frames (960 samples) leaving 150ms (14400 samples), got {}",
            remaining.len()
        );
    }
}
