//! Time-aligned studio views of PCM audio (`Wave`) and Standard MIDI files (`Score`).
use super::{design, theme};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui,
};
use std::{
    collections::{BTreeMap, VecDeque},
    io::Read,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

static NEXT_SOUND_ID: AtomicU64 = AtomicU64::new(1);

const MAX_DISPLAY_CHANNELS: usize = 4;
const WAVE_BUCKETS: usize = 2400;
const FFT_SIZE: usize = 4096;
const MAX_SPEC_WINDOWS: usize = 8;
const SPECTRUM_BINS: usize = 64;
const SPEC_FLOOR_DB: f32 = -80.0;

fn next_sound_id() -> u64 {
    NEXT_SOUND_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug)]
struct TimeViewportState {
    zoom: f32,
    pan: f32,
}

impl Default for TimeViewportState {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: 0.0,
        }
    }
}

impl TimeViewportState {
    fn clamp(&mut self, max_zoom: f32) {
        if !self.zoom.is_finite() {
            self.zoom = 1.0;
        }
        self.zoom = self.zoom.clamp(1.0_f32, max_zoom);
        let max_pan = (1.0_f32 - 1.0_f32 / self.zoom).max(0.0_f32);
        if !self.pan.is_finite() {
            self.pan = 0.0;
        }
        self.pan = self.pan.clamp(0.0_f32, max_pan);
    }

    fn reset(&mut self) {
        self.zoom = 1.0;
        self.pan = 0.0;
    }

    fn zoom_around(&mut self, factor: f32, cursor_frac: f32, max_zoom: f32) {
        let prev = self.zoom;
        let next = (prev * factor).clamp(1.0_f32, max_zoom);
        let anchor_u = self.pan + cursor_frac.clamp(0.0_f32, 1.0_f32) / prev;
        self.zoom = next;
        self.pan = anchor_u - cursor_frac.clamp(0.0_f32, 1.0_f32) / next;
        self.clamp(max_zoom);
    }

    fn span(&self) -> (f32, f32) {
        let start = self.pan;
        let end = (self.pan + 1.0_f32 / self.zoom).min(1.0_f32);
        (start, end)
    }
}

// ---------------------------------------------------------------------------
// Wave (Multi-channel PCM WAV Audio + FFT Spectrum Analyzer)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct SpectrumBin {
    freq_lo: f32,
    freq_hi: f32,
    db: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct WaveMeshKey {
    u0_bits: u32,
    u1_bits: u32,
    plot_bits: [u32; 4],
    dark: bool,
    accent_rgba: [u8; 4],
}

struct CachedWaveMeshes {
    key: WaveMeshKey,
    peak_mesh: Arc<egui::Mesh>,
    rms_mesh: Arc<egui::Mesh>,
}

pub(super) struct Wave {
    id: u64,
    channel_peaks: Vec<Vec<(f32, f32)>>,
    channel_rms: Vec<Vec<f32>>,
    channel_peak_abs: Vec<f32>,
    spectrum: Vec<SpectrumBin>,
    spec_f_min: f32,
    spec_f_max: f32,
    spec_peak: Option<(f32, f32)>,
    duration: f64,
    total_frames: u64,
    channels: u16,
    rate: u32,
    bits_per_sample: u16,
    is_float: bool,
    peak_abs: f32,
    rms: f32,
    decoded_truncated: bool,
    source_meta: Option<crate::desktop::renderers::plugins::AudioSourceMeta>,
    mesh_cache: Mutex<Option<CachedWaveMeshes>>,
}

impl Wave {
    pub fn read(
        reader: impl Read,
        cancel: &super::native_preview::Cancellation,
    ) -> Result<Self, String> {
        let mut wav = hound::WavReader::new(reader).map_err(|e| e.to_string())?;
        let spec = wav.spec();
        let channels = usize::from(spec.channels).max(1);
        let stored_channels = channels.min(MAX_DISPLAY_CHANNELS);
        let total_frames = u64::from(wav.duration());
        let buckets = WAVE_BUCKETS.min((total_frames as usize).max(1));

        let mut channel_peaks: Vec<Vec<(f32, f32)>> =
            vec![vec![(0.0_f32, 0.0_f32); buckets]; stored_channels];
        let mut channel_sum_sq: Vec<Vec<f64>> = vec![vec![0.0_f64; buckets]; stored_channels];
        let mut channel_counts: Vec<Vec<u32>> = vec![vec![0_u32; buckets]; stored_channels];
        let mut channel_peak_abs: Vec<f32> = vec![0.0_f32; stored_channels];
        let mut global_peak = 0.0_f32;
        let mut sum_sq = 0.0_f64;
        let mut sample_count = 0u64;
        let mut observed_frames = 0u64;

        // Plan up to 8 evenly-spaced disjoint FFT windows across the track so spectrum
        // reflects the full recording in a single streaming pass without holding raw PCM.
        let win_starts: Vec<u64> = if spec.sample_rate >= 40 {
            if total_frames <= FFT_SIZE as u64 {
                vec![0]
            } else {
                let n_win = ((total_frames / FFT_SIZE as u64) as usize).clamp(1, MAX_SPEC_WINDOWS);
                let span = total_frames.saturating_sub(FFT_SIZE as u64);
                (0..n_win)
                    .map(|w| {
                        if n_win == 1 {
                            0
                        } else {
                            (w as u64).saturating_mul(span) / (n_win as u64 - 1)
                        }
                    })
                    .collect()
            }
        } else {
            Vec::new()
        };
        let mut spec_windows: Vec<Vec<f32>> = vec![vec![0.0_f32; FFT_SIZE]; win_starts.len()];
        let mut spec_win_lens: Vec<usize> = vec![0usize; win_starts.len()];
        let mut cur_win = 0usize;
        let inv_channels = 1.0_f32 / channels as f32;

        let mut record = |i: usize, raw_v: f32| -> Result<(), String> {
            if i.is_multiple_of(16384) && cancel.is_cancelled() {
                return Err("Preview cancelled.".to_owned());
            }
            let v = if raw_v.is_finite() {
                raw_v.clamp(-1.0_f32, 1.0_f32)
            } else {
                0.0_f32
            };
            let abs = v.abs();
            if abs > global_peak {
                global_peak = abs;
            }
            sum_sq += f64::from(v) * f64::from(v);
            sample_count += 1;

            let frame_idx = (i / channels) as u64;
            let ch = i % channels;
            observed_frames = observed_frames.max(frame_idx + 1);
            if ch < stored_channels {
                if abs > channel_peak_abs[ch] {
                    channel_peak_abs[ch] = abs;
                }
                let denom = total_frames.max(1);
                let idx = ((frame_idx.saturating_mul(buckets as u64)) / denom) as usize;
                let b = idx.min(buckets - 1);
                let slot = &mut channel_peaks[ch][b];
                slot.0 = slot.0.min(v);
                slot.1 = slot.1.max(v);
                channel_sum_sq[ch][b] += f64::from(v) * f64::from(v);
                channel_counts[ch][b] = channel_counts[ch][b].saturating_add(1);
            }

            // Capture mono downmix into the active disjoint FFT window (if any).
            while cur_win < win_starts.len()
                && frame_idx >= win_starts[cur_win].saturating_add(FFT_SIZE as u64)
            {
                cur_win += 1;
            }
            if cur_win < win_starts.len() {
                let start = win_starts[cur_win];
                if frame_idx >= start {
                    let off = (frame_idx - start) as usize;
                    if off < FFT_SIZE {
                        spec_windows[cur_win][off] += v * inv_channels;
                        if ch == 0 {
                            spec_win_lens[cur_win] = spec_win_lens[cur_win].max(off + 1);
                        }
                    }
                }
            }
            Ok(())
        };

        let is_float = spec.sample_format == hound::SampleFormat::Float;
        if is_float {
            for (i, value) in wav.samples::<f32>().enumerate() {
                record(i, value.map_err(|e| e.to_string())?)?;
            }
        } else {
            let shift = spec.bits_per_sample.saturating_sub(1).min(31);
            let scale = (1_i64 << shift) as f32;
            for (i, value) in wav.samples::<i32>().enumerate() {
                record(i, value.map_err(|e| e.to_string())? as f32 / scale)?;
            }
        }

        let frames = if total_frames > 0 {
            total_frames
        } else {
            observed_frames
        };
        let duration = if spec.sample_rate > 0 {
            frames as f64 / f64::from(spec.sample_rate)
        } else {
            0.0
        };
        let rms = if sample_count > 0 {
            (sum_sq / sample_count as f64).sqrt() as f32
        } else {
            0.0_f32
        };

        let channel_rms: Vec<Vec<f32>> = channel_sum_sq
            .into_iter()
            .zip(channel_counts)
            .map(|(sq, cnt)| {
                sq.into_iter()
                    .zip(cnt)
                    .map(|(s, c)| {
                        if c > 0 {
                            (s / f64::from(c)).sqrt().min(1.0) as f32
                        } else {
                            0.0_f32
                        }
                    })
                    .collect()
            })
            .collect();

        let (spectrum, spec_f_min, spec_f_max, spec_peak) =
            compute_log_spectrum(&spec_windows, &spec_win_lens, spec.sample_rate, &|| {
                cancel.is_cancelled()
            })?;

        Ok(Self {
            id: next_sound_id(),
            channel_peaks,
            channel_rms,
            channel_peak_abs,
            spectrum,
            spec_f_min,
            spec_f_max,
            spec_peak,
            duration,
            total_frames: frames,
            channels: spec.channels,
            rate: spec.sample_rate,
            bits_per_sample: spec.bits_per_sample,
            is_float,
            peak_abs: global_peak,
            rms,
            decoded_truncated: false,
            source_meta: None,
            mesh_cache: Mutex::new(None),
        })
    }

    /// Stream interleaved signed 16-bit little-endian (`s16le`) PCM frames from an
    /// external decoder (such as `ffmpeg`) into a bounded-memory multi-channel waveform
    /// and 64-bin FFT spectrum analyzer.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn from_pcm_reader(
        reader: &mut dyn Read,
        decode_rate: u32,
        decode_channels: u16,
        estimated_frames: u64,
        source_meta: Option<crate::desktop::renderers::plugins::AudioSourceMeta>,
        is_cancelled: &dyn Fn() -> bool,
        was_capped: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        const PYRAMID_CAP: usize = WAVE_BUCKETS * 2;

        let channels = usize::from(decode_channels).max(1);
        let stored_channels = channels.min(MAX_DISPLAY_CHANNELS);
        let frame_bytes = channels.saturating_mul(2);
        if frame_bytes == 0 {
            return Err("Invalid PCM channel layout.".to_owned());
        }

        let mut frames_per_bucket: u64 = 1;
        let mut raw_peaks: Vec<Vec<(f32, f32)>> =
            vec![vec![(0.0_f32, 0.0_f32); PYRAMID_CAP]; stored_channels];
        let mut raw_sum_sq: Vec<Vec<f64>> = vec![vec![0.0_f64; PYRAMID_CAP]; stored_channels];
        let mut raw_counts: Vec<Vec<u64>> = vec![vec![0_u64; PYRAMID_CAP]; stored_channels];
        let mut used_buckets: usize = 0;

        let mut channel_peak_abs: Vec<f32> = vec![0.0_f32; stored_channels];
        let mut global_peak = 0.0_f32;
        let mut sum_sq = 0.0_f64;
        let mut sample_count = 0u64;
        let mut frame_idx = 0u64;

        let win_starts: Vec<u64> = if decode_rate >= 40 {
            if estimated_frames == 0 {
                [0u64, 2, 6, 16, 40, 100, 240, 600]
                    .into_iter()
                    .map(|m| m.saturating_mul(FFT_SIZE as u64))
                    .collect()
            } else if estimated_frames <= FFT_SIZE as u64 {
                vec![0]
            } else {
                let n_win =
                    ((estimated_frames / FFT_SIZE as u64) as usize).clamp(1, MAX_SPEC_WINDOWS);
                let span = estimated_frames.saturating_sub(FFT_SIZE as u64);
                (0..n_win)
                    .map(|w| {
                        if n_win == 1 {
                            0
                        } else {
                            (w as u64).saturating_mul(span) / (n_win as u64 - 1)
                        }
                    })
                    .collect()
            }
        } else {
            Vec::new()
        };
        let mut spec_windows: Vec<Vec<f32>> = vec![vec![0.0_f32; FFT_SIZE]; win_starts.len()];
        let mut spec_win_lens: Vec<usize> = vec![0usize; win_starts.len()];
        let mut cur_win = 0usize;
        let inv_channels = 1.0_f32 / channels as f32;

        {
            let mut process_frame = |frame_slice: &[u8]| {
                while (frame_idx / frames_per_bucket) >= PYRAMID_CAP as u64 {
                    for ch in 0..stored_channels {
                        for i in 0..WAVE_BUCKETS {
                            let a = i * 2;
                            let b = a + 1;
                            let ca = raw_counts[ch][a];
                            let cb = raw_counts[ch][b];
                            raw_peaks[ch][i] = match (ca > 0, cb > 0) {
                                (true, true) => (
                                    raw_peaks[ch][a].0.min(raw_peaks[ch][b].0),
                                    raw_peaks[ch][a].1.max(raw_peaks[ch][b].1),
                                ),
                                (true, false) => raw_peaks[ch][a],
                                (false, true) => raw_peaks[ch][b],
                                (false, false) => (0.0_f32, 0.0_f32),
                            };
                            raw_sum_sq[ch][i] = raw_sum_sq[ch][a] + raw_sum_sq[ch][b];
                            raw_counts[ch][i] = ca.saturating_add(cb);
                        }
                        for i in WAVE_BUCKETS..PYRAMID_CAP {
                            raw_peaks[ch][i] = (0.0_f32, 0.0_f32);
                            raw_sum_sq[ch][i] = 0.0_f64;
                            raw_counts[ch][i] = 0;
                        }
                    }
                    frames_per_bucket = frames_per_bucket.saturating_mul(2);
                    used_buckets = used_buckets.div_ceil(2).min(WAVE_BUCKETS);
                }

                let b = (frame_idx / frames_per_bucket) as usize;
                used_buckets = used_buckets.max(b + 1);

                while cur_win < win_starts.len()
                    && frame_idx >= win_starts[cur_win].saturating_add(FFT_SIZE as u64)
                {
                    cur_win += 1;
                }
                let spec_slot = if cur_win < win_starts.len() && frame_idx >= win_starts[cur_win] {
                    let off = (frame_idx - win_starts[cur_win]) as usize;
                    (off < FFT_SIZE).then_some((cur_win, off))
                } else {
                    None
                };

                let mut mono_sum = 0.0_f32;
                for ch in 0..channels {
                    let raw = i16::from_le_bytes([frame_slice[ch * 2], frame_slice[ch * 2 + 1]]);
                    let v = (f32::from(raw) / 32768.0_f32).clamp(-1.0_f32, 1.0_f32);
                    let abs = v.abs();
                    if abs > global_peak {
                        global_peak = abs;
                    }
                    sum_sq += f64::from(v) * f64::from(v);
                    sample_count += 1;
                    mono_sum += v;

                    if ch < stored_channels {
                        if abs > channel_peak_abs[ch] {
                            channel_peak_abs[ch] = abs;
                        }
                        let slot = &mut raw_peaks[ch][b];
                        slot.0 = slot.0.min(v);
                        slot.1 = slot.1.max(v);
                        raw_sum_sq[ch][b] += f64::from(v) * f64::from(v);
                        raw_counts[ch][b] = raw_counts[ch][b].saturating_add(1);
                    }
                }

                if let Some((w, off)) = spec_slot {
                    spec_windows[w][off] = mono_sum * inv_channels;
                    spec_win_lens[w] = spec_win_lens[w].max(off + 1);
                }

                frame_idx = frame_idx.saturating_add(1);
            };

            let mut buf = [0u8; 32 * 1024];
            let mut carry: Vec<u8> = Vec::with_capacity(frame_bytes);
            loop {
                if is_cancelled() {
                    return Err("Preview cancelled.".to_owned());
                }
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        return Err(format!("Could not read decoded PCM audio stream: {err}"));
                    }
                };
                let mut slice = &buf[..n];
                if !carry.is_empty() {
                    let need = frame_bytes - carry.len();
                    if slice.len() < need {
                        carry.extend_from_slice(slice);
                        continue;
                    }
                    carry.extend_from_slice(&slice[..need]);
                    process_frame(&carry);
                    carry.clear();
                    slice = &slice[need..];
                }
                let full_frames = slice.len() / frame_bytes;
                let full_bytes = full_frames * frame_bytes;
                for chunk in slice[..full_bytes].chunks_exact(frame_bytes) {
                    process_frame(chunk);
                }
                if full_bytes < slice.len() {
                    carry.extend_from_slice(&slice[full_bytes..]);
                }
            }
        }

        let (channel_peaks, channel_rms) = if frame_idx == 0 {
            (
                vec![Vec::new(); stored_channels],
                vec![Vec::new(); stored_channels],
            )
        } else {
            let final_buckets = WAVE_BUCKETS.min(frame_idx as usize).max(1);
            let actual_used = used_buckets.clamp(1, PYRAMID_CAP);
            if actual_used <= final_buckets {
                let peaks: Vec<Vec<(f32, f32)>> = raw_peaks
                    .into_iter()
                    .map(|mut v| {
                        v.truncate(actual_used);
                        v
                    })
                    .collect();
                let rms_vec: Vec<Vec<f32>> = raw_sum_sq
                    .into_iter()
                    .zip(raw_counts)
                    .map(|(sq, cnt)| {
                        sq.into_iter()
                            .zip(cnt)
                            .take(actual_used)
                            .map(|(s, c)| {
                                if c > 0 {
                                    (s / c as f64).sqrt().min(1.0) as f32
                                } else {
                                    0.0_f32
                                }
                            })
                            .collect()
                    })
                    .collect();
                (peaks, rms_vec)
            } else {
                let mut out_peaks =
                    vec![vec![(0.0_f32, 0.0_f32); final_buckets]; stored_channels];
                let mut out_sum_sq = vec![vec![0.0_f64; final_buckets]; stored_channels];
                let mut out_counts = vec![vec![0_u64; final_buckets]; stored_channels];
                for ch in 0..stored_channels {
                    for s in 0..actual_used {
                        let c = raw_counts[ch][s];
                        if c == 0 {
                            continue;
                        }
                        let dst = ((s as u64).saturating_mul(final_buckets as u64)
                            / actual_used as u64) as usize;
                        let dst = dst.min(final_buckets - 1);
                        let slot = &mut out_peaks[ch][dst];
                        slot.0 = slot.0.min(raw_peaks[ch][s].0);
                        slot.1 = slot.1.max(raw_peaks[ch][s].1);
                        out_sum_sq[ch][dst] += raw_sum_sq[ch][s];
                        out_counts[ch][dst] = out_counts[ch][dst].saturating_add(c);
                    }
                }
                let rms_vec: Vec<Vec<f32>> = out_sum_sq
                    .into_iter()
                    .zip(out_counts)
                    .map(|(sq, cnt)| {
                        sq.into_iter()
                            .zip(cnt)
                            .map(|(s, c)| {
                                if c > 0 {
                                    (s / c as f64).sqrt().min(1.0) as f32
                                } else {
                                    0.0_f32
                                }
                            })
                            .collect()
                    })
                    .collect();
                (out_peaks, rms_vec)
            }
        };

        let duration = if decode_rate > 0 {
            frame_idx as f64 / f64::from(decode_rate)
        } else {
            0.0
        };
        let rms = if sample_count > 0 {
            (sum_sq / sample_count as f64).sqrt() as f32
        } else {
            0.0_f32
        };

        let decoded_truncated = was_capped();
        let (spectrum, spec_f_min, spec_f_max, spec_peak) =
            compute_log_spectrum(&spec_windows, &spec_win_lens, decode_rate, is_cancelled)?;

        Ok(Self {
            id: next_sound_id(),
            channel_peaks,
            channel_rms,
            channel_peak_abs,
            spectrum,
            spec_f_min,
            spec_f_max,
            spec_peak,
            duration,
            total_frames: frame_idx,
            channels: decode_channels.max(1),
            rate: decode_rate,
            bits_per_sample: 16,
            is_float: false,
            peak_abs: global_peak,
            rms,
            decoded_truncated,
            source_meta,
            mesh_cache: Mutex::new(None),
        })
    }

    fn channel_label(&self, idx: usize) -> String {
        match (self.channels, idx) {
            (1, 0) => "Mono".to_owned(),
            (2, 0) => "L".to_owned(),
            (2, 1) => "R".to_owned(),
            (_, i) => format!("Ch {}", i + 1),
        }
    }

    fn stats_summary(&self) -> String {
        let display_channels = self
            .source_meta
            .as_ref()
            .and_then(|m| m.source_channels)
            .unwrap_or(self.channels);
        let ch_desc = match display_channels {
            1 => "1 channel (Mono)".to_owned(),
            2 => "2 channels (Stereo)".to_owned(),
            n => format!("{n} channels"),
        };
        let mut lines = Vec::with_capacity(12);
        lines.push(format!("Duration: {}", format_duration_long(self.duration)));
        if let Some(meta) = &self.source_meta {
            if meta.is_audio_only_video_container {
                lines.push(format!(
                    "Container: {} (audio-only, no video stream)",
                    meta.format_tag
                ));
            } else {
                lines.push(format!("Format: {}", meta.format_tag));
            }
            if !meta.codec_label.is_empty() {
                lines.push(format!("Codec: {}", meta.codec_label));
            }
            if let Some(bps) = meta.bitrate_bps {
                lines.push(format!("Bitrate: {}", format_bitrate_bps(bps)));
            }
            let display_rate = meta.source_sample_rate.unwrap_or(self.rate);
            if meta.source_sample_rate.is_some_and(|orig| orig != self.rate) {
                lines.push(format!(
                    "Sample rate: {} Hz (analyzed at {} Hz)",
                    format_u64(u64::from(display_rate)),
                    format_u64(u64::from(self.rate)),
                ));
            } else {
                lines.push(format!(
                    "Sample rate: {} Hz",
                    format_u64(u64::from(display_rate))
                ));
            }
        } else {
            let fmt = if self.is_float { "Float" } else { "PCM" };
            lines.push(format!(
                "Sample rate: {} Hz",
                format_u64(u64::from(self.rate))
            ));
            lines.push(format!("Format: {}-bit {fmt}", self.bits_per_sample));
        }
        if self
            .source_meta
            .as_ref()
            .and_then(|m| m.source_channels)
            .is_some_and(|orig| orig != self.channels)
        {
            lines.push(format!(
                "Channels: {ch_desc} (analyzed as {} ch @ {} Hz)",
                self.channels,
                format_u64(u64::from(self.rate)),
            ));
        } else {
            lines.push(format!("Channels: {ch_desc}"));
        }
        lines.push(format!("Frames: {}", format_u64(self.total_frames)));
        if self.decoded_truncated {
            lines.push("Truncation: Decoded audio truncated at 64M frames".to_owned());
        }
        lines.push(format!("Peak: {}", format_dbfs(self.peak_abs)));
        lines.push(format!("RMS: {}", format_dbfs(self.rms)));
        lines.push(format!(
            "Crest: {}",
            format_crest_db(self.peak_abs, self.rms)
        ));
        if let Some((freq, db)) = self.spec_peak {
            lines.push(format!(
                "Spectral peak: {} ({db:.1} dBFS)",
                format_freq_hz(freq)
            ));
        }
        if self.channel_peak_abs.len() > 1 {
            let per_ch: Vec<String> = self
                .channel_peak_abs
                .iter()
                .enumerate()
                .map(|(i, &pk)| format!("{}: {}", self.channel_label(i), format_dbfs(pk)))
                .collect();
            lines.push(format!("Channel peaks: {}", per_ch.join(", ")));
        }
        lines.join("\n")
    }

    fn cached_waveform_meshes(
        &self,
        (u0, u1): (f32, f32),
        plot: Rect,
        lane_h: f32,
        channel_hues: &[Color32],
        p: theme::Palette,
        dark: bool,
    ) -> (Arc<egui::Mesh>, Arc<egui::Mesh>) {
        let key = WaveMeshKey {
            u0_bits: u0.to_bits(),
            u1_bits: u1.to_bits(),
            plot_bits: [
                plot.left().to_bits(),
                plot.top().to_bits(),
                plot.right().to_bits(),
                plot.bottom().to_bits(),
            ],
            dark,
            accent_rgba: p.accent.to_array(),
        };
        {
            let guard = self.mesh_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.as_ref() {
                if cached.key == key {
                    return (Arc::clone(&cached.peak_mesh), Arc::clone(&cached.rms_mesh));
                }
            }
        }

        let cols = (plot.width().ceil() as usize).clamp(1, 2000);
        let num_lanes = self.channel_peaks.len();
        let mut peak_mesh = egui::Mesh::default();
        let mut rms_mesh = egui::Mesh::default();
        peak_mesh.reserve_vertices(num_lanes.saturating_mul(cols.saturating_mul(2).max(4)));
        peak_mesh.reserve_triangles(num_lanes.saturating_mul(cols.saturating_mul(2)));
        rms_mesh.reserve_vertices(num_lanes.saturating_mul(cols.saturating_mul(2).max(4)));
        rms_mesh.reserve_triangles(num_lanes.saturating_mul(cols.saturating_mul(2)));

        for (ch, peaks) in self.channel_peaks.iter().enumerate() {
            let n_buckets = peaks.len();
            if n_buckets == 0 {
                continue;
            }
            let rms_buckets = self.channel_rms.get(ch).map(Vec::as_slice).unwrap_or(&[]);
            let lane_top = plot.top() + ch as f32 * lane_h;
            let lane = Rect::from_min_max(
                egui::pos2(plot.left(), lane_top),
                egui::pos2(plot.right(), (lane_top + lane_h).min(plot.bottom())),
            );
            let center_y = lane.center().y;
            let half_h = (lane.height() * 0.44_f32).max(4.0_f32);
            let hue = channel_hues[ch % channel_hues.len()];
            let wave_col = p.ink_on(hue, p.plinth);
            let peak_col = wave_col.gamma_multiply(if dark { 0.62_f32 } else { 0.46_f32 });
            let rms_col = if dark {
                wave_col
                    .lerp_to_gamma(Color32::WHITE, 0.24_f32)
                    .gamma_multiply(0.92_f32)
            } else {
                wave_col.gamma_multiply(0.90_f32)
            };

            let col_w = lane.width() / cols as f32;
            let peak_base_v = peak_mesh.vertices.len() as u32;
            let rms_base_v = rms_mesh.vertices.len() as u32;

            if cols == 1 {
                let mut lo = 0.0_f32;
                let mut hi = 0.0_f32;
                let mut r_sq = 0.0_f32;
                for (b, &(p_lo, p_hi)) in peaks.iter().enumerate() {
                    lo = lo.min(p_lo);
                    hi = hi.max(p_hi);
                    if let Some(&rv) = rms_buckets.get(b) {
                        r_sq += rv * rv;
                    }
                }
                let r_val = (r_sq / n_buckets as f32).sqrt().min(hi.abs().max(lo.abs()));
                let (py0, py1) = envelope_y_pair(center_y, lo, hi, half_h);
                peak_mesh.add_colored_rect(
                    Rect::from_min_max(
                        egui::pos2(lane.left(), py0),
                        egui::pos2(lane.right(), py1),
                    ),
                    peak_col,
                );
                if r_val > 1e-4_f32 {
                    let (ry0, ry1) = envelope_y_pair(center_y, -r_val, r_val, half_h);
                    rms_mesh.add_colored_rect(
                        Rect::from_min_max(
                            egui::pos2(lane.left(), ry0),
                            egui::pos2(lane.right(), ry1),
                        ),
                        rms_col,
                    );
                }
                continue;
            }

            for c in 0..cols {
                let f0 = u0 + (u1 - u0) * (c as f32 / cols as f32);
                let f1 = u0 + (u1 - u0) * ((c + 1) as f32 / cols as f32);
                let b0 = ((f0 * n_buckets as f32).floor() as usize).min(n_buckets - 1);
                let b1 = ((f1 * n_buckets as f32).ceil() as usize).clamp(b0 + 1, n_buckets);
                let mut lo = 0.0_f32;
                let mut hi = 0.0_f32;
                let mut r_sq = 0.0_f32;
                for (b, &(p_lo, p_hi)) in peaks.iter().enumerate().take(b1).skip(b0) {
                    lo = lo.min(p_lo);
                    hi = hi.max(p_hi);
                    if let Some(&rv) = rms_buckets.get(b) {
                        r_sq += rv * rv;
                    }
                }
                let count = (b1 - b0).max(1) as f32;
                let r_val = (r_sq / count).sqrt().min(hi.abs().max(lo.abs()));
                let x = if c == 0 {
                    lane.left()
                } else if c + 1 == cols {
                    lane.right()
                } else {
                    lane.left() + (c as f32 + 0.5_f32) * col_w
                };

                let (py0, py1) = envelope_y_pair(center_y, lo, hi, half_h);
                peak_mesh.colored_vertex(egui::pos2(x, py0), peak_col);
                peak_mesh.colored_vertex(egui::pos2(x, py1), peak_col);

                let (ry0, ry1) = if r_val > 1e-4_f32 {
                    envelope_y_pair(center_y, -r_val, r_val, half_h)
                } else {
                    (center_y, center_y)
                };
                rms_mesh.colored_vertex(egui::pos2(x, ry0), rms_col);
                rms_mesh.colored_vertex(egui::pos2(x, ry1), rms_col);
            }

            for c in 0..(cols - 1) {
                let i = peak_base_v + (c as u32) * 2;
                peak_mesh.add_triangle(i, i + 1, i + 2);
                peak_mesh.add_triangle(i + 1, i + 3, i + 2);

                let j = rms_base_v + (c as u32) * 2;
                rms_mesh.add_triangle(j, j + 1, j + 2);
                rms_mesh.add_triangle(j + 1, j + 3, j + 2);
            }
        }

        let peak_arc = Arc::new(peak_mesh);
        let rms_arc = Arc::new(rms_mesh);
        let mut guard = self.mesh_cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(CachedWaveMeshes {
            key,
            peak_mesh: Arc::clone(&peak_arc),
            rms_mesh: Arc::clone(&rms_arc),
        });
        (peak_arc, rms_arc)
    }

    fn paint_spectrum_deck(&self, ui: &mut Ui, height: f32, p: theme::Palette, dark: bool) {
        let (canvas, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width().max(120.0_f32), height),
            Sense::hover(),
        );
        let response = if response.hovered() {
            response.on_hover_cursor(CursorIcon::Crosshair)
        } else {
            response
        };

        let gutter_w = 42.0_f32;
        let axis_h = 20.0_f32;
        let top_pad = 10.0_f32;
        let plot = Rect::from_min_max(
            egui::pos2(canvas.left() + gutter_w, canvas.top() + top_pad),
            egui::pos2(
                (canvas.right() - 8.0_f32).max(canvas.left() + gutter_w + 8.0_f32),
                (canvas.bottom() - axis_h).max(canvas.top() + top_pad + 16.0_f32),
            ),
        );

        let painter = ui.painter().with_clip_rect(canvas);
        painter.rect_filled(canvas, 7, p.plinth);

        // Bottom frequency axis strip background
        let axis_rect = Rect::from_min_max(
            egui::pos2(canvas.left(), plot.bottom()),
            egui::pos2(canvas.right(), canvas.bottom()),
        );
        painter.rect_filled(
            axis_rect,
            CornerRadius {
                nw: 0,
                ne: 0,
                sw: 7,
                se: 7,
            },
            p.header.gamma_multiply(0.85_f32),
        );
        painter.hline(
            canvas.x_range(),
            axis_rect.top(),
            Stroke::new(0.85_f32, p.border),
        );

        // Left gutter badge (`SPEC`) & dB scale ticks
        let spec_hue = if dark {
            Color32::from_rgb(112, 184, 176)
        } else {
            Color32::from_rgb(44, 126, 118)
        };
        let badge_rect = Rect::from_center_size(
            egui::pos2(canvas.left() + gutter_w * 0.5_f32, axis_rect.center().y),
            egui::vec2(32.0_f32, 14.0_f32),
        );
        let badge_bg = p
            .panel
            .lerp_to_gamma(spec_hue, if dark { 0.22_f32 } else { 0.14_f32 });
        painter.rect_filled(badge_rect, 3, badge_bg);
        painter.text(
            badge_rect.center(),
            Align2::CENTER_CENTER,
            "SPEC",
            FontId::new(9.0_f32, theme::font_mono_bold()),
            p.ink_on(spec_hue, badge_bg),
        );

        // Horizontal dB reference lines (0, -20, -40, -60 dB)
        for &db_mark in &[0.0_f32, -20.0_f32, -40.0_f32, -60.0_f32] {
            let norm = ((db_mark - SPEC_FLOOR_DB) / -SPEC_FLOOR_DB).clamp(0.0_f32, 1.0_f32);
            let y = plot.bottom() - norm * plot.height();
            if db_mark < 0.0_f32 {
                painter.hline(
                    plot.x_range(),
                    y,
                    Stroke::new(0.65_f32, p.hairline.gamma_multiply(0.65_f32)),
                );
            }
            if plot.height() >= 76.0_f32 || (db_mark == 0.0_f32 || db_mark == -40.0_f32) {
                let lbl = if db_mark == 0.0_f32 {
                    "0dB".to_owned()
                } else {
                    format!("{db_mark:.0}")
                };
                painter.text(
                    egui::pos2(canvas.left() + gutter_w - 5.0_f32, y),
                    Align2::RIGHT_CENTER,
                    lbl,
                    FontId::monospace(9.5_f32),
                    p.muted,
                );
            }
        }

        // Log-frequency gridlines and labeled axis ticks (100Hz / 1kHz / 10kHz prioritized)
        let f_min = self.spec_f_min.max(1.0_f32);
        let f_max = self.spec_f_max.max(f_min * 1.1_f32);
        let log_span = (f_max / f_min).ln().max(1e-4_f32);
        let x_for_freq = |hz: f32| -> f32 {
            let u = ((hz.max(f_min) / f_min).ln() / log_span).clamp(0.0_f32, 1.0_f32);
            plot.left() + u * plot.width()
        };

        const PRIMARY_TICKS: &[(f32, &str)] = &[
            (100.0, "100Hz"),
            (1000.0, "1kHz"),
            (10000.0, "10kHz"),
        ];
        const SECONDARY_TICKS: &[(f32, &str)] = &[
            (20.0, "20Hz"),
            (50.0, "50Hz"),
            (200.0, "200Hz"),
            (500.0, "500Hz"),
            (2000.0, "2kHz"),
            (5000.0, "5kHz"),
            (20000.0, "20kHz"),
        ];

        let mut placed_label_xs: Vec<f32> = Vec::with_capacity(10);
        for &(hz, label) in PRIMARY_TICKS {
            if hz < f_min * 0.99_f32 || hz > f_max * 1.01_f32 {
                continue;
            }
            let x = x_for_freq(hz);
            painter.vline(
                x,
                plot.top()..=plot.bottom(),
                Stroke::new(0.85_f32, p.border.gamma_multiply(0.75_f32)),
            );
            painter.line_segment(
                [egui::pos2(x, axis_rect.top()), egui::pos2(x, axis_rect.top() + 4.0_f32)],
                Stroke::new(1.0_f32, p.muted),
            );
            let align = if x < plot.left() + 24.0_f32 {
                Align2::LEFT_CENTER
            } else if x > plot.right() - 24.0_f32 {
                Align2::RIGHT_CENTER
            } else {
                Align2::CENTER_CENTER
            };
            painter.text(
                egui::pos2(x, axis_rect.center().y + 1.0_f32),
                align,
                label,
                FontId::new(9.5_f32, theme::font_mono_bold()),
                p.text.gamma_multiply(0.85_f32),
            );
            placed_label_xs.push(x);
        }
        for &(hz, label) in SECONDARY_TICKS {
            if hz < f_min * 0.99_f32 || hz > f_max * 1.01_f32 {
                continue;
            }
            let x = x_for_freq(hz);
            painter.vline(
                x,
                plot.top()..=plot.bottom(),
                Stroke::new(0.6_f32, p.hairline.gamma_multiply(0.55_f32)),
            );
            if placed_label_xs
                .iter()
                .all(|&px| (px - x).abs() >= 44.0_f32)
                && x >= plot.left() + 18.0_f32
                && x <= plot.right() - 18.0_f32
            {
                painter.line_segment(
                    [egui::pos2(x, axis_rect.top()), egui::pos2(x, axis_rect.top() + 3.0_f32)],
                    Stroke::new(0.85_f32, p.muted.gamma_multiply(0.8_f32)),
                );
                painter.text(
                    egui::pos2(x, axis_rect.center().y + 1.0_f32),
                    Align2::CENTER_CENTER,
                    label,
                    FontId::monospace(9.5_f32),
                    p.muted,
                );
                placed_label_xs.push(x);
            }
        }

        // Determine hovered bin (if pointer is inside spectrum plot)
        let hovered_info = response.hover_pos().and_then(|pos| {
            if plot.contains(pos) && plot.width() > 1.0_f32 && !self.spectrum.is_empty() {
                let frac = ((pos.x - plot.left()) / plot.width()).clamp(0.0_f32, 0.9999_f32);
                let idx = ((frac * self.spectrum.len() as f32).floor() as usize)
                    .min(self.spectrum.len() - 1);
                let exact_hz = f_min * (f_max / f_min).powf(frac);
                Some((pos, idx, exact_hz, frac))
            } else {
                None
            }
        });
        let hovered_idx = hovered_info.map(|(_, idx, _, _)| idx);

        // Batch all 64 spectrum bars + peak caps into a single `egui::Mesh`
        let n_bins = self.spectrum.len();
        if n_bins > 0 && plot.width() > 2.0_f32 && plot.height() > 2.0_f32 {
            let mut mesh = egui::Mesh::default();
            mesh.reserve_vertices(n_bins * 8);
            mesh.reserve_triangles(n_bins * 4);

            let bar_step = plot.width() / n_bins as f32;
            let gap = if bar_step >= 4.0_f32 { 0.6_f32 } else { 0.0_f32 };
            let low_col = p.ink_on(spec_hue, p.plinth);
            let mid_col = p.ink_on(p.accent, p.plinth);
            let hot_col = p.ink_on(p.amber, p.plinth);

            for (i, bin) in self.spectrum.iter().enumerate() {
                let norm = ((bin.db - SPEC_FLOOR_DB) / -SPEC_FLOOR_DB).clamp(0.0_f32, 1.0_f32);
                let x0 = plot.left() + i as f32 * bar_step + gap;
                let x1 = (plot.left() + (i + 1) as f32 * bar_step - gap).max(x0 + 1.0_f32);
                let y_bot = plot.bottom();
                let bar_h = (norm * plot.height()).max(if norm > 0.005_f32 { 1.5_f32 } else { 0.0_f32 });
                if bar_h <= 0.0_f32 {
                    continue;
                }
                let y_top = (y_bot - bar_h).max(plot.top());
                let is_hovered = hovered_idx == Some(i);

                let crest = if norm > 0.80_f32 {
                    mid_col.lerp_to_gamma(hot_col, ((norm - 0.80_f32) / 0.20_f32).clamp(0.0, 1.0))
                } else {
                    low_col.lerp_to_gamma(mid_col, (norm / 0.80_f32).clamp(0.0, 1.0))
                };
                let top_col = if is_hovered {
                    if dark {
                        crest.lerp_to_gamma(Color32::WHITE, 0.35_f32)
                    } else {
                        crest
                    }
                } else {
                    crest.gamma_multiply(if dark { 0.88_f32 } else { 0.78_f32 })
                };
                let bot_col = low_col.gamma_multiply(if is_hovered {
                    0.50_f32
                } else if dark {
                    0.26_f32
                } else {
                    0.22_f32
                });

                let base = mesh.vertices.len() as u32;
                mesh.colored_vertex(egui::pos2(x0, y_top), top_col);
                mesh.colored_vertex(egui::pos2(x1, y_top), top_col);
                mesh.colored_vertex(egui::pos2(x1, y_bot), bot_col);
                mesh.colored_vertex(egui::pos2(x0, y_bot), bot_col);
                mesh.add_triangle(base, base + 1, base + 2);
                mesh.add_triangle(base, base + 2, base + 3);

                // Crisp 1.5px peak cap bar on top
                let cap_col = if is_hovered && dark {
                    Color32::WHITE
                } else {
                    crest
                };
                mesh.add_colored_rect(
                    Rect::from_min_max(
                        egui::pos2(x0, y_top),
                        egui::pos2(x1, (y_top + 1.5_f32).min(y_bot)),
                    ),
                    cap_col,
                );
            }

            if !mesh.is_empty() {
                painter.add(egui::Shape::mesh(mesh));
            }
        }

        // Left gutter separator aligned with waveform deck
        painter.vline(
            plot.left(),
            canvas.top()..=canvas.bottom(),
            Stroke::new(0.85_f32, p.border),
        );

        // Hover frequency/dB crosshair + HUD pill (or subtle spectral peak tag when idle)
        if let Some((pos, idx, exact_hz, frac)) = hovered_info {
            let bin = self.spectrum[idx];
            let norm = ((bin.db - SPEC_FLOOR_DB) / -SPEC_FLOOR_DB).clamp(0.0_f32, 1.0_f32);
            let bar_step = plot.width() / self.spectrum.len() as f32;
            let bar_cx = plot.left() + (idx as f32 + 0.5_f32) * bar_step;
            let bar_y = (plot.bottom() - norm * plot.height()).clamp(plot.top(), plot.bottom());

            painter.vline(
                pos.x,
                plot.top()..=plot.bottom(),
                Stroke::new(1.0_f32, p.accent.gamma_multiply(0.85_f32)),
            );
            painter.circle_filled(
                egui::pos2(bar_cx, bar_y),
                3.0_f32,
                if dark { Color32::WHITE } else { p.accent },
            );

            let hud_text = format!(
                "{} ({}–{}) · {:.1} dBFS",
                format_freq_hz(exact_hz),
                format_freq_hz(bin.freq_lo),
                format_freq_hz(bin.freq_hi),
                bin.db,
            );
            let (anchor, align) = if frac > 0.55_f32 {
                (
                    egui::pos2(plot.left() + 8.0_f32, plot.top() + 4.0_f32),
                    Align2::LEFT_TOP,
                )
            } else {
                (
                    egui::pos2(plot.right() - 8.0_f32, plot.top() + 4.0_f32),
                    Align2::RIGHT_TOP,
                )
            };
            paint_overlay_hud(&painter, anchor, align, &hud_text, p, dark);
        } else if let Some((peak_hz, peak_db)) = self.spec_peak {
            let tag = format!(
                "FFT {} · Peak {} ({peak_db:.1} dBFS)",
                FFT_SIZE,
                format_freq_hz(peak_hz),
            );
            painter.text(
                egui::pos2(plot.right() - 6.0_f32, plot.top() + 2.0_f32),
                Align2::RIGHT_TOP,
                tag,
                FontId::monospace(9.5_f32),
                p.muted.gamma_multiply(0.9_f32),
            );
        }

        painter.rect_stroke(canvas, 7, Stroke::new(1.0_f32, p.border), StrokeKind::Inside);
    }

    pub fn ui(&self, ui: &mut Ui) {
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);
        let state_id = egui::Id::new(("sound-wave-view", self.id));
        let mut view: TimeViewportState = ui.data(|d| d.get_temp(state_id)).unwrap_or_default();
        view.clamp(64.0_f32);

        let display_rate = self
            .source_meta
            .as_ref()
            .and_then(|m| m.source_sample_rate)
            .unwrap_or(self.rate);
        let display_channels = self
            .source_meta
            .as_ref()
            .and_then(|m| m.source_channels)
            .unwrap_or(self.channels);
        let ch_pill = match display_channels {
            1 => "Mono".to_owned(),
            2 => "Stereo (2 ch)".to_owned(),
            n if usize::from(n) > self.channel_peaks.len().max(1) => {
                format!("{n} ch (first {} shown)", self.channel_peaks.len().max(1))
            }
            n => format!("{n} ch"),
        };

        // Studio Audio Toolbar (recessed header strip)
        if self.decoded_truncated
            && !super::renderers::shell::shell_truncation_banner_active(ui.ctx())
        {
            super::renderers::chrome_kit::amber_notice_banner(
                ui,
                "Decoded audio truncated at 64M frames — waveform, duration, and FFT spectrum reflect only the decoded prefix.",
            );
        }
        let sel_ink = p.ink_on(p.accent, p.selection);
        egui::Frame::new()
            .fill(p.header)
            .stroke(Stroke::new(0.75_f32, p.hairline))
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.spacing_mut().interact_size.y = 22.0_f32;
                ui.spacing_mut().button_padding = egui::vec2(8.0_f32, 3.0_f32);
                ui.horizontal_wrapped(|ui| {
                    if let Some(meta) = &self.source_meta {
                        let tag_label = if meta.is_audio_only_video_container {
                            format!("{} (audio)", meta.format_tag)
                        } else {
                            meta.format_tag.clone()
                        };
                        if meta.is_audio_only_video_container {
                            sound_pill_tip(
                                ui,
                                &tag_label,
                                p.accent,
                                p,
                                "Audio-only media container (no video stream)",
                            );
                        } else {
                            sound_pill(ui, &tag_label, p.accent, p);
                        }
                        if !meta.codec_label.is_empty()
                            && !meta.codec_label.eq_ignore_ascii_case(&meta.format_tag)
                        {
                            sound_pill(ui, &meta.codec_label, p.muted, p);
                        }
                        if let Some(bps) = meta.bitrate_bps {
                            sound_pill(ui, &format_bitrate_bps(bps), p.muted, p);
                        }
                        let rate_text = format!("{} Hz", format_u64(u64::from(display_rate)));
                        let rate_resampled = meta
                            .source_sample_rate
                            .is_some_and(|orig| orig != self.rate);
                        let channels_downmixed = meta
                            .source_channels
                            .is_some_and(|orig| orig != self.channels);
                        sound_pill(ui, &rate_text, p.muted, p);
                        if rate_resampled || channels_downmixed {
                            let analyzed_label =
                                format!("Analyzed @ {} Hz", format_u64(u64::from(self.rate)));
                            let tip = if channels_downmixed {
                                format!(
                                    "Decoded & analyzed at {} Hz ({} ch; source {} ch @ {} Hz)",
                                    format_u64(u64::from(self.rate)),
                                    self.channels,
                                    display_channels,
                                    format_u64(u64::from(display_rate)),
                                )
                            } else {
                                format!(
                                    "Source sample rate {} Hz was resampled to {} Hz for waveform and FFT analysis",
                                    format_u64(u64::from(display_rate)),
                                    format_u64(u64::from(self.rate)),
                                )
                            };
                            sound_pill_tip(ui, &analyzed_label, p.amber, p, &tip);
                        }
                    } else {
                        let fmt_pill = format!(
                            "{}-bit {}",
                            self.bits_per_sample,
                            if self.is_float { "Float" } else { "PCM" }
                        );
                        sound_pill(
                            ui,
                            &format!("{} Hz", format_u64(u64::from(display_rate))),
                            p.accent,
                            p,
                        );
                        sound_pill(ui, &fmt_pill, p.muted, p);
                    }
                    sound_pill(ui, &ch_pill, p.muted, p);
                    if self.decoded_truncated {
                        sound_pill(ui, "Decoded audio truncated at 64M frames", p.amber, p);
                    }
                    sound_pill(ui, &format_duration_long(self.duration), p.text, p);
                    sound_pill(
                        ui,
                        &format!(
                            "Peak {} · RMS {} · Crest {}",
                            format_dbfs(self.peak_abs),
                            format_dbfs(self.rms),
                            format_crest_db(self.peak_abs, self.rms),
                        ),
                        p.muted,
                        p,
                    );

                    ui.separator();

                    let is_fit = (view.zoom - 1.0_f32).abs() < 0.01_f32;
                    let fit_rt = if is_fit {
                        design::semibold("Fit", 11.5_f32).color(sel_ink)
                    } else {
                        design::medium("Fit", 11.5_f32).color(p.text)
                    };
                    if ui
                        .add(
                            egui::Button::new(fit_rt)
                                .selected(is_fit)
                                .corner_radius(5)
                                .min_size(egui::vec2(0.0_f32, 22.0_f32)),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Reset timeline zoom to full duration")
                        .clicked()
                    {
                        view.reset();
                    }
                    if ui
                        .add(
                            egui::Button::new(design::semibold("−", 12.0_f32).color(p.text))
                                .corner_radius(5)
                                .min_size(egui::vec2(22.0_f32, 22.0_f32)),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Zoom out time axis")
                        .clicked()
                    {
                        view.zoom_around(1.0_f32 / 1.4_f32, 0.5_f32, 64.0_f32);
                    }
                    if ui
                        .add(
                            egui::Button::new(design::semibold("+", 12.0_f32).color(p.text))
                                .corner_radius(5)
                                .min_size(egui::vec2(22.0_f32, 22.0_f32)),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Zoom in time axis")
                        .clicked()
                    {
                        view.zoom_around(1.4_f32, 0.5_f32, 64.0_f32);
                    }
                    sound_pill(ui, &format!("{:.1}×", view.zoom), p.muted, p);

                    design::action_at_right(ui, |ui| {
                        let copy_btn = egui::Button::new(
                            design::medium("Copy stats", 11.5_f32)
                                .color(p.ink_on(p.text, p.field)),
                        )
                        .fill(p.field)
                        .stroke(Stroke::new(0.75_f32, p.hairline))
                        .corner_radius(5)
                        .min_size(egui::vec2(0.0_f32, 22.0_f32));
                        if ui
                            .add(copy_btn)
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(
                                "Copy format, sample rate, channels, duration, peak, and RMS dBFS",
                            )
                            .clicked()
                        {
                            ui.ctx().copy_text(self.stats_summary());
                        }
                    });
                });
            });
        ui.add_space(6.0_f32);

        if self.total_frames == 0 || self.channel_peaks.is_empty() {
            ui.weak("Empty audio stream (0 sample frames).");
            ui.data_mut(|d| d.insert_temp(state_id, view));
            return;
        }

        let safe = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx());
        let bottom_reserve = safe.bottom_right_height.max(0.0_f32);
        let num_lanes = self.channel_peaks.len();
        let ruler_h = 24.0_f32;
        let total_avail_h = (ui.available_height() - 6.0_f32 - bottom_reserve).max(160.0_f32);
        let show_spectrum = !self.spectrum.is_empty() && total_avail_h >= 210.0_f32;
        let deck_gap = if show_spectrum { 6.0_f32 } else { 0.0_f32 };
        let spec_h = if show_spectrum {
            ((total_avail_h - deck_gap) * 0.36_f32).clamp(112.0_f32, 260.0_f32)
        } else {
            0.0_f32
        };
        let canvas_h = (total_avail_h - deck_gap - spec_h).max(120.0_f32);
        let (canvas, mut response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width().max(120.0_f32), canvas_h),
            Sense::click_and_drag(),
        );
        if response.dragged() {
            response = response.on_hover_cursor(CursorIcon::Grabbing);
        } else if response.hovered() {
            response = response.on_hover_cursor(CursorIcon::Crosshair);
        }

        let gutter_w = 42.0_f32;
        let plot = Rect::from_min_max(
            egui::pos2(canvas.left() + gutter_w, canvas.top() + ruler_h),
            egui::pos2(canvas.right() - 8.0_f32, canvas.bottom() - 8.0_f32),
        );

        // Pointer-anchored wheel zoom & horizontal drag pan
        if response.hovered() && plot.width() > 4.0_f32 {
            let (zoom_delta, scroll_y) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta.y));
            let factor = if (zoom_delta - 1.0_f32).abs() > 1e-4_f32 {
                zoom_delta
            } else if scroll_y.abs() > 0.01_f32 {
                (scroll_y * 0.004_f32).exp()
            } else {
                1.0_f32
            };
            if (factor - 1.0_f32).abs() > 1e-4_f32 {
                let cursor_frac = response
                    .hover_pos()
                    .map(|pos| ((pos.x - plot.left()) / plot.width()).clamp(0.0_f32, 1.0_f32))
                    .unwrap_or(0.5_f32);
                view.zoom_around(factor, cursor_frac, 64.0_f32);
            }
        }
        if response.dragged() && plot.width() > 4.0_f32 {
            let dx = ui.input(|i| i.pointer.delta().x);
            view.pan -= dx / (plot.width() * view.zoom);
            view.clamp(64.0_f32);
        }
        if response.double_clicked() {
            view.reset();
        }
        ui.data_mut(|d| d.insert_temp(state_id, view));

        let (u0, u1) = view.span();
        let t0 = f64::from(u0) * self.duration;
        let t1 = f64::from(u1) * self.duration;
        let visible_dur = (t1 - t0).max(1e-6);

        let painter = ui.painter().with_clip_rect(canvas);
        painter.rect_filled(canvas, 7, p.plinth);

        // Top time ruler strip background
        let ruler_rect = Rect::from_min_max(
            egui::pos2(canvas.left(), canvas.top()),
            egui::pos2(canvas.right(), canvas.top() + ruler_h),
        );
        painter.rect_filled(
            ruler_rect,
            CornerRadius {
                nw: 7,
                ne: 7,
                sw: 0,
                se: 0,
            },
            p.header.gamma_multiply(0.85_f32),
        );
        painter.hline(
            canvas.x_range(),
            ruler_rect.bottom(),
            Stroke::new(0.85_f32, p.border),
        );

        // Dynamic time ruler ticks & vertical gridlines
        let tick_step = choose_nice_time_step(visible_dur, plot.width());
        if tick_step > 0.0 {
            let first_tick = (t0 / tick_step).ceil() * tick_step;
            let mut t = first_tick;
            let mut guard = 0usize;
            while t <= t1 + tick_step * 0.001 && guard < 120 {
                guard += 1;
                let frac = ((t - t0) / visible_dur) as f32;
                let x = plot.left() + frac * plot.width();
                if x >= plot.left() - 1.0_f32 && x <= plot.right() + 1.0_f32 {
                    painter.vline(
                        x,
                        plot.top()..=plot.bottom(),
                        Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.75_f32)),
                    );
                    painter.line_segment(
                        [
                            egui::pos2(x, ruler_rect.bottom() - 5.0_f32),
                            egui::pos2(x, ruler_rect.bottom()),
                        ],
                        Stroke::new(1.0_f32, p.muted),
                    );
                    let (label_x, label_align) = if x > plot.right() - 48.0_f32 {
                        (x - 3.0_f32, Align2::RIGHT_CENTER)
                    } else {
                        (x + 3.0_f32, Align2::LEFT_CENTER)
                    };
                    painter.text(
                        egui::pos2(label_x, ruler_rect.center().y),
                        label_align,
                        format_ruler_time(t, tick_step),
                        FontId::monospace(10.0_f32),
                        p.muted,
                    );
                }
                t += tick_step;
            }
        }

        // Stacked channel waveforms
        let channel_hues = [
            p.accent,
            if dark {
                Color32::from_rgb(112, 184, 176)
            } else {
                Color32::from_rgb(44, 126, 118)
            },
            if dark {
                Color32::from_rgb(138, 166, 224)
            } else {
                theme::BLUE
            },
            if dark {
                p.amber
            } else {
                Color32::from_rgb(156, 102, 34)
            },
        ];

        let lane_h = (plot.height() / num_lanes as f32).max(18.0_f32);

        for ch in 0..num_lanes {
            let lane_top = plot.top() + ch as f32 * lane_h;
            let lane = Rect::from_min_max(
                egui::pos2(plot.left(), lane_top),
                egui::pos2(plot.right(), (lane_top + lane_h).min(plot.bottom())),
            );
            let center_y = lane.center().y;
            let half_h = (lane.height() * 0.44_f32).max(4.0_f32);

            if ch > 0 {
                painter.hline(
                    canvas.left()..=canvas.right(),
                    lane.top(),
                    Stroke::new(0.85_f32, p.border),
                );
            }

            // Channel gutter badge
            let badge_rect = Rect::from_center_size(
                egui::pos2(canvas.left() + gutter_w * 0.5_f32, center_y),
                egui::vec2(32.0_f32, 18.0_f32),
            );
            let hue = channel_hues[ch % channel_hues.len()];
            let badge_bg = p
                .panel
                .lerp_to_gamma(hue, if dark { 0.22_f32 } else { 0.14_f32 });
            painter.rect_filled(badge_rect, 4, badge_bg);
            painter.rect_stroke(
                badge_rect,
                4,
                Stroke::new(0.75_f32, hue.gamma_multiply(0.55_f32)),
                StrokeKind::Inside,
            );
            painter.text(
                badge_rect.center(),
                Align2::CENTER_CENTER,
                self.channel_label(ch),
                FontId::new(10.0_f32, theme::font_mono_bold()),
                p.ink_on(hue, badge_bg),
            );

            // ±0.5 (-6 dBFS) reference hairlines & 0 centerline
            let guide_stroke = Stroke::new(0.6_f32, p.hairline.gamma_multiply(0.55_f32));
            painter.hline(lane.x_range(), center_y - half_h * 0.5_f32, guide_stroke);
            painter.hline(lane.x_range(), center_y + half_h * 0.5_f32, guide_stroke);
            painter.hline(
                lane.x_range(),
                center_y,
                Stroke::new(0.85_f32, p.border.gamma_multiply(0.85_f32)),
            );
        }

        // Paint cached batched peak silhouette + translucent RMS inner envelope (2 draw calls total)
        let (peak_mesh, rms_mesh) =
            self.cached_waveform_meshes((u0, u1), plot, lane_h, &channel_hues, p, dark);
        if !peak_mesh.is_empty() {
            painter.add(egui::Shape::mesh(peak_mesh));
        }
        if !rms_mesh.is_empty() {
            painter.add(egui::Shape::mesh(rms_mesh));
        }

        // Left gutter separator
        painter.vline(
            plot.left(),
            plot.top()..=canvas.bottom(),
            Stroke::new(0.85_f32, p.border),
        );

        // Hover crosshair + HUD (`ch · time · sample · peak dBFS · RMS dBFS`)
        if let Some(pos) = response.hover_pos() {
            if plot.contains(pos) && plot.width() > 1.0_f32 {
                let frac = ((pos.x - plot.left()) / plot.width()).clamp(0.0_f32, 1.0_f32);
                let u = (u0 + (u1 - u0) * frac).clamp(0.0_f32, 1.0_f32);
                let hover_t = f64::from(u) * self.duration;
                let sample_idx = ((f64::from(u) * self.total_frames as f64).round() as u64)
                    .min(self.total_frames.saturating_sub(1));
                let hovered_ch = (((pos.y - plot.top()) / lane_h).floor() as usize)
                    .min(num_lanes.saturating_sub(1));
                let peaks = &self.channel_peaks[hovered_ch];
                let bucket_idx =
                    ((u * peaks.len() as f32).floor() as usize).min(peaks.len().saturating_sub(1));
                let (lo, hi) = peaks[bucket_idx];
                let dom_sample = if hi.abs() >= lo.abs() { hi } else { lo };
                let amp = dom_sample.abs();
                let local_rms = self
                    .channel_rms
                    .get(hovered_ch)
                    .and_then(|v| v.get(bucket_idx))
                    .copied()
                    .unwrap_or(0.0_f32);

                painter.vline(
                    pos.x,
                    plot.top()..=plot.bottom(),
                    Stroke::new(1.0_f32, p.accent.gamma_multiply(0.9_f32)),
                );

                let hud_text = format!(
                    "{} · {} · #{} · {:+.3} ({}) · RMS {}",
                    self.channel_label(hovered_ch),
                    format_hover_time(hover_t),
                    format_u64(sample_idx),
                    dom_sample,
                    format_dbfs(amp),
                    format_dbfs(local_rms),
                );
                let on_right_half = frac > 0.55_f32;
                let (anchor, align) = if on_right_half {
                    (
                        egui::pos2(plot.left() + 8.0_f32, plot.top() + 8.0_f32),
                        Align2::LEFT_TOP,
                    )
                } else {
                    (
                        egui::pos2(plot.right() - 8.0_f32, plot.top() + 8.0_f32),
                        Align2::RIGHT_TOP,
                    )
                };
                paint_overlay_hud(&painter, anchor, align, &hud_text, p, dark);
            }
        }

        // Crisp single-stroke plinth frame
        painter.rect_stroke(canvas, 7, Stroke::new(1.0_f32, p.border), StrokeKind::Inside);

        // Log-frequency FFT spectrum analyzer deck underneath the waveform
        if show_spectrum {
            ui.add_space(deck_gap);
            self.paint_spectrum_deck(ui, spec_h, p, dark);
        }

        if bottom_reserve > 0.0_f32 {
            ui.add_space(bottom_reserve);
        }
    }
}

// ---------------------------------------------------------------------------
// Score (Standard MIDI Piano Roll)
// ---------------------------------------------------------------------------

struct Note {
    start: u64,
    end: u64,
    pitch: u8,
    velocity: u8,
    track: usize,
}

#[derive(Clone, Debug, Default)]
struct ScoreViewState {
    vp: TimeViewportState,
    solo: Option<usize>,
    muted: Vec<bool>,
}

pub(super) struct Score {
    id: u64,
    notes: Vec<Note>,
    prefix_max_end: Vec<u64>,
    max_note_len: u64,
    pitch_low: u8,
    pitch_high: u8,
    tracks: Vec<String>,
    track_note_counts: Vec<usize>,
    duration: u64,
    unit: String,
    ticks_per_beat: Option<u16>,
    initial_bpm: f64,
    tempo_changes: usize,
    time_sig: (u8, u8),
}

impl Score {
    pub fn read(bytes: &[u8]) -> Result<Self, String> {
        use midly::{MetaMessage, MidiMessage, Smf, TrackEventKind};
        let midi = Smf::parse(bytes).map_err(|e| e.to_string())?;
        let ticks_per_beat = match midi.header.timing {
            midly::Timing::Metrical(t) => Some(t.as_int().max(1)),
            midly::Timing::Timecode(_, _) => None,
        };
        let unit = match midi.header.timing {
            midly::Timing::Metrical(t) => {
                let ticks = t.as_int();
                format!(
                    "{ticks} {} / quarter",
                    if ticks == 1 { "tick" } else { "ticks" }
                )
            }
            midly::Timing::Timecode(fps, sub) => {
                format!(
                    "{} fps · {sub} {} / frame",
                    fps.as_f32(),
                    if sub == 1 { "tick" } else { "ticks" }
                )
            }
        };

        let mut score = Self {
            id: next_sound_id(),
            notes: Vec::new(),
            prefix_max_end: Vec::new(),
            max_note_len: 0,
            pitch_low: 46,
            pitch_high: 74,
            tracks: Vec::new(),
            track_note_counts: Vec::new(),
            duration: 0,
            unit,
            ticks_per_beat,
            initial_bpm: 120.0,
            tempo_changes: 0,
            time_sig: (4, 4),
        };
        let mut saw_tempo = false;
        let mut saw_time_sig = false;

        for (track_index, track) in midi.tracks.iter().enumerate() {
            let mut name = format!("Track {}", track_index + 1);
            let mut starts: BTreeMap<(u8, u8), VecDeque<(u64, u8)>> = BTreeMap::new();
            let mut tick = 0u64;
            let mut track_notes = 0usize;

            for event in track {
                tick += u64::from(event.delta.as_int());
                match event.kind {
                    TrackEventKind::Meta(MetaMessage::TrackName(value)) if !value.is_empty() => {
                        let decoded = String::from_utf8_lossy(value).trim().to_owned();
                        if !decoded.is_empty() {
                            name = decoded;
                        }
                    }
                    TrackEventKind::Meta(MetaMessage::Tempo(us_per_beat)) => {
                        let us = us_per_beat.as_int().max(1);
                        if !saw_tempo {
                            score.initial_bpm = 60_000_000.0 / f64::from(us);
                            saw_tempo = true;
                        }
                        score.tempo_changes += 1;
                    }
                    TrackEventKind::Meta(MetaMessage::TimeSignature(num, den_pow, _, _))
                        if !saw_time_sig =>
                    {
                        let den = 1u8.checked_shl(u32::from(den_pow)).unwrap_or(4).max(1);
                        score.time_sig = (num.max(1), den);
                        saw_time_sig = true;
                    }
                    TrackEventKind::Midi { channel, message } => match message {
                        MidiMessage::NoteOn { key, vel } if vel.as_int() > 0 => {
                            starts
                                .entry((channel.as_int(), key.as_int()))
                                .or_default()
                                .push_back((tick, vel.as_int()));
                        }
                        MidiMessage::NoteOff { key, .. } | MidiMessage::NoteOn { key, .. } => {
                            if let Some((start, velocity)) = starts
                                .get_mut(&(channel.as_int(), key.as_int()))
                                .and_then(VecDeque::pop_front)
                            {
                                score.notes.push(Note {
                                    start,
                                    end: tick.max(start + 1),
                                    pitch: key.as_int(),
                                    velocity,
                                    track: track_index,
                                });
                                track_notes += 1;
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            for ((_, pitch), held) in starts {
                for (start, velocity) in held {
                    score.notes.push(Note {
                        start,
                        end: tick.max(start + 1),
                        pitch,
                        velocity,
                        track: track_index,
                    });
                    track_notes += 1;
                }
            }
            score.tracks.push(name);
            score.track_note_counts.push(track_notes);
            score.duration = score.duration.max(tick);
        }

        // Sort notes by `(start, end)` and precompute pitch bounds + interval search index
        // once at load time so rendering does O(log N + visible) visibility queries per frame.
        score.notes.sort_unstable_by_key(|n| (n.start, n.end));
        if !score.notes.is_empty() {
            let mut min_pitch = u8::MAX;
            let mut max_pitch = 0u8;
            let mut max_len = 0u64;
            let mut running_end = 0u64;
            score.prefix_max_end.reserve(score.notes.len());
            for n in &score.notes {
                min_pitch = min_pitch.min(n.pitch);
                max_pitch = max_pitch.max(n.pitch);
                max_len = max_len.max(n.end.saturating_sub(n.start));
                running_end = running_end.max(n.end);
                score.prefix_max_end.push(running_end);
            }
            score.pitch_low = min_pitch.saturating_sub(2);
            score.pitch_high = max_pitch.saturating_add(2).min(127);
            score.max_note_len = max_len;
        }
        Ok(score)
    }

    pub fn ui(&self, ui: &mut Ui) {
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);
        let state_id = egui::Id::new(("sound-score-view", self.id));
        let mut state: ScoreViewState = ui.data(|d| d.get_temp(state_id)).unwrap_or_default();
        if state.muted.len() != self.tracks.len() {
            state.muted = vec![false; self.tracks.len()];
            state.solo = None;
        }
        state.vp.clamp(32.0_f32);

        let track_hues = [
            Color32::from_rgb(206, 114, 78),
            Color32::from_rgb(66, 152, 142),
            Color32::from_rgb(142, 114, 188),
            Color32::from_rgb(78, 128, 186),
            Color32::from_rgb(194, 148, 66),
            Color32::from_rgb(104, 166, 116),
            Color32::from_rgb(186, 98, 134),
            Color32::from_rgb(112, 158, 178),
        ];

        let tempo_pill = if self.tempo_changes > 1 {
            format!(
                "{:.1} BPM ({}×) · {}/{}",
                self.initial_bpm, self.tempo_changes, self.time_sig.0, self.time_sig.1
            )
        } else {
            format!(
                "{:.1} BPM · {}/{}",
                self.initial_bpm, self.time_sig.0, self.time_sig.1
            )
        };
        let approx_secs = self.ticks_per_beat.map(|tpb| {
            let beats = self.duration as f64 / f64::from(tpb.max(1));
            beats * (60.0 / self.initial_bpm.max(1.0))
        });

        // Studio MIDI Toolbar (recessed header strip)
        let sel_ink = p.ink_on(p.accent, p.selection);
        egui::Frame::new()
            .fill(p.header)
            .stroke(Stroke::new(0.75_f32, p.hairline))
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.spacing_mut().interact_size.y = 22.0_f32;
                ui.spacing_mut().button_padding = egui::vec2(8.0_f32, 3.0_f32);
                ui.horizontal_wrapped(|ui| {
                    sound_pill(
                        ui,
                        &format!(
                            "{} {}",
                            format_u64(self.notes.len() as u64),
                            if self.notes.len() == 1 { "note" } else { "notes" }
                        ),
                        p.accent,
                        p,
                    );
                    sound_pill(
                        ui,
                        &format!(
                            "{} {}",
                            self.tracks.len(),
                            if self.tracks.len() == 1 {
                                "track"
                            } else {
                                "tracks"
                            }
                        ),
                        p.muted,
                        p,
                    );
                    sound_pill(ui, &tempo_pill, p.text, p);
                    if let Some(secs) = approx_secs {
                        sound_pill(ui, &format_duration_long(secs), p.muted, p);
                    }
                    sound_pill(ui, &self.unit, p.muted, p);

                    ui.separator();

                    let is_fit = (state.vp.zoom - 1.0_f32).abs() < 0.01_f32;
                    let fit_rt = if is_fit {
                        design::semibold("Fit", 11.5_f32).color(sel_ink)
                    } else {
                        design::medium("Fit", 11.5_f32).color(p.text)
                    };
                    if ui
                        .add(
                            egui::Button::new(fit_rt)
                                .selected(is_fit)
                                .corner_radius(5)
                                .min_size(egui::vec2(0.0_f32, 22.0_f32)),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Fit entire MIDI sequence inside piano roll")
                        .clicked()
                    {
                        state.vp.reset();
                    }
                    if ui
                        .add(
                            egui::Button::new(design::semibold("−", 12.0_f32).color(p.text))
                                .corner_radius(5)
                                .min_size(egui::vec2(22.0_f32, 22.0_f32)),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Zoom out beats")
                        .clicked()
                    {
                        state.vp.zoom_around(1.0_f32 / 1.35_f32, 0.5_f32, 32.0_f32);
                    }
                    if ui
                        .add(
                            egui::Button::new(design::semibold("+", 12.0_f32).color(p.text))
                                .corner_radius(5)
                                .min_size(egui::vec2(22.0_f32, 22.0_f32)),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text("Zoom in beats")
                        .clicked()
                    {
                        state.vp.zoom_around(1.35_f32, 0.5_f32, 32.0_f32);
                    }
                    sound_pill(ui, &format!("{:.1}×", state.vp.zoom), p.muted, p);
                });
            });

        if self.notes.is_empty() {
            ui.add_space(6.0_f32);
            ui.weak("No note events in this sequence.");
            ui.data_mut(|d| d.insert_temp(state_id, state));
            return;
        }

        // Track visibility helper
        let is_track_visible = |track_idx: usize, st: &ScoreViewState| -> bool {
            if let Some(solo_idx) = st.solo {
                track_idx == solo_idx
            } else {
                !st.muted.get(track_idx).copied().unwrap_or(false)
            }
        };

        // Precomputed pitch bounds across all notes (stable while soloing/muting tracks)
        let low = self.pitch_low;
        let high = self.pitch_high;
        let rows = (u16::from(high) - u16::from(low) + 1).max(1);

        ui.add_space(6.0_f32);

        let safe = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx());
        let bottom_reserve = safe.bottom_right_height.max(0.0_f32);
        let canvas_h = (ui.available_height() - 56.0_f32 - bottom_reserve).max(160.0_f32);
        let (canvas, mut response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width().max(160.0_f32), canvas_h),
            Sense::click_and_drag(),
        );
        if response.dragged() {
            response = response.on_hover_cursor(CursorIcon::Grabbing);
        }

        let key_ruler_w = 48.0_f32;
        let top_ruler_h = 24.0_f32;
        let plot = Rect::from_min_max(
            egui::pos2(canvas.left() + key_ruler_w, canvas.top() + top_ruler_h),
            egui::pos2(canvas.right() - 6.0_f32, canvas.bottom() - 6.0_f32),
        );

        // Pointer-anchored horizontal zoom & drag pan
        if response.hovered() && plot.width() > 4.0_f32 {
            let (zoom_delta, scroll_y) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta.y));
            let factor = if (zoom_delta - 1.0_f32).abs() > 1e-4_f32 {
                zoom_delta
            } else if scroll_y.abs() > 0.01_f32 {
                (scroll_y * 0.004_f32).exp()
            } else {
                1.0_f32
            };
            if (factor - 1.0_f32).abs() > 1e-4_f32 {
                let cursor_frac = response
                    .hover_pos()
                    .map(|pos| ((pos.x - plot.left()) / plot.width()).clamp(0.0_f32, 1.0_f32))
                    .unwrap_or(0.5_f32);
                state.vp.zoom_around(factor, cursor_frac, 32.0_f32);
            }
        }
        if response.dragged() && plot.width() > 4.0_f32 {
            let dx = ui.input(|i| i.pointer.delta().x);
            state.vp.pan -= dx / (plot.width() * state.vp.zoom);
            state.vp.clamp(32.0_f32);
        }
        if response.double_clicked() {
            state.vp.reset();
        }

        let (u0, u1) = state.vp.span();
        let dur_f = self.duration.max(1) as f64;
        let tick_start = f64::from(u0) * dur_f;
        let tick_end = f64::from(u1) * dur_f;
        let visible_ticks = (tick_end - tick_start).max(1.0);

        let painter = ui.painter().with_clip_rect(canvas);
        painter.rect_filled(canvas, 7, p.plinth);

        // Top Beat / Tempo Ruler strip
        let ruler_rect = Rect::from_min_max(
            egui::pos2(canvas.left(), canvas.top()),
            egui::pos2(canvas.right(), canvas.top() + top_ruler_h),
        );
        painter.rect_filled(
            ruler_rect,
            CornerRadius {
                nw: 7,
                ne: 7,
                sw: 0,
                se: 0,
            },
            p.header.gamma_multiply(0.88_f32),
        );
        painter.text(
            egui::pos2(canvas.left() + key_ruler_w * 0.5_f32, ruler_rect.center().y),
            Align2::CENTER_CENTER,
            "KEY",
            FontId::new(9.5_f32, theme::font_mono_bold()),
            p.muted,
        );

        let row_h = plot.height() / f32::from(rows);
        let y_for_pitch = |pitch: u8| plot.top() + f32::from(high - pitch) * row_h;

        // Vertical Piano-Key Left Ruler + pitch row stripes
        let white_key_fill = if dark {
            Color32::from_rgb(218, 214, 204)
        } else {
            Color32::from_rgb(252, 250, 245)
        };
        let black_key_fill = if dark {
            Color32::from_rgb(30, 32, 36)
        } else {
            Color32::from_rgb(44, 46, 50)
        };
        let black_row_bg = if dark {
            Color32::from_rgba_unmultiplied(0, 0, 0, 42)
        } else {
            Color32::from_rgba_unmultiplied(90, 86, 78, 22)
        };

        for pitch in low..=high {
            let py = y_for_pitch(pitch);
            let is_black = matches!(pitch % 12, 1 | 3 | 6 | 8 | 10);
            let row_rect = Rect::from_min_size(
                egui::pos2(plot.left(), py),
                egui::vec2(plot.width(), row_h),
            );
            if is_black {
                painter.rect_filled(row_rect, 0, black_row_bg);
            }
            if pitch % 12 == 0 {
                // Octave divider line at bottom of C row (between B and C)
                painter.hline(
                    plot.x_range(),
                    py + row_h,
                    Stroke::new(0.85_f32, p.border.gamma_multiply(0.85_f32)),
                );
            }

            // Piano key in left gutter
            let full_key = Rect::from_min_size(
                egui::pos2(canvas.left() + 1.0_f32, py),
                egui::vec2(key_ruler_w - 2.0_f32, row_h),
            );
            painter.rect_filled(full_key, 0, white_key_fill);
            if is_black {
                let black_key = Rect::from_min_size(
                    egui::pos2(canvas.left() + 1.0_f32, py + 0.3_f32),
                    egui::vec2((key_ruler_w - 2.0_f32) * 0.62_f32, (row_h - 0.6_f32).max(1.0_f32)),
                );
                painter.rect_filled(black_key, 1, black_key_fill);
            }
            painter.hline(
                full_key.x_range(),
                py + row_h,
                Stroke::new(0.5_f32, Color32::from_rgba_unmultiplied(120, 118, 112, 90)),
            );
            if pitch % 12 == 0 {
                let c_label = format!("C{}", i16::from(pitch) / 12 - 1);
                let c_fg = p.ink_on(Color32::from_rgb(38, 38, 34), white_key_fill);
                painter.text(
                    egui::pos2(full_key.right() - 3.0_f32, py + row_h * 0.5_f32),
                    Align2::RIGHT_CENTER,
                    c_label,
                    FontId::monospace(row_h.clamp(8.0_f32, 10.5_f32)),
                    c_fg,
                );
            }
        }

        // Beat / Bar Ruler Gridlines
        let x_for_tick = |tick: f64| -> f32 {
            plot.left() + ((tick - tick_start) / visible_ticks) as f32 * plot.width()
        };

        if let Some(tpb) = self.ticks_per_beat {
            let beat_ticks = f64::from(tpb.max(1));
            let beats_per_bar = f64::from(self.time_sig.0.max(1));
            let bar_ticks = beat_ticks * beats_per_bar;
            let visible_beats = visible_ticks / beat_ticks;
            let px_per_beat = plot.width() as f64 / visible_beats.max(0.01);

            let (major_step, minor_step) = if px_per_beat >= 46.0 {
                (bar_ticks, Some(beat_ticks))
            } else if px_per_beat * beats_per_bar >= 54.0 {
                (bar_ticks, None)
            } else {
                let mult = ((64.0 / (px_per_beat * beats_per_bar).max(0.1)).ceil() as u64)
                    .next_power_of_two()
                    .max(2);
                (bar_ticks * mult as f64, None)
            };

            if let Some(mstep) = minor_step {
                let mut t = (tick_start / mstep).ceil() * mstep;
                let mut guard = 0usize;
                while t <= tick_end + 0.5 && guard < 260 {
                    guard += 1;
                    let x = x_for_tick(t);
                    if x >= plot.left() && x <= plot.right() {
                        painter.vline(
                            x,
                            plot.top()..=plot.bottom(),
                            Stroke::new(0.55_f32, p.hairline.gamma_multiply(0.55_f32)),
                        );
                    }
                    t += mstep;
                }
            }

            let mut t = (tick_start / major_step).ceil() * major_step;
            let mut guard = 0usize;
            while t <= tick_end + 0.5 && guard < 160 {
                guard += 1;
                let x = x_for_tick(t);
                if x >= plot.left() - 1.0_f32 && x <= plot.right() + 1.0_f32 {
                    painter.vline(
                        x,
                        plot.top()..=plot.bottom(),
                        Stroke::new(0.9_f32, p.border.gamma_multiply(0.85_f32)),
                    );
                    let bar_num = (t / bar_ticks).round() as u64 + 1;
                    painter.text(
                        egui::pos2(x + 3.0_f32, ruler_rect.center().y),
                        Align2::LEFT_CENTER,
                        format!("Bar {bar_num}"),
                        FontId::monospace(10.0_f32),
                        p.muted,
                    );
                }
                t += major_step;
            }
        } else {
            // Fallback ruler for SMPTE timecode MIDI
            for i in 0..=8 {
                let frac = i as f64 / 8.0;
                let t = tick_start + visible_ticks * frac;
                let x = plot.left() + frac as f32 * plot.width();
                painter.vline(
                    x,
                    plot.top()..=plot.bottom(),
                    Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.75_f32)),
                );
                if i < 8 {
                    painter.text(
                        egui::pos2(x + 3.0_f32, ruler_rect.center().y),
                        Align2::LEFT_CENTER,
                        format!("{}t", t.round() as u64),
                        FontId::monospace(10.0_f32),
                        p.muted,
                    );
                }
            }
        }

        // Ruler borders
        painter.hline(
            canvas.x_range(),
            ruler_rect.bottom(),
            Stroke::new(0.85_f32, p.border),
        );
        painter.vline(
            plot.left(),
            canvas.top()..=canvas.bottom(),
            Stroke::new(1.0_f32, p.border),
        );

        // Paint visible notes with O(log N + visible) binary-searched slice & velocity shading
        let plot_painter = ui.painter().with_clip_rect(plot);
        let pointer = response.hover_pos();
        let mut hovered_note: Option<(&Note, Rect)> = None;

        let tick_start_u64 = tick_start.floor().max(0.0) as u64;
        let tick_end_u64 = tick_end.ceil().max(0.0) as u64;
        let hi_idx = self.notes.partition_point(|n| n.start <= tick_end_u64);
        let lo_by_prefix = self
            .prefix_max_end
            .partition_point(|&max_end| max_end < tick_start_u64);
        let earliest_start = tick_start_u64.saturating_sub(self.max_note_len);
        let lo_by_len = self.notes.partition_point(|n| n.start < earliest_start);
        let lo_idx = lo_by_prefix.max(lo_by_len).min(hi_idx);

        for n in &self.notes[lo_idx..hi_idx] {
            if !is_track_visible(n.track, &state) {
                continue;
            }
            if (n.end as f64) < tick_start || (n.start as f64) > tick_end {
                continue;
            }
            let x0 = x_for_tick(n.start as f64);
            let x1 = x_for_tick(n.end as f64).max(x0 + 2.5_f32);
            let py = y_for_pitch(n.pitch);
            let note_rect = Rect::from_min_max(
                egui::pos2(x0, py + 0.6_f32),
                egui::pos2(x1, py + (row_h - 0.6_f32).max(1.5_f32)),
            );

            let base_hue = track_hues[n.track % track_hues.len()];
            let vel_norm = (f32::from(n.velocity) / 127.0_f32).clamp(0.05_f32, 1.0_f32);
            let alpha = 0.38_f32 + 0.62_f32 * vel_norm;
            let note_fill = p
                .ink_on(base_hue, p.plinth)
                .lerp_to_gamma(base_hue, if dark { 0.45_f32 } else { 0.35_f32 })
                .gamma_multiply(alpha);

            plot_painter.rect_filled(note_rect, 2, note_fill);
            if note_rect.width() >= 4.0_f32 && note_rect.height() >= 3.0_f32 {
                plot_painter.rect_stroke(
                    note_rect,
                    2,
                    Stroke::new(0.65_f32, base_hue.gamma_multiply(0.95_f32)),
                    StrokeKind::Inside,
                );
            }

            if pointer.is_some_and(|pos| plot.contains(pos) && note_rect.contains(pos)) {
                hovered_note = Some((n, note_rect));
            }
        }

        // Highlight hovered note & paint crisp note telemetry HUD
        if let Some((n, rect)) = hovered_note {
            plot_painter.rect_stroke(
                rect.expand(0.5_f32),
                2,
                Stroke::new(1.5_f32, if dark { Color32::WHITE } else { p.text }),
                StrokeKind::Outside,
            );
            let note_name = midi_note_name(n.pitch);
            let hud = format!(
                "{note_name} ({}) · vel {} · {}",
                n.pitch, n.velocity, self.tracks[n.track]
            );
            paint_overlay_hud(
                &painter,
                egui::pos2(plot.right() - 8.0_f32, plot.top() + 8.0_f32),
                Align2::RIGHT_TOP,
                &hud,
                p,
                dark,
            );
        }

        // Crisp single-stroke plinth frame
        painter.rect_stroke(canvas, 7, Stroke::new(1.0_f32, p.border), StrokeKind::Inside);

        // Musical note name tooltip on hover
        if let Some((n, _)) = hovered_note {
            let note_name = midi_note_name(n.pitch);
            let dur_info = if let Some(tpb) = self.ticks_per_beat {
                let beats = (n.end.saturating_sub(n.start)) as f64 / f64::from(tpb.max(1));
                format!(" · {beats:.2} beats")
            } else {
                String::new()
            };
            response.on_hover_text(format!(
                "{note_name} ({}) · vel {}\n{} · ticks {}–{}{dur_info}",
                n.pitch, n.velocity, self.tracks[n.track], n.start, n.end
            ));
        }

        // Clickable Track Solo / Mute Filter Chips
        ui.add_space(6.0_f32);
        let any_filtered = state.solo.is_some() || state.muted.iter().any(|&m| m);
        ui.horizontal_wrapped(|ui| {
            if any_filtered
                && ui
                    .add(
                        egui::Button::new(
                            design::medium("Show all", theme::SMALL_TEXT)
                                .color(p.ink_on(p.accent, p.header)),
                        )
                        .small(),
                    )
                    .on_hover_text("Clear all track mute and solo filters")
                    .clicked()
            {
                state.solo = None;
                for m in &mut state.muted {
                    *m = false;
                }
            }
            for (index, track) in self.tracks.iter().enumerate() {
                let note_count = self.track_note_counts.get(index).copied().unwrap_or(0);
                if note_count == 0 && self.tracks.len() > 6 {
                    continue;
                }
                let hue = track_hues[index % track_hues.len()];
                let visible = is_track_visible(index, &state);
                let is_solo = state.solo == Some(index);

                let chip_bg = if is_solo {
                    p.panel
                        .lerp_to_gamma(hue, if dark { 0.30_f32 } else { 0.20_f32 })
                } else if visible {
                    p.panel
                        .lerp_to_gamma(hue, if dark { 0.14_f32 } else { 0.09_f32 })
                } else {
                    p.field
                };
                let fg = if visible {
                    p.ink_on(hue, chip_bg)
                } else {
                    p.muted
                };
                let dot = if visible { "●" } else { "○" };
                let label = format!("{dot} {track} ({note_count})");

                let chip_rt = if is_solo {
                    design::semibold(label, 12.0_f32).color(fg)
                } else if visible {
                    design::medium(label, 12.0_f32).color(fg)
                } else {
                    RichText::new(label).size(12.0_f32).color(fg)
                };
                let chip_resp = ui
                    .add(
                        egui::Button::new(chip_rt)
                            .fill(chip_bg)
                            .stroke(Stroke::new(
                                if is_solo { 1.25_f32 } else { 0.75_f32 },
                                if is_solo {
                                    hue
                                } else if visible {
                                    hue.gamma_multiply(0.45_f32)
                                } else {
                                    p.hairline
                                },
                            ))
                            .small(),
                    )
                    .on_hover_text(
                        "Click to mute/unmute track · Right-click or press S to solo",
                    );
                if chip_resp.clicked() {
                    if state.solo == Some(index) {
                        state.solo = None;
                    } else if state.solo.is_some() {
                        state.solo = Some(index);
                    } else if let Some(slot) = state.muted.get_mut(index) {
                        *slot = !*slot;
                    }
                } else if chip_resp.secondary_clicked() {
                    state.solo = if is_solo { None } else { Some(index) };
                }

                let solo_rt = if is_solo {
                    design::mono_bold("S", 10.5_f32).color(sel_ink)
                } else {
                    RichText::new("S")
                        .monospace()
                        .size(10.5_f32)
                        .color(p.muted)
                };
                let solo_btn = ui
                    .add(egui::Button::new(solo_rt).small().selected(is_solo))
                    .on_hover_text(if is_solo {
                        "Unsolo track"
                    } else {
                        "Solo this track"
                    });
                if solo_btn.clicked() {
                    state.solo = if is_solo { None } else { Some(index) };
                }
            }
        });
        if bottom_reserve > 0.0_f32 {
            ui.add_space(bottom_reserve);
        }

        ui.data_mut(|d| d.insert_temp(state_id, state));
    }
}

// ---------------------------------------------------------------------------
// FFT & Spectral Analysis Helpers
// ---------------------------------------------------------------------------

fn envelope_y_pair(center_y: f32, lo: f32, hi: f32, half_h: f32) -> (f32, f32) {
    let y_hi = center_y - hi * half_h;
    let y_lo = center_y - lo * half_h;
    if (y_lo - y_hi).abs() < 1.0_f32 {
        (center_y - 0.5_f32, center_y + 0.5_f32)
    } else {
        (y_hi.min(y_lo), y_hi.max(y_lo))
    }
}

fn fft_in_place(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while (j & bit) != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let angle = -std::f64::consts::TAU / (len as f64);
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();
        let mut i = 0usize;
        while i < n {
            let mut w_re = 1.0_f64;
            let mut w_im = 0.0_f64;
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let v_re = re[i + k + half] * w_re - im[i + k + half] * w_im;
                let v_im = re[i + k + half] * w_im + im[i + k + half] * w_re;
                re[i + k] = u_re + v_re;
                im[i + k] = u_im + v_im;
                re[i + k + half] = u_re - v_re;
                im[i + k + half] = u_im - v_im;
                let next_w_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_w_re;
            }
            i += len;
        }
        len <<= 1;
    }
}

type LogSpectrumResult = (Vec<SpectrumBin>, f32, f32, Option<(f32, f32)>);

fn compute_log_spectrum(
    windows: &[Vec<f32>],
    win_lens: &[usize],
    sample_rate: u32,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<LogSpectrumResult, String> {
    if sample_rate < 40 || windows.is_empty() {
        return Ok((Vec::new(), 20.0_f32, 20_000.0_f32, None));
    }
    let half_bins = FFT_SIZE / 2 + 1;
    let mut power_acc = vec![0.0_f64; half_bins];
    let mut active_windows = 0usize;
    let mut re = vec![0.0_f64; FFT_SIZE];
    let mut im = vec![0.0_f64; FFT_SIZE];

    // Prefer windows containing non-trivial signal energy so clips with quiet intros/outros
    // still reveal their true spectral distribution.
    let mut has_audible_window = false;
    for (win, &len) in windows.iter().zip(win_lens) {
        let n = len.min(win.len());
        if n > 0 && win[..n].iter().any(|&s| s.abs() > 1e-5_f32) {
            has_audible_window = true;
            break;
        }
    }

    for (win, &len) in windows.iter().zip(win_lens) {
        if is_cancelled() {
            return Err("Preview cancelled.".to_owned());
        }
        let n = len.min(win.len()).min(FFT_SIZE);
        if n == 0 {
            continue;
        }
        if has_audible_window && !win[..n].iter().any(|&s| s.abs() > 1e-5_f32) {
            continue;
        }

        re.fill(0.0_f64);
        im.fill(0.0_f64);
        let mut hann_sum = 0.0_f64;
        if n == 1 {
            re[0] = f64::from(win[0]);
            hann_sum = 1.0_f64;
        } else {
            let denom = (n - 1) as f64;
            for idx in 0..n {
                let w = 0.5_f64 * (1.0_f64 - (std::f64::consts::TAU * idx as f64 / denom).cos());
                re[idx] = f64::from(win[idx]) * w;
                hann_sum += w;
            }
        }
        let norm = hann_sum.max(1.0_f64);
        fft_in_place(&mut re, &mut im);

        for k in 0..half_bins {
            let mag = re[k].hypot(im[k]) / norm;
            let single_sided = if k == 0 || k == half_bins - 1 {
                mag
            } else {
                2.0_f64 * mag
            };
            power_acc[k] += single_sided * single_sided;
        }
        active_windows += 1;
    }

    if active_windows == 0 {
        return Ok((Vec::new(), 20.0_f32, sample_rate as f32 * 0.5_f32, None));
    }

    let inv_w = 1.0_f64 / active_windows as f64;
    let linear_mag: Vec<f32> = power_acc
        .into_iter()
        .map(|p_sum| (p_sum * inv_w).sqrt() as f32)
        .collect();

    let nyquist = (sample_rate as f32 * 0.5_f32).max(20.0_f32);
    let f_min = 20.0_f32.min(nyquist * 0.05_f32).max(1.0_f32);
    let bin_hz = (sample_rate as f32) / (FFT_SIZE as f32);
    let ratio = (nyquist / f_min).max(1.01_f32);

    let mut bins = Vec::with_capacity(SPECTRUM_BINS);
    let mut peak_pair: Option<(f32, f32)> = None;

    for i in 0..SPECTRUM_BINS {
        let f_lo = f_min * ratio.powf(i as f32 / SPECTRUM_BINS as f32);
        let f_hi = f_min * ratio.powf((i + 1) as f32 / SPECTRUM_BINS as f32);
        let f_center = (f_lo * f_hi).sqrt();

        let k_lo_f = (f_lo / bin_hz).clamp(0.0_f32, (half_bins - 1) as f32);
        let k_hi_f = (f_hi / bin_hz).clamp(k_lo_f, (half_bins - 1) as f32);
        let k_lo = k_lo_f.ceil() as usize;
        let k_hi = k_hi_f.floor() as usize;

        let mag = if k_lo <= k_hi {
            let mut m = 0.0_f32;
            for &val in &linear_mag[k_lo..=k_hi] {
                m = m.max(val);
            }
            m
        } else {
            // Narrow low-frequency log band: linearly interpolate at the band center frequency.
            let kf = (f_center / bin_hz).clamp(0.0_f32, (half_bins - 1) as f32);
            let k0 = (kf.floor() as usize).min(half_bins - 1);
            let k1 = (k0 + 1).min(half_bins - 1);
            let t = kf - k0 as f32;
            linear_mag[k0] * (1.0_f32 - t) + linear_mag[k1] * t
        };

        let db = if mag < 1e-6_f32 {
            SPEC_FLOOR_DB
        } else {
            (20.0_f32 * mag.log10()).clamp(SPEC_FLOOR_DB, 0.0_f32)
        };
        if db > SPEC_FLOOR_DB + 4.0_f32
            && peak_pair.is_none_or(|(_, best_db)| db > best_db)
        {
            peak_pair = Some((f_center, db));
        }
        bins.push(SpectrumBin {
            freq_lo: f_lo,
            freq_hi: f_hi,
            db,
        });
    }

    Ok((bins, f_min, nyquist, peak_pair))
}

// ---------------------------------------------------------------------------
// Formatting & Visual Helpers
// ---------------------------------------------------------------------------

fn midi_note_name(pitch: u8) -> String {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    let octave = i16::from(pitch) / 12 - 1;
    format!("{}{octave}", NAMES[usize::from(pitch % 12)])
}

fn format_dbfs(amp: f32) -> String {
    if amp < 1e-6_f32 {
        "-∞ dBFS".to_owned()
    } else {
        let db = 20.0_f32 * amp.log10();
        format!("{db:.1} dBFS")
    }
}

fn format_crest_db(peak: f32, rms: f32) -> String {
    if peak < 1e-6_f32 || rms < 1e-6_f32 {
        "— dB".to_owned()
    } else {
        let crest = (20.0_f32 * (peak / rms).log10()).max(0.0_f32);
        format!("{crest:.1} dB")
    }
}

fn format_freq_hz(hz: f32) -> String {
    if hz >= 10_000.0_f32 {
        format!("{:.1} kHz", hz / 1000.0_f32)
    } else if hz >= 1000.0_f32 {
        format!("{:.2} kHz", hz / 1000.0_f32)
    } else if hz >= 100.0_f32 {
        format!("{hz:.0} Hz")
    } else {
        format!("{hz:.1} Hz")
    }
}

fn choose_nice_time_step(visible_secs: f64, width_px: f32) -> f64 {
    let target_ticks = ((width_px / 92.0_f32).clamp(2.0_f32, 16.0_f32)) as f64;
    let raw = visible_secs / target_ticks;
    const STEPS: &[f64] = &[
        0.0005, 0.001, 0.002, 0.005, 0.01, 0.02, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0,
        30.0, 60.0, 120.0, 300.0, 600.0,
    ];
    for &step in STEPS {
        if step >= raw {
            return step;
        }
    }
    raw.max(600.0)
}

fn format_ruler_time(secs: f64, step: f64) -> String {
    if secs < 0.0 {
        return "0s".to_owned();
    }
    if step < 0.05 {
        format!("{:.0} ms", secs * 1000.0)
    } else if secs >= 60.0 {
        if step >= 1.0 {
            let total_s = secs.round() as u64;
            format!("{}:{:02}", total_s / 60, total_s % 60)
        } else {
            let total_tenths = (secs * 10.0).round() as u64;
            let mins = total_tenths / 600;
            let rem_tenths = total_tenths % 600;
            format!("{mins}:{:02}.{}", rem_tenths / 10, rem_tenths % 10)
        }
    } else if step >= 1.0 {
        format!("{secs:.0}s")
    } else {
        format!("{secs:.2}s")
    }
}

fn format_hover_time(secs: f64) -> String {
    if secs < 1.0 {
        format!("{:.1} ms", secs * 1000.0)
    } else if secs >= 60.0 {
        let mins = (secs / 60.0).floor() as u64;
        let rem = secs - mins as f64 * 60.0;
        format!("{mins}:{rem:06.3}")
    } else {
        format!("{secs:.3} s")
    }
}

fn format_duration_long(secs: f64) -> String {
    if secs >= 60.0 {
        let mins = (secs / 60.0).floor() as u64;
        let rem = secs - mins as f64 * 60.0;
        format!("{mins}:{rem:05.2}")
    } else {
        format!("{secs:.2} s")
    }
}

fn format_u64(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn sound_pill(ui: &mut Ui, text: &str, color: Color32, p: theme::Palette) {
    let ink = p.ink_on(color, p.plinth);
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(0.75_f32, p.hairline))
        .corner_radius(5)
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            let rt = if color != p.muted {
                design::mono_bold(text, 11.5_f32).color(ink)
            } else {
                RichText::new(text)
                    .monospace()
                    .size(11.5_f32)
                    .color(ink)
            };
            ui.add(
                egui::Label::new(rt)
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            );
        });
}

fn format_bitrate_bps(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.2} Mbps", bps as f64 / 1_000_000.0)
    } else if bps >= 1_000 {
        format!("{} kbps", (bps + 500) / 1_000)
    } else {
        format!("{bps} bps")
    }
}

fn channel_layout_short(channels: u16) -> String {
    match channels {
        1 => "Mono".to_owned(),
        2 => "Stereo".to_owned(),
        n => format!("{n} ch"),
    }
}

fn sound_pill_tip(ui: &mut Ui, text: &str, color: Color32, p: theme::Palette, tip: &str) {
    let ink = p.ink_on(color, p.plinth);
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(0.75_f32, p.hairline))
        .corner_radius(5)
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            let rt = if color != p.muted {
                design::mono_bold(text, 11.5_f32).color(ink)
            } else {
                RichText::new(text)
                    .monospace()
                    .size(11.5_f32)
                    .color(ink)
            };
            ui.add(
                egui::Label::new(rt)
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            )
            .on_hover_text(tip);
        });
}

fn paint_overlay_hud(
    painter: &egui::Painter,
    anchor: Pos2,
    align: Align2,
    text: &str,
    p: theme::Palette,
    dark: bool,
) {
    let bg = if dark {
        Color32::from_rgba_unmultiplied(20, 22, 26, 232)
    } else {
        Color32::from_rgba_unmultiplied(250, 248, 242, 238)
    };
    let fg = p.ink_on(p.text, bg);
    let galley = painter.layout_no_wrap(
        text.to_owned(),
        FontId::new(10.5_f32, theme::font_mono_bold()),
        fg,
    );
    let size = galley.size() + egui::vec2(12.0_f32, 6.0_f32);
    let min = egui::pos2(
        match align.x() {
            egui::Align::Min => anchor.x,
            egui::Align::Center => anchor.x - size.x * 0.5_f32,
            egui::Align::Max => anchor.x - size.x,
        },
        match align.y() {
            egui::Align::Min => anchor.y,
            egui::Align::Center => anchor.y - size.y * 0.5_f32,
            egui::Align::Max => anchor.y - size.y,
        },
    );
    let pill = Rect::from_min_size(min, size);
    painter.rect_filled(pill, 5, bg);
    painter.rect_stroke(pill, 5, Stroke::new(0.75_f32, p.border), StrokeKind::Inside);
    painter.galley(
        egui::pos2(pill.left() + 6.0_f32, pill.center().y - galley.size().y * 0.5_f32),
        galley,
        fg,
    );
}

// ---------------------------------------------------------------------------
// First-class `RendererRegistry` wrappers for WAV (`builtin.audio_wave`)
// and Standard MIDI (`builtin.midi_score`)
// ---------------------------------------------------------------------------

pub(super) fn register_pcm_wave_builder() {
    super::renderers::plugins::register_pcm_wave_view_builder(
        renderer_adapter::build_pcm_wave_view,
    );
}

pub(crate) fn wav_renderer() -> std::sync::Arc<dyn crate::desktop::renderers::FileRenderer> {
    register_pcm_wave_builder();
    renderer_adapter::wav_renderer()
}

pub(crate) fn midi_renderer() -> std::sync::Arc<dyn crate::desktop::renderers::FileRenderer> {
    renderer_adapter::midi_renderer()
}

mod renderer_adapter {
    use super::{
        channel_layout_short, format_bitrate_bps, format_crest_db, format_dbfs,
        format_duration_long, format_u64, Score, ScoreViewState, TimeViewportState, Wave,
    };
    use crate::desktop::{
        renderers::{
            plugins::AudioSourceMeta, FileProbe, FileRenderer, MetadataChip, RenderInput,
            RenderProfile, RenderedView, RendererDescriptor, RendererGroup, ShellAction,
            ViewCapabilities, ViewCommand,
        },
        theme,
    };
    use eframe::egui::{self, Ui};
    use std::{
        io::{BufReader, Cursor, Read},
        sync::Arc,
    };

    const MAX_WAV_BYTES: u64 = 64 * 1024 * 1024;
    const MAX_MIDI_BYTES: u64 = 16 * 1024 * 1024;

    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_pcm_wave_view(
        reader: &mut dyn Read,
        decode_rate: u32,
        decode_channels: u16,
        estimated_frames: u64,
        meta: AudioSourceMeta,
        renderer_id: &'static str,
        renderer_label: &'static str,
        is_cancelled: &dyn Fn() -> bool,
        was_capped: &dyn Fn() -> bool,
    ) -> Result<Box<dyn RenderedView>, String> {
        let wave = Wave::from_pcm_reader(
            reader,
            decode_rate,
            decode_channels,
            estimated_frames,
            Some(meta),
            is_cancelled,
            was_capped,
        )?;
        Ok(Box::new(WaveRenderedView {
            wave,
            renderer_id,
            renderer_label,
        }))
    }

    pub(super) fn wav_renderer() -> Arc<dyn FileRenderer> {
        Arc::new(WavRenderer::new())
    }

    pub(super) fn midi_renderer() -> Arc<dyn FileRenderer> {
        Arc::new(MidiRenderer::new())
    }

    struct WavRenderer {
        descriptor: RendererDescriptor,
    }

    impl WavRenderer {
        fn new() -> Self {
            Self {
                descriptor: RendererDescriptor::builtin(
                    "builtin.audio_wave",
                    "Audio Waveform",
                    RendererGroup::Visual,
                    92,
                    Some(MAX_WAV_BYTES),
                    true,
                    "Multi-channel PCM WAV audio waveform inspector with timeline zoom, pan, and dBFS telemetry",
                ),
            }
        }
    }

    impl FileRenderer for WavRenderer {
        fn descriptor(&self) -> &RendererDescriptor {
            &self.descriptor
        }

        fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
            let mime = probe
                .declared_mime
                .split(';')
                .next()
                .map(str::trim)
                .unwrap_or("");
            let matched = probe.format_id.eq_ignore_ascii_case("wav")
                || probe.ext.eq_ignore_ascii_case("wav")
                || mime.eq_ignore_ascii_case("audio/wav")
                || mime.eq_ignore_ascii_case("audio/x-wav")
                || mime.eq_ignore_ascii_case("audio/wave")
                || mime.eq_ignore_ascii_case("audio/vnd.wave");
            matched.then_some(92)
        }

        fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
            let cancel = super::super::native_preview::Cancellation::default();
            let wave = if let Some(buf) = &input.bytes {
                if (buf.len() as u64) > MAX_WAV_BYTES {
                    return Err("WAV audio file exceeds the 64 MiB preview limit.".into());
                }
                Wave::read(Cursor::new(&**buf), &cancel)?
            } else if let Some(path) = &input.path {
                let file = ai_personas::platform::open_nonblocking_read(path)
                    .map_err(|e| format!("Could not open WAV audio file: {e}"))?;
                let meta = file
                    .metadata()
                    .map_err(|e| format!("Could not read WAV metadata: {e}"))?;
                if !meta.is_file() {
                    return Err("Select a regular file.".into());
                }
                if meta.len() > MAX_WAV_BYTES {
                    return Err("WAV audio file exceeds the 64 MiB preview limit.".into());
                }
                Wave::read(BufReader::new(file.take(MAX_WAV_BYTES)), &cancel)?
            } else {
                return Err("No file path or byte buffer available for WAV preview.".into());
            };
            Ok(Box::new(WaveRenderedView {
                wave,
                renderer_id: "builtin.audio_wave",
                renderer_label: "Audio Waveform",
            }))
        }
    }

    struct WaveRenderedView {
        wave: Wave,
        renderer_id: &'static str,
        renderer_label: &'static str,
    }

    impl RenderedView for WaveRenderedView {
        fn renderer_id(&self) -> &str {
            self.renderer_id
        }

        fn label(&self) -> &str {
            self.renderer_label
        }

        fn capabilities(&self) -> ViewCapabilities {
            ViewCapabilities {
                searchable: false,
                copyable: true,
                zoomable: true,
                wrappable: false,
            }
        }

        fn has_own_hud(&self) -> bool {
            true
        }

        fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
            match cmd {
                ViewCommand::Copy => {
                    ctx.copy_text(self.wave.stats_summary());
                }
                ViewCommand::ResetZoom => {
                    let state_id = egui::Id::new(("sound-wave-view", self.wave.id));
                    ctx.data_mut(|d| {
                        if let Some(mut vp) = d.get_temp::<TimeViewportState>(state_id) {
                            vp.reset();
                            d.insert_temp(state_id, vp);
                        }
                    });
                }
                ViewCommand::Find(_) | ViewCommand::ToggleWrap => {}
            }
        }

        fn metadata_chips(&self) -> Vec<MetadataChip> {
            let mut chips = Vec::with_capacity(10);
            if let Some(meta) = &self.wave.source_meta {
                if meta.is_audio_only_video_container {
                    chips.push(MetadataChip::tinted(
                        format!("{} (audio)", meta.format_tag),
                        theme::ACCENT,
                    ));
                    chips.push(MetadataChip::plain("Audio-only"));
                } else {
                    chips.push(MetadataChip::tinted(
                        meta.format_tag.clone(),
                        theme::ACCENT,
                    ));
                }
                if !meta.codec_label.is_empty()
                    && !meta.codec_label.eq_ignore_ascii_case(&meta.format_tag)
                {
                    chips.push(MetadataChip::plain(meta.codec_label.clone()));
                }
                if let Some(bps) = meta.bitrate_bps {
                    chips.push(MetadataChip::plain(format_bitrate_bps(bps)));
                }
                let display_rate = meta.source_sample_rate.unwrap_or(self.wave.rate);
                let display_channels = meta.source_channels.unwrap_or(self.wave.channels);
                let rate_resampled = meta
                    .source_sample_rate
                    .is_some_and(|orig| orig != self.wave.rate);
                let channels_downmixed = meta
                    .source_channels
                    .is_some_and(|orig| orig != self.wave.channels);
                chips.push(MetadataChip::plain(format!(
                    "{} Hz",
                    format_u64(u64::from(display_rate))
                )));
                if rate_resampled || channels_downmixed {
                    chips.push(MetadataChip::tinted(
                        format!("Analyzed @ {} Hz", format_u64(u64::from(self.wave.rate))),
                        crate::desktop::renderers::chrome_kit::AMBER_TONE,
                    ));
                }
                if channels_downmixed {
                    chips.push(MetadataChip::plain(format!(
                        "{} ({} ch analyzed)",
                        channel_layout_short(display_channels),
                        self.wave.channels
                    )));
                } else {
                    chips.push(MetadataChip::plain(channel_layout_short(display_channels)));
                }
            } else {
                let fmt = format!(
                    "{}-bit {}",
                    self.wave.bits_per_sample,
                    if self.wave.is_float { "Float" } else { "PCM" }
                );
                chips.push(MetadataChip::tinted("WAV", theme::ACCENT));
                chips.push(MetadataChip::plain(format!(
                    "{} Hz",
                    format_u64(u64::from(self.wave.rate))
                )));
                chips.push(MetadataChip::plain(fmt));
                chips.push(MetadataChip::plain(channel_layout_short(self.wave.channels)));
            }
            chips.push(MetadataChip::plain(format_duration_long(
                self.wave.duration,
            )));
            chips.push(MetadataChip::plain(format!(
                "Peak {}",
                format_dbfs(self.wave.peak_abs)
            )));
            chips.push(MetadataChip::plain(format!(
                "RMS {}",
                format_dbfs(self.wave.rms)
            )));
            chips.push(MetadataChip::plain(format!(
                "Crest {}",
                format_crest_db(self.wave.peak_abs, self.wave.rms)
            )));
            if self.wave.decoded_truncated {
                chips.push(MetadataChip::tinted(
                    "Decoded audio truncated at 64M frames",
                    crate::desktop::renderers::chrome_kit::AMBER_TONE,
                ));
            }
            chips
        }

        fn truncation_notice(&self) -> Option<String> {
            if self.wave.decoded_truncated {
                Some(
                    "Decoded audio truncated at 64M frames — waveform, duration, and FFT spectrum reflect only the decoded prefix."
                        .to_owned(),
                )
            } else {
                None
            }
        }

        fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
            self.wave.ui(ui);
        }
    }

    struct MidiRenderer {
        descriptor: RendererDescriptor,
    }

    impl MidiRenderer {
        fn new() -> Self {
            Self {
                descriptor: RendererDescriptor::builtin(
                    "builtin.midi_score",
                    "MIDI Score",
                    RendererGroup::Visual,
                    92,
                    Some(MAX_MIDI_BYTES),
                    true,
                    "Standard MIDI piano-roll score inspector with beat/bar ruler, velocity shading, and track solo/mute",
                ),
            }
        }
    }

    impl FileRenderer for MidiRenderer {
        fn descriptor(&self) -> &RendererDescriptor {
            &self.descriptor
        }

        fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
            let mime = probe
                .declared_mime
                .split(';')
                .next()
                .map(str::trim)
                .unwrap_or("");
            let matched = matches!(
                probe.format_id.to_ascii_lowercase().as_str(),
                "mid" | "midi"
            ) || matches!(probe.ext.to_ascii_lowercase().as_str(), "mid" | "midi")
                || mime.eq_ignore_ascii_case("audio/midi")
                || mime.eq_ignore_ascii_case("audio/x-midi")
                || mime.eq_ignore_ascii_case("audio/mid");
            matched.then_some(92)
        }

        fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
            let score = if let Some(buf) = &input.bytes {
                if (buf.len() as u64) > MAX_MIDI_BYTES {
                    return Err("MIDI file exceeds the 16 MiB preview limit.".into());
                }
                Score::read(buf)?
            } else {
                let (bytes, truncated) = input.read_bytes_capped(MAX_MIDI_BYTES)?;
                if truncated {
                    return Err("MIDI file exceeds the 16 MiB preview limit.".into());
                }
                Score::read(&bytes)?
            };
            Ok(Box::new(ScoreRenderedView { score }))
        }
    }

    struct ScoreRenderedView {
        score: Score,
    }

    impl ScoreRenderedView {
        fn stats_summary(&self) -> String {
            let mut lines = vec![
                format!("Notes: {}", format_u64(self.score.notes.len() as u64)),
                format!("Tracks: {}", self.score.tracks.len()),
                format!(
                    "Tempo: {:.1} BPM ({}/{}){}",
                    self.score.initial_bpm,
                    self.score.time_sig.0,
                    self.score.time_sig.1,
                    if self.score.tempo_changes > 1 {
                        format!(" · {} tempo changes", self.score.tempo_changes)
                    } else {
                        String::new()
                    }
                ),
                format!("Timing: {}", self.score.unit),
            ];
            if let Some(tpb) = self.score.ticks_per_beat {
                let beats = self.score.duration as f64 / f64::from(tpb.max(1));
                let secs = beats * (60.0 / self.score.initial_bpm.max(1.0));
                lines.push(format!("Duration: {}", format_duration_long(secs)));
            }
            lines.join("\n")
        }
    }

    impl RenderedView for ScoreRenderedView {
        fn renderer_id(&self) -> &str {
            "builtin.midi_score"
        }

        fn label(&self) -> &str {
            "MIDI Score"
        }

        fn capabilities(&self) -> ViewCapabilities {
            ViewCapabilities {
                searchable: false,
                copyable: true,
                zoomable: true,
                wrappable: false,
            }
        }

        fn has_own_hud(&self) -> bool {
            true
        }

        fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
            match cmd {
                ViewCommand::Copy => {
                    ctx.copy_text(self.stats_summary());
                }
                ViewCommand::ResetZoom => {
                    let state_id = egui::Id::new(("sound-score-view", self.score.id));
                    ctx.data_mut(|d| {
                        if let Some(mut st) = d.get_temp::<ScoreViewState>(state_id) {
                            st.vp.reset();
                            d.insert_temp(state_id, st);
                        }
                    });
                }
                ViewCommand::Find(_) | ViewCommand::ToggleWrap => {}
            }
        }

        fn metadata_chips(&self) -> Vec<MetadataChip> {
            let mut chips = vec![
                MetadataChip::tinted("MIDI", theme::BLUE),
                MetadataChip::plain(format!(
                    "{} {}",
                    format_u64(self.score.notes.len() as u64),
                    if self.score.notes.len() == 1 {
                        "note"
                    } else {
                        "notes"
                    }
                )),
                MetadataChip::plain(format!(
                    "{} {}",
                    self.score.tracks.len(),
                    if self.score.tracks.len() == 1 {
                        "track"
                    } else {
                        "tracks"
                    }
                )),
                MetadataChip::plain(format!(
                    "{:.1} BPM · {}/{}",
                    self.score.initial_bpm, self.score.time_sig.0, self.score.time_sig.1
                )),
            ];
            if let Some(tpb) = self.score.ticks_per_beat {
                let beats = self.score.duration as f64 / f64::from(tpb.max(1));
                let secs = beats * (60.0 / self.score.initial_bpm.max(1.0));
                chips.push(MetadataChip::plain(format_duration_long(secs)));
            }
            chips
        }

        fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
            self.score.ui(ui);
        }
    }
}
