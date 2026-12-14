use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::DeviceTrait;
use cpal::{BufferSize, Device, Sample, SampleFormat, Stream, StreamConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamEndpointDiag {
    pub device_name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: String,
    pub requested_buffer_frames: Option<u32>,
    pub fallback_to_default: bool,
    pub first_chunk_frames: usize,
    pub steady_chunk_frames: usize,
    pub min_chunk_frames: usize,
    pub max_chunk_frames: usize,
    pub steady_buffer_ms: f64,
    pub callbacks_observed: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioStreamDiagnostics {
    pub host_name: String,
    pub context: String,
    pub recorded_at: String,
    pub input: StreamEndpointDiag,
    pub output: StreamEndpointDiag,
    pub stream_offset_ms: f64,
    pub cpal_playback_delta_ms: Option<f64>,
    pub input_capture_lag_ms: Option<f64>,
    pub applied_latency_ms: f64,
    pub effective_latency_ms: f64,
}

#[derive(Debug, Clone)]
pub struct StreamSyncState {
    pub device_name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: String,
    pub requested_buffer_frames: Option<u32>,
    pub fallback_to_default: bool,
    pub callbacks_seen: u32,
    pub frames_seen: u64,
    pub first_chunk_frames: usize,
    pub steady_chunk_frames: usize,
    pub min_chunk_frames: usize,
    pub max_chunk_frames: usize,
    /// Shared monotonic epoch for wall-clock (QPC) stream alignment on Windows WASAPI.
    pub epoch: Instant,
    /// Estimated wall-clock time (ms relative to `epoch`) corresponding to frame 0 of this stream.
    pub origin_wall_ms: Option<f64>,
    /// Estimated cpal::StreamInstant corresponding to frame 0 (primary on macOS/CoreAudio).
    pub origin_instant: Option<cpal::StreamInstant>,
    /// Diagnostic: wall-clock arrival times (ms since `epoch`) of the first 3 callbacks.
    pub first_cb_wall_ms: Vec<f64>,
    /// Diagnostic: for input, `callback - capture` (ms); for output, `playback - callback` (ms).
    pub ts_delta_ms: Option<f64>,
}

impl StreamSyncState {
    pub fn new(
        device_name: String,
        sample_rate: u32,
        channels: u16,
        sample_format: SampleFormat,
        requested_buffer_frames: Option<u32>,
        fallback_to_default: bool,
        epoch: Instant,
    ) -> Self {
        Self {
            device_name,
            sample_rate,
            channels,
            sample_format: format!("{sample_format:?}"),
            requested_buffer_frames,
            fallback_to_default,
            callbacks_seen: 0,
            frames_seen: 0,
            first_chunk_frames: 0,
            steady_chunk_frames: 0,
            min_chunk_frames: usize::MAX,
            max_chunk_frames: 0,
            epoch,
            origin_wall_ms: None,
            origin_instant: None,
            first_cb_wall_ms: Vec::with_capacity(3),
            ts_delta_ms: None,
        }
    }

    pub fn record_input(&mut self, chunk_frames: usize, ts: cpal::InputStreamTimestamp) {
        if chunk_frames == 0 {
            return;
        }
        let now_ms = self.epoch.elapsed().as_secs_f64() * 1000.0;
        let frames_before = self.frames_seen;
        self.callbacks_seen = self.callbacks_seen.saturating_add(1);
        self.frames_seen = self.frames_seen.saturating_add(chunk_frames as u64);

        if self.first_cb_wall_ms.len() < 3 {
            self.first_cb_wall_ms.push((now_ms * 100.0).round() / 100.0);
        }

        if self.callbacks_seen == 1 {
            self.first_chunk_frames = chunk_frames;
        }
        self.steady_chunk_frames = chunk_frames;
        self.min_chunk_frames = self.min_chunk_frames.min(chunk_frames);
        self.max_chunk_frames = self.max_chunk_frames.max(chunk_frames);

        if self.sample_rate > 0 {
            if self.callbacks_seen <= 3 {
                let offset_dur =
                    Duration::from_secs_f64((frames_before as f64) / (self.sample_rate as f64));
                let lag = signed_duration_ms(ts.capture, ts.callback);
                if let Some(lag_ms) = lag {
                    if lag_ms.abs() <= 500.0 {
                        self.ts_delta_ms = Some(lag_ms);
                    }
                }
                if let Some(origin) = ts.capture.checked_sub(offset_dur) {
                    if lag.map(|m| m.abs() <= 500.0).unwrap_or(false) {
                        self.origin_instant = Some(origin);
                    } else if self.origin_instant.is_none() {
                        self.origin_instant = ts.callback.checked_sub(offset_dur);
                    }
                }
            }

            // Windows WASAPI QPC wall-clock anchor across settled callbacks #2..#5
            if (2..=5).contains(&self.callbacks_seen) {
                let frames_after_ms = (self.frames_seen as f64) * 1000.0 / (self.sample_rate as f64);
                let origin_ms = now_ms - frames_after_ms;
                self.origin_wall_ms = Some(match self.origin_wall_ms {
                    Some(prev) => prev.min(origin_ms),
                    None => origin_ms,
                });
            }
        }
    }

    pub fn record_output(&mut self, chunk_frames: usize, ts: cpal::OutputStreamTimestamp) {
        if chunk_frames == 0 {
            return;
        }
        let now_ms = self.epoch.elapsed().as_secs_f64() * 1000.0;
        let frames_before = self.frames_seen;
        self.callbacks_seen = self.callbacks_seen.saturating_add(1);
        self.frames_seen = self.frames_seen.saturating_add(chunk_frames as u64);

        if self.first_cb_wall_ms.len() < 3 {
            self.first_cb_wall_ms.push((now_ms * 100.0).round() / 100.0);
        }

        if self.callbacks_seen == 1 {
            self.first_chunk_frames = chunk_frames;
            self.ts_delta_ms = signed_duration_ms(ts.callback, ts.playback);
        }
        self.steady_chunk_frames = chunk_frames;
        self.min_chunk_frames = self.min_chunk_frames.min(chunk_frames);
        self.max_chunk_frames = self.max_chunk_frames.max(chunk_frames);

        if self.sample_rate > 0 {
            #[cfg(target_os = "windows")]
            {
                if self.callbacks_seen == 1 {
                    self.origin_instant = Some(ts.callback);
                } else if self.callbacks_seen <= 3 {
                    let elapsed = frames_before.saturating_sub(self.first_chunk_frames as u64);
                    let offset_dur =
                        Duration::from_secs_f64((elapsed as f64) / (self.sample_rate as f64));
                    if let Some(origin) = ts.callback.checked_sub(offset_dur) {
                        self.origin_instant = Some(origin);
                    }
                }

                // Windows WASAPI QPC wall-clock anchor across settled callbacks #2..#5
                if (2..=5).contains(&self.callbacks_seen) {
                    let elapsed = frames_before.saturating_sub(self.first_chunk_frames as u64);
                    let elapsed_ms = (elapsed as f64) * 1000.0 / (self.sample_rate as f64);
                    let origin_ms = now_ms - elapsed_ms;
                    self.origin_wall_ms = Some(match self.origin_wall_ms {
                        Some(prev) => prev.min(origin_ms),
                        None => origin_ms,
                    });
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = now_ms;
                if self.callbacks_seen == 1 {
                    let offset_dur =
                        Duration::from_secs_f64((frames_before as f64) / (self.sample_rate as f64));
                    self.origin_instant = ts.playback.checked_sub(offset_dur).or(Some(ts.callback));
                }
            }
        }
    }

    pub fn to_diag(&self) -> StreamEndpointDiag {
        let min_f = if self.min_chunk_frames == usize::MAX {
            0
        } else {
            self.min_chunk_frames
        };
        let steady_ms = if self.sample_rate > 0 {
            (self.steady_chunk_frames as f64) * 1000.0 / (self.sample_rate as f64)
        } else {
            0.0
        };
        StreamEndpointDiag {
            device_name: self.device_name.clone(),
            sample_rate: self.sample_rate,
            channels: self.channels,
            sample_format: self.sample_format.clone(),
            requested_buffer_frames: self.requested_buffer_frames,
            fallback_to_default: self.fallback_to_default,
            first_chunk_frames: self.first_chunk_frames,
            steady_chunk_frames: self.steady_chunk_frames,
            min_chunk_frames: min_f,
            max_chunk_frames: self.max_chunk_frames,
            steady_buffer_ms: (steady_ms * 100.0).round() / 100.0,
            callbacks_observed: self.callbacks_seen,
        }
    }
}

pub fn signed_duration_ms(from: cpal::StreamInstant, to: cpal::StreamInstant) -> Option<f64> {
    if let Some(d) = to.checked_duration_since(from) {
        Some(d.as_secs_f64() * 1000.0)
    } else if let Some(d) = from.checked_duration_since(to) {
        Some(-(d.as_secs_f64() * 1000.0))
    } else {
        None
    }
}

/// Computes `out_origin_0 - in_origin_0` in milliseconds.
///
/// On Windows WASAPI Shared Mode, each stream start lands on an arbitrary ring-buffer phase
/// (typically varying by 5–12 ms in 64-frame steps between runs). The QPC wall-clock anchor
/// (`origin_wall_ms`, taking the minimum across settled callbacks #2..#5 to reject OS scheduler
/// wake-up jitter) tracks this real hardware phase to within ~0.1 ms, verified by loopback logs.
///
/// On macOS (CoreAudio) and other hosts, `cpal::StreamInstant` provides true hardware host time.
pub fn compute_stream_start_offset_ms(
    in_sync: &Arc<Mutex<Option<StreamSyncState>>>,
    out_sync: &Arc<Mutex<Option<StreamSyncState>>>,
) -> Option<f64> {
    let i_guard = in_sync.lock().ok()?;
    let o_guard = out_sync.lock().ok()?;
    let i = i_guard.as_ref()?;
    let o = o_guard.as_ref()?;

    #[cfg(target_os = "windows")]
    {
        if let Some(ms) = compute_wall_stream_offset_ms(i, o) {
            return Some(ms);
        }
        if i.callbacks_seen >= 2 && o.callbacks_seen >= 2 {
            return compute_cpal_stream_offset_ms(i, o);
        }
        return None;
    }

    #[cfg(not(target_os = "windows"))]
    {
        let (Some(i_orig), Some(o_orig)) = (i.origin_instant, o.origin_instant) else {
            return None;
        };
        if let Some(ms) = signed_duration_ms(i_orig, o_orig) {
            if ms.abs() <= 500.0 {
                return Some(ms);
            }
        }
        Some(0.0)
    }
}

pub fn compute_wall_stream_offset_ms(i: &StreamSyncState, o: &StreamSyncState) -> Option<f64> {
    let (Some(i_wall), Some(o_wall)) = (i.origin_wall_ms, o.origin_wall_ms) else {
        return None;
    };
    let ms = o_wall - i_wall;
    (ms.abs() <= 500.0).then_some(ms)
}

pub fn compute_cpal_stream_offset_ms(i: &StreamSyncState, o: &StreamSyncState) -> Option<f64> {
    let (Some(i_orig), Some(o_orig)) = (i.origin_instant, o.origin_instant) else {
        return None;
    };
    signed_duration_ms(i_orig, o_orig).filter(|ms| ms.abs() <= 500.0)
}

pub fn build_and_store_diagnostics(
    context: &str,
    in_sync: &Arc<Mutex<Option<StreamSyncState>>>,
    out_sync: &Arc<Mutex<Option<StreamSyncState>>>,
    stream_offset_ms: f64,
    applied_latency_ms: f64,
    effective_latency_ms: f64,
    last_diag: &Arc<Mutex<Option<AudioStreamDiagnostics>>>,
) -> Option<String> {
    let i_state = in_sync.lock().ok().and_then(|g| g.clone())?;
    let o_state = out_sync.lock().ok().and_then(|g| g.clone())?;
    let host_name = format!("{:?}", cpal::default_host().id());
    let diag = AudioStreamDiagnostics {
        host_name: host_name.clone(),
        context: context.to_string(),
        recorded_at: chrono::Utc::now().to_rfc3339(),
        input: i_state.to_diag(),
        output: o_state.to_diag(),
        stream_offset_ms: (stream_offset_ms * 100.0).round() / 100.0,
        cpal_playback_delta_ms: o_state.ts_delta_ms.map(|v| (v * 100.0).round() / 100.0),
        input_capture_lag_ms: i_state.ts_delta_ms.map(|v| (v * 100.0).round() / 100.0),
        applied_latency_ms: (applied_latency_ms * 10.0).round() / 10.0,
        effective_latency_ms: (effective_latency_ms * 100.0).round() / 100.0,
    };

    let wall_off = compute_wall_stream_offset_ms(&i_state, &o_state)
        .map(|v| (v * 100.0).round() / 100.0);
    let cpal_off = compute_cpal_stream_offset_ms(&i_state, &o_state)
        .map(|v| (v * 100.0).round() / 100.0);
    let summary = format!(
        "audio_diag[{context}] host={host_name} | IN: '{}' {}Hz {}ch {} req={:?} first={} steady={} ({:.2}ms) min={} max={} lag={:?}ms cb={:?}ms | OUT: '{}' {}Hz {}ch {} req={:?} first={} steady={} ({:.2}ms) min={} max={} cpal_pb_delta={:?}ms cb={:?}ms | stream_offset={:.2}ms wall_offset={:?}ms cpal_offset={:?}ms applied={:.1}ms effective={:.2}ms",
        diag.input.device_name,
        diag.input.sample_rate,
        diag.input.channels,
        diag.input.sample_format,
        diag.input.requested_buffer_frames,
        diag.input.first_chunk_frames,
        diag.input.steady_chunk_frames,
        diag.input.steady_buffer_ms,
        diag.input.min_chunk_frames,
        diag.input.max_chunk_frames,
        diag.input_capture_lag_ms,
        i_state.first_cb_wall_ms,
        diag.output.device_name,
        diag.output.sample_rate,
        diag.output.channels,
        diag.output.sample_format,
        diag.output.requested_buffer_frames,
        diag.output.first_chunk_frames,
        diag.output.steady_chunk_frames,
        diag.output.steady_buffer_ms,
        diag.output.min_chunk_frames,
        diag.output.max_chunk_frames,
        diag.cpal_playback_delta_ms,
        o_state.first_cb_wall_ms,
        diag.stream_offset_ms,
        wall_off,
        cpal_off,
        diag.applied_latency_ms,
        diag.effective_latency_ms,
    );

    if let Ok(mut slot) = last_diag.lock() {
        *slot = Some(diag);
    }
    Some(summary)
}

pub fn build_input_stream<F>(
    device: &Device,
    channel_index: usize,
    buffer_size_frames: Option<u32>,
    epoch: Instant,
    on_chunk: F,
    sync_state: Option<Arc<Mutex<Option<StreamSyncState>>>>,
) -> Result<(Stream, u32), String>
where
    F: FnMut(Vec<f32>) + Send + 'static,
{
    let supported = device
        .default_input_config()
        .map_err(|e| format!("Ошибка конфигурации входа: {e}"))?;
    let sample_rate = supported.sample_rate();
    let channels = supported.channels() as usize;
    let fmt = supported.sample_format();
    let dev_name = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "Unknown Input".into());
    let ch_idx = channel_index.min(channels.saturating_sub(1));

    let mut cfg: StreamConfig = supported.into();
    if let Some(frames) = buffer_size_frames {
        cfg.buffer_size = BufferSize::Fixed(frames);
    }

    if let Some(ref s) = sync_state {
        if let Ok(mut g) = s.lock() {
            *g = Some(StreamSyncState::new(
                dev_name.clone(),
                sample_rate,
                channels as u16,
                fmt,
                buffer_size_frames,
                false,
                epoch,
            ));
        }
    }

    let mut on_chunk_local = on_chunk;
    let err_fn = |err| eprintln!("shiba-audio input stream error: {err}");
    let stream = match fmt {
        SampleFormat::F32 => device.build_input_stream(
            cfg,
            move |data: &[f32], info: &cpal::InputCallbackInfo| {
                let frames = data.len() / channels.max(1);
                if let Some(ref s) = sync_state {
                    if let Ok(mut g) = s.lock() {
                        if let Some(st) = g.as_mut() {
                            st.record_input(frames, info.timestamp());
                        }
                    }
                }
                let mut mono = Vec::with_capacity(frames);
                for chunk in data.chunks_exact(channels) {
                    mono.push(chunk[ch_idx]);
                }
                on_chunk_local(mono);
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            cfg,
            move |data: &[i16], info: &cpal::InputCallbackInfo| {
                let frames = data.len() / channels.max(1);
                if let Some(ref s) = sync_state {
                    if let Ok(mut g) = s.lock() {
                        if let Some(st) = g.as_mut() {
                            st.record_input(frames, info.timestamp());
                        }
                    }
                }
                let mut mono = Vec::with_capacity(frames);
                for chunk in data.chunks_exact(channels) {
                    mono.push(chunk[ch_idx].to_sample::<f32>());
                }
                on_chunk_local(mono);
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => device.build_input_stream(
            cfg,
            move |data: &[u16], info: &cpal::InputCallbackInfo| {
                let frames = data.len() / channels.max(1);
                if let Some(ref s) = sync_state {
                    if let Ok(mut g) = s.lock() {
                        if let Some(st) = g.as_mut() {
                            st.record_input(frames, info.timestamp());
                        }
                    }
                }
                let mut mono = Vec::with_capacity(frames);
                for chunk in data.chunks_exact(channels) {
                    mono.push(chunk[ch_idx].to_sample::<f32>());
                }
                on_chunk_local(mono);
            },
            err_fn,
            None,
        ),
        _ => return Err("Неподдерживаемый формат аудиовхода".into()),
    }
    .map_err(|e| format!("Не удалось открыть аудиовход '{dev_name}': {e}"))?;

    Ok((stream, sample_rate))
}

pub fn build_output_stream<F>(
    device: &Device,
    buffer_size_frames: Option<u32>,
    epoch: Instant,
    mut next_sample: F,
    sync_state: Option<Arc<Mutex<Option<StreamSyncState>>>>,
) -> Result<(Stream, u32), String>
where
    F: FnMut() -> f32 + Send + 'static,
{
    let supported = device
        .default_output_config()
        .map_err(|e| format!("Ошибка конфигурации выхода: {e}"))?;
    let sample_rate = supported.sample_rate();
    let channels = supported.channels() as usize;
    let fmt = supported.sample_format();
    let dev_name = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "Unknown Output".into());

    let mut cfg: StreamConfig = supported.into();
    if let Some(frames) = buffer_size_frames {
        cfg.buffer_size = BufferSize::Fixed(frames);
    }

    if let Some(ref s) = sync_state {
        if let Ok(mut g) = s.lock() {
            *g = Some(StreamSyncState::new(
                dev_name.clone(),
                sample_rate,
                channels as u16,
                fmt,
                buffer_size_frames,
                false,
                epoch,
            ));
        }
    }

    let err_fn = |err| eprintln!("shiba-audio output stream error: {err}");
    let stream = match fmt {
        SampleFormat::F32 => device.build_output_stream(
            cfg,
            move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                let frames = data.len() / channels.max(1);
                if let Some(ref s) = sync_state {
                    if let Ok(mut g) = s.lock() {
                        if let Some(st) = g.as_mut() {
                            st.record_output(frames, info.timestamp());
                        }
                    }
                }
                for frame in data.chunks_exact_mut(channels) {
                    let s = next_sample().clamp(-0.98, 0.98);
                    for out in frame.iter_mut() {
                        *out = s;
                    }
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_output_stream(
            cfg,
            move |data: &mut [i16], info: &cpal::OutputCallbackInfo| {
                let frames = data.len() / channels.max(1);
                if let Some(ref s) = sync_state {
                    if let Ok(mut g) = s.lock() {
                        if let Some(st) = g.as_mut() {
                            st.record_output(frames, info.timestamp());
                        }
                    }
                }
                for frame in data.chunks_exact_mut(channels) {
                    let s = (next_sample().clamp(-0.98, 0.98) * 32767.0) as i16;
                    for out in frame.iter_mut() {
                        *out = s;
                    }
                }
            },
            err_fn,
            None,
        ),
        _ => return Err("Неподдерживаемый формат аудиовыхода".into()),
    }
    .map_err(|e| format!("Не удалось открыть аудиовыход '{dev_name}': {e}"))?;

    Ok((stream, sample_rate))
}
