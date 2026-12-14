use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, StreamTrait};
use serde::Serialize;
use shiba_dsp::{
    estimate_calibration_latency, estimate_loopback_latency, score_live_window, ClickLevel,
    ClickTimbre, LoopbackCalibrationError, TransientDetectorConfig, VoiceEngine,
};

use crate::devices::{find_input_device, find_output_device};
use crate::streams::{
    build_and_store_diagnostics, build_input_stream, build_output_stream,
    compute_stream_start_offset_ms, AudioStreamDiagnostics,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CalibrationResult {
    pub latency_ms: f64,
    pub matched_taps: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopbackCalibrationResult {
    pub latency_ms: f64,
    pub jitter_ms: f64,
    pub matched_pulses: usize,
    pub total_pulses: usize,
    pub snr_db: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunerHitPayload {
    pub beat_num: usize,
    pub delta_ms: Option<f64>,
    pub raw_delta_ms: Option<f64>,
    pub rolling_mean_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub matched_count: usize,
    pub is_missed: bool,
    pub current_latency_ms: f64,
}

#[allow(clippy::too_many_arguments)]
pub fn run_tap_calibration<FBeat, FLog>(
    input_device: Option<String>,
    output_device: Option<String>,
    channel_index: usize,
    buffer_size_frames: Option<u32>,
    last_diag: Arc<Mutex<Option<AudioStreamDiagnostics>>>,
    mut on_beat: FBeat,
    mut on_log: FLog,
) -> Result<CalibrationResult, String>
where
    FBeat: FnMut(u32),
    FLog: FnMut(&str),
{
    let in_dev = find_input_device(input_device.as_deref())?;
    let out_dev = find_output_device(output_device.as_deref())?;

    let epoch = Instant::now();
    let in_sync = Arc::new(Mutex::new(None));
    let out_sync = Arc::new(Mutex::new(None));
    let (in_tx, in_rx) = mpsc::channel::<Vec<f32>>();

    let (in_stream, in_sr) = build_input_stream(
        &in_dev,
        channel_index,
        buffer_size_frames,
        epoch,
        move |mono| {
            let _ = in_tx.send(mono);
        },
        Some(in_sync.clone()),
    )?;

    let out_sr = out_dev
        .default_output_config()
        .map_err(|e| e.to_string())?
        .sample_rate();

    let click_times_ms: Vec<f64> = (0..10).map(|i| 400.0 + (i as f64) * 600.0).collect();
    let click_samples: Vec<u64> = click_times_ms
        .iter()
        .map(|&ms| ((ms / 1000.0) * (out_sr as f64)).round() as u64)
        .collect();
    let total_samples = ((6800.0 / 1000.0) * (out_sr as f64)).round() as u64;
    let done = Arc::new(AtomicBool::new(false));
    let done_c = done.clone();
    let (beat_tx, beat_rx) = mpsc::channel::<u32>();

    let mut voice = VoiceEngine::new(out_sr, ClickTimbre::Woodblock);
    let mut cur_sample = 0u64;
    let mut next_idx = 0usize;

    let (out_stream, _) = build_output_stream(
        &out_dev,
        buffer_size_frames,
        epoch,
        move || {
            if next_idx < click_samples.len() && cur_sample >= click_samples[next_idx] {
                voice.trigger(
                    if next_idx % 4 == 0 {
                        ClickLevel::Accent
                    } else {
                        ClickLevel::Beat
                    },
                    false,
                );
                let _ = beat_tx.send((next_idx + 1) as u32);
                next_idx += 1;
            }
            let s = voice.render_sample();
            cur_sample += 1;
            if cur_sample >= total_samples {
                done_c.store(true, Ordering::Relaxed);
            }
            s
        },
        Some(out_sync.clone()),
    )?;

    in_stream.play().map_err(|e| e.to_string())?;
    out_stream.play().map_err(|e| e.to_string())?;

    let mut recorded = Vec::with_capacity((in_sr as usize) * 7);
    while !done.load(Ordering::Relaxed) {
        while let Ok(chunk) = in_rx.try_recv() {
            recorded.extend_from_slice(&chunk);
        }
        while let Ok(b) = beat_rx.try_recv() {
            on_beat(b);
        }
        thread::sleep(Duration::from_millis(12));
    }
    thread::sleep(Duration::from_millis(80));
    while let Ok(chunk) = in_rx.try_recv() {
        recorded.extend_from_slice(&chunk);
    }

    let _ = out_stream.pause();
    drop(out_stream);
    let _ = in_stream.pause();
    drop(in_stream);

    let stream_offset = compute_stream_start_offset_ms(&in_sync, &out_sync).unwrap_or(0.0);
    let (raw_lat, matched) = estimate_calibration_latency(&recorded, in_sr, &click_times_ms)
        .ok_or_else(|| {
            "Не удалось распознать достаточно ударов. Проверь входной сигнал и попробуй снова."
                .to_string()
        })?;
    let latency_ms = ((raw_lat - stream_offset) * 10.0).round() / 10.0;

    if let Some(msg) = build_and_store_diagnostics(
        "tap_calibration",
        &in_sync,
        &out_sync,
        stream_offset,
        latency_ms,
        latency_ms + stream_offset,
        &last_diag,
    ) {
        on_log(&msg);
    }

    Ok(CalibrationResult {
        latency_ms,
        matched_taps: matched,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn run_loopback_calibration<FBeat, FLog>(
    input_device: Option<String>,
    output_device: Option<String>,
    channel_index: usize,
    buffer_size_frames: Option<u32>,
    last_diag: Arc<Mutex<Option<AudioStreamDiagnostics>>>,
    mut on_beat: FBeat,
    mut on_log: FLog,
) -> Result<LoopbackCalibrationResult, String>
where
    FBeat: FnMut(u32),
    FLog: FnMut(&str),
{
    let in_dev = find_input_device(input_device.as_deref())?;
    let out_dev = find_output_device(output_device.as_deref())?;

    let epoch = Instant::now();
    let in_sync = Arc::new(Mutex::new(None));
    let out_sync = Arc::new(Mutex::new(None));
    let (in_tx, in_rx) = mpsc::channel::<Vec<f32>>();

    let (in_stream, in_sr) = build_input_stream(
        &in_dev,
        channel_index,
        buffer_size_frames,
        epoch,
        move |mono| {
            let _ = in_tx.send(mono);
        },
        Some(in_sync.clone()),
    )?;

    let out_sr = out_dev
        .default_output_config()
        .map_err(|e| e.to_string())?
        .sample_rate();

    let pulse_times_ms: Vec<f64> = (0..8).map(|i| 350.0 + (i as f64) * 420.0).collect();
    let pulse_samples: Vec<u64> = pulse_times_ms
        .iter()
        .map(|&ms| ((ms / 1000.0) * (out_sr as f64)).round() as u64)
        .collect();
    let total_samples = ((4100.0 / 1000.0) * (out_sr as f64)).round() as u64;
    let done = Arc::new(AtomicBool::new(false));
    let done_c = done.clone();
    let (beat_tx, beat_rx) = mpsc::channel::<u32>();

    let mut cur_sample = 0u64;
    let mut next_idx = 0usize;
    let mut pulse_rem = 0u32;
    let pulse_len = ((0.004 * out_sr as f64).round() as u32).max(24);

    let (out_stream, _) = build_output_stream(
        &out_dev,
        buffer_size_frames,
        epoch,
        move || {
            if next_idx < pulse_samples.len() && cur_sample >= pulse_samples[next_idx] {
                pulse_rem = pulse_len;
                let _ = beat_tx.send((next_idx + 1) as u32);
                next_idx += 1;
            }
            let s = if pulse_rem > 0 {
                let idx = pulse_len - pulse_rem;
                pulse_rem -= 1;
                let t = (idx as f32) / (out_sr as f32);
                (std::f32::consts::TAU * 2200.0 * t).sin() * (-t * 600.0).exp() * 0.92
            } else {
                0.0
            };
            cur_sample += 1;
            if cur_sample >= total_samples {
                done_c.store(true, Ordering::Relaxed);
            }
            s
        },
        Some(out_sync.clone()),
    )?;

    in_stream.play().map_err(|e| e.to_string())?;
    out_stream.play().map_err(|e| e.to_string())?;

    let mut recorded = Vec::with_capacity((in_sr as usize) * 5);
    while !done.load(Ordering::Relaxed) {
        while let Ok(chunk) = in_rx.try_recv() {
            recorded.extend_from_slice(&chunk);
        }
        while let Ok(b) = beat_rx.try_recv() {
            on_beat(b);
        }
        thread::sleep(Duration::from_millis(12));
    }
    thread::sleep(Duration::from_millis(80));
    while let Ok(chunk) = in_rx.try_recv() {
        recorded.extend_from_slice(&chunk);
    }

    let _ = out_stream.pause();
    drop(out_stream);
    let _ = in_stream.pause();
    drop(in_stream);

    let stream_offset = compute_stream_start_offset_ms(&in_sync, &out_sync).unwrap_or(0.0);
    let est = estimate_loopback_latency(&recorded, in_sr, &pulse_times_ms).map_err(|e| match e {
        LoopbackCalibrationError::NoLoopbackDetected {
            matched_pulses,
            total_pulses,
            snr_db,
        } => format!(
            "Импульсы loopback не обнаружены ({matched_pulses}/{total_pulses}, SNR {snr_db:.1} дБ). Поднеси наушник к звукоснимателю/микрофону или замкни кабель."
        ),
        LoopbackCalibrationError::UnstableResponse {
            jitter_ms,
            matched_pulses,
        } => format!(
            "Нестабильный отклик loopback (разброс {jitter_ms:.2} мс на {matched_pulses} импульсах). Попробуй сделать громче или уменьшить шум."
        ),
    })?;

    let latency_ms = ((est.latency_ms - stream_offset) * 10.0).round() / 10.0;
    if let Some(msg) = build_and_store_diagnostics(
        "loopback_calibration",
        &in_sync,
        &out_sync,
        stream_offset,
        latency_ms,
        est.latency_ms,
        &last_diag,
    ) {
        on_log(&msg);
    }

    Ok(LoopbackCalibrationResult {
        latency_ms,
        jitter_ms: (est.jitter_ms * 100.0).round() / 100.0,
        matched_pulses: est.matched_pulses,
        total_pulses: est.total_pulses,
        snr_db: (est.snr_db * 10.0).round() / 10.0,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn start_tuner_calibration<FBeat, FHit, FLog>(
    input_device: Option<String>,
    output_device: Option<String>,
    channel_index: usize,
    buffer_size_frames: Option<u32>,
    latency_bits: Arc<AtomicU64>,
    bpm: u16,
    click_timbre: ClickTimbre,
    noise_floor_db: f32,
    detector_sensitivity: f32,
    last_diag: Arc<Mutex<Option<AudioStreamDiagnostics>>>,
    mut on_beat: FBeat,
    mut on_hit: FHit,
    mut on_log: FLog,
) -> Result<Arc<AtomicBool>, String>
where
    FBeat: FnMut(u32) + Send + 'static,
    FHit: FnMut(TunerHitPayload) + Send + 'static,
    FLog: FnMut(&str) + Send + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = stop.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    thread::spawn(move || {
        let in_dev = match find_input_device(input_device.as_deref()) {
            Ok(d) => d,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        let out_dev = match find_output_device(output_device.as_deref()) {
            Ok(d) => d,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };

        let epoch = Instant::now();
        let in_sync = Arc::new(Mutex::new(None));
        let out_sync = Arc::new(Mutex::new(None));
        let (in_tx, in_rx) = mpsc::channel::<Vec<f32>>();

        let (in_stream, in_sr) = match build_input_stream(
            &in_dev,
            channel_index,
            buffer_size_frames,
            epoch,
            move |mono| {
                let _ = in_tx.send(mono);
            },
            Some(in_sync.clone()),
        ) {
            Ok(p) => p,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };

        let out_sr = match out_dev.default_output_config() {
            Ok(c) => c.sample_rate(),
            Err(e) => {
                let _ = ready_tx.send(Err(e.to_string()));
                return;
            }
        };

        let beat_ms = 60_000.0 / (bpm.clamp(40, 220) as f64);
        let beat_samples = (beat_ms / 1000.0) * (out_sr as f64);
        let (beat_tx, beat_rx) = mpsc::channel::<(u32, f64)>();
        let mut voice = VoiceEngine::new(out_sr, click_timbre);
        let mut cur_sample = 0u64;
        let mut next_click = 0.04 * (out_sr as f64);
        let mut beat_num = 0u32;

        let out_stopped = Arc::new(AtomicBool::new(false));
        let out_stopped_cb = out_stopped.clone();

        let (out_stream, _) = match build_output_stream(
            &out_dev,
            buffer_size_frames,
            epoch,
            move || {
                if out_stopped_cb.load(Ordering::Relaxed) {
                    return 0.0;
                }
                if cur_sample >= next_click.round() as u64 {
                    beat_num += 1;
                    let is_acc = (beat_num - 1) % 4 == 0;
                    voice.trigger(
                        if is_acc {
                            ClickLevel::Accent
                        } else {
                            ClickLevel::Beat
                        },
                        false,
                    );
                    let t_ms = (cur_sample as f64) * 1000.0 / (out_sr as f64);
                    let _ = beat_tx.send((beat_num, t_ms));
                    next_click += beat_samples;
                }
                let s = voice.render_sample();
                cur_sample += 1;
                s
            },
            Some(out_sync.clone()),
        ) {
            Ok(p) => p,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };

        if let Err(e) = in_stream.play() {
            let _ = ready_tx.send(Err(e.to_string()));
            return;
        }
        if let Err(e) = out_stream.play() {
            let _ = in_stream.pause();
            drop(in_stream);
            let _ = ready_tx.send(Err(e.to_string()));
            return;
        }
        let _ = ready_tx.send(Ok(()));

        let mut recorded = Vec::with_capacity((in_sr as usize) * 30);
        let mut pending: VecDeque<(u32, f64)> = VecDeque::new();
        let mut recent: VecDeque<f64> = VecDeque::with_capacity(8);
        let mut diag_saved = false;
        let det_cfg = TransientDetectorConfig {
            noise_floor_db,
            threshold_multiplier: detector_sensitivity,
            ..TransientDetectorConfig::default()
        };

        while !stop_c.load(Ordering::Relaxed) {
            while let Ok(chunk) = in_rx.try_recv() {
                recorded.extend_from_slice(&chunk);
            }
            while let Ok(ev) = beat_rx.try_recv() {
                on_beat(ev.0);
                pending.push_back(ev);
            }

            let stream_offset = compute_stream_start_offset_ms(&in_sync, &out_sync).unwrap_or(0.0);
            let applied = f64::from_bits(latency_bits.load(Ordering::Relaxed));
            let eff_lat = applied + stream_offset;

            if !diag_saved && recorded.len() > (in_sr as usize) / 2 {
                if let Some(msg) = build_and_store_diagnostics(
                    "tuner_calibration",
                    &in_sync,
                    &out_sync,
                    stream_offset,
                    applied,
                    eff_lat,
                    &last_diag,
                ) {
                    on_log(&msg);
                }
                diag_saved = true;
            }

            let rec_ms = (recorded.len() as f64) * 1000.0 / (in_sr as f64);
            while let Some(&(bnum, click_ms)) = pending.front() {
                let expected = click_ms + eff_lat;
                if rec_ms < expected + 130.0 {
                    break;
                }
                pending.pop_front();
                let res = score_live_window(&recorded, in_sr, expected, 100.0, 12.0, det_cfg);
                let raw_delta = res.delta_ms.map(|d| ((d + applied) * 10.0).round() / 10.0);
                if let Some(d) = res.delta_ms {
                    if recent.len() == 8 {
                        recent.pop_front();
                    }
                    recent.push_back(d);
                }
                let (avg, jitter) = if recent.is_empty() {
                    (None, None)
                } else {
                    let n = recent.len() as f64;
                    let m = recent.iter().sum::<f64>() / n;
                    let sd = (recent.iter().map(|x| (x - m).powi(2)).sum::<f64>() / n).sqrt();
                    (
                        Some((m * 10.0).round() / 10.0),
                        Some((sd * 10.0).round() / 10.0),
                    )
                };
                on_hit(TunerHitPayload {
                    beat_num: bnum as usize,
                    delta_ms: res.delta_ms,
                    raw_delta_ms: raw_delta,
                    rolling_mean_ms: avg,
                    jitter_ms: jitter,
                    matched_count: recent.len(),
                    is_missed: res.is_missed,
                    current_latency_ms: applied,
                });
            }

            thread::sleep(Duration::from_millis(12));
        }

        if !recent.is_empty() {
            let n = recent.len() as f64;
            let mean = recent.iter().sum::<f64>() / n;
            let sd = (recent.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt();
            let stream_offset = compute_stream_start_offset_ms(&in_sync, &out_sync).unwrap_or(0.0);
            let applied = f64::from_bits(latency_bits.load(Ordering::Relaxed));
            let eff_lat = applied + stream_offset;
            on_log(&format!(
                "tuner_done: matched={} mean_delta={:+.2}ms jitter={:.2}ms slider={:.1}ms effective={:.2}ms implied_raw={:.2}ms",
                recent.len(),
                mean,
                sd,
                applied,
                eff_lat,
                eff_lat + mean,
            ));
        }

        out_stopped.store(true, Ordering::Relaxed);
        let _ = out_stream.pause();
        drop(out_stream);
        let _ = in_stream.pause();
        drop(in_stream);
    });

    ready_rx
        .recv_timeout(Duration::from_secs(3))
        .map_err(|_| "Таймаут запуска тюнера".to_string())?
        .map(|()| stop)
}
