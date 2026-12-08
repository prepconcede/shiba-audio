use rustfft::num_complex::Complex;
use rustfft::FftPlanner;
use std::f32::consts::PI;

#[derive(Debug, Clone, Copy)]
pub struct DetectedOnset {
    pub time_ms: f64,
    pub strength: f32,
    pub attack_peak_db: f32,
    pub short_rms_db: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct TransientDetectorConfig {
    pub high_pass_hz: f32,
    pub min_freq_hz: f32,
    pub max_freq_hz: f32,
    pub window_size: usize,
    pub hop_size: usize,
    pub min_ioi_ms: f64,
    pub threshold_multiplier: f32,
    pub noise_floor_db: f32,
    pub decay_mask_scale: f32,
}

impl Default for TransientDetectorConfig {
    fn default() -> Self {
        Self {
            high_pass_hz: 350.0,
            min_freq_hz: 400.0,
            max_freq_hz: 8000.0,
            window_size: 256,
            hop_size: 64,
            min_ioi_ms: 25.0,
            threshold_multiplier: 1.8,
            noise_floor_db: -48.0,
            decay_mask_scale: 0.32,
        }
    }
}

fn amp_to_db(amp: f32) -> f32 {
    if amp <= 1e-6 {
        -120.0
    } else {
        (20.0 * amp.log10()).clamp(-120.0, 0.0)
    }
}

/// Deterministic transient/onset detector (no AI) with dynamics feature extraction.
pub fn detect_onsets(
    samples: &[f32],
    sample_rate: u32,
    cfg: TransientDetectorConfig,
) -> Vec<DetectedOnset> {
    if samples.len() < cfg.window_size * 2 || sample_rate == 0 {
        return Vec::new();
    }

    let filtered = high_pass_biquad(samples, sample_rate as f32, cfg.high_pass_hz);

    let global_peak = filtered.iter().fold(0.0_f32, |acc, &x| acc.max(x.abs()));
    let noise_floor_amp = 10.0_f32.powf(cfg.noise_floor_db / 20.0);
    if global_peak < noise_floor_amp {
        return Vec::new();
    }

    let n = cfg.window_size;
    let hop = cfg.hop_size;
    let num_frames = (filtered.len() - n) / hop + 1;
    if num_frames < 3 {
        return Vec::new();
    }

    let hann: Vec<f32> = (0..n)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * (i as f32) / (n as f32)).cos()))
        .collect();

    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(n);

    let bin_hz = (sample_rate as f32) / (n as f32);
    let min_bin = ((cfg.min_freq_hz / bin_hz).floor() as usize).clamp(1, n / 2);
    let max_bin = ((cfg.max_freq_hz / bin_hz).ceil() as usize).clamp(min_bin, n / 2);

    let mut prev_mag = vec![0.0_f32; n / 2 + 1];
    let mut flux = vec![0.0_f32; num_frames];
    let mut buf = vec![Complex::new(0.0_f32, 0.0_f32); n];

    for frame in 0..num_frames {
        let start = frame * hop;
        for i in 0..n {
            buf[i] = Complex::new(filtered[start + i] * hann[i], 0.0);
        }
        fft.process(&mut buf);

        let mut sf = 0.0_f32;
        for k in min_bin..=max_bin {
            let mag = buf[k].norm();
            let diff = mag - prev_mag[k];
            if diff > 0.0 {
                let weight = 1.0 + (k as f32) / (max_bin as f32);
                sf += diff * weight;
            }
            prev_mag[k] = mag;
        }
        flux[frame] = sf;
    }

    let median_half_win = 8usize;
    let abs_flux_floor = noise_floor_amp * (n as f32) * 0.12;
    let min_ioi_samples = ((cfg.min_ioi_ms / 1000.0) * (sample_rate as f64)).round() as isize;
    let peak_win_samples = ((0.015 * sample_rate as f64).round() as usize).max(16);
    let rms_win_samples = ((0.040 * sample_rate as f64).round() as usize).max(32);

    let mut onsets: Vec<DetectedOnset> = Vec::new();
    let mut last_onset_sample: isize = -min_ioi_samples * 2;
    let mut last_onset_strength: f32 = 0.0;

    for i in 1..(num_frames - 1) {
        let val = flux[i];
        if val <= flux[i - 1] || val < flux[i + 1] {
            continue;
        }

        let lo = i.saturating_sub(median_half_win);
        let hi = (i + median_half_win + 1).min(num_frames);
        let mut window_vals: Vec<f32> = flux[lo..hi].to_vec();
        window_vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median = window_vals[window_vals.len() / 2];

        let threshold = (median * cfg.threshold_multiplier).max(abs_flux_floor);
        if val < threshold {
            continue;
        }

        let frame_start = i * hop;
        let refine_start = frame_start.saturating_sub(hop);
        let frame_end = (frame_start + n).min(filtered.len());
        let local_peak = filtered[refine_start..frame_end]
            .iter()
            .fold(0.0_f32, |acc, &x| acc.max(x.abs()));
        if local_peak < noise_floor_amp {
            continue;
        }
        let refined_sample = refine_attack_sample(&filtered, refine_start, frame_end, sample_rate);

        let dt_samples = (refined_sample as isize) - last_onset_sample;
        if dt_samples < min_ioi_samples {
            continue;
        }

        let dt_ms = (dt_samples as f64) * 1000.0 / (sample_rate as f64);
        if dt_ms < 220.0 && last_onset_strength > 0.0 && cfg.decay_mask_scale > 0.0 {
            let decay_mask =
                last_onset_strength * cfg.decay_mask_scale * ((-dt_ms / 110.0).exp() as f32);
            if val < decay_mask {
                continue;
            }
        }

        let peak_end = (refined_sample + peak_win_samples).min(samples.len());
        let raw_peak = samples[refined_sample..peak_end]
            .iter()
            .fold(0.0_f32, |acc, &x| acc.max(x.abs()));

        let rms_end = (refined_sample + rms_win_samples).min(samples.len());
        let rms_slice = &samples[refined_sample..rms_end];
        let raw_rms = if rms_slice.is_empty() {
            0.0
        } else {
            let sum_sq: f64 = rms_slice.iter().map(|&x| (x as f64) * (x as f64)).sum();
            (sum_sq / (rms_slice.len() as f64)).sqrt() as f32
        };

        last_onset_sample = refined_sample as isize;
        last_onset_strength = val;
        let time_ms = (refined_sample as f64) * 1000.0 / (sample_rate as f64);
        onsets.push(DetectedOnset {
            time_ms,
            strength: val,
            attack_peak_db: (amp_to_db(raw_peak) * 10.0).round() / 10.0,
            short_rms_db: (amp_to_db(raw_rms) * 10.0).round() / 10.0,
        });
    }

    onsets
}

fn refine_attack_sample(filtered: &[f32], start: usize, end: usize, sample_rate: u32) -> usize {
    let mut peak_idx = start;
    let mut peak_val = 0.0_f32;
    for (offset, &s) in filtered[start..end].iter().enumerate() {
        let a = s.abs();
        if a > peak_val {
            peak_val = a;
            peak_idx = start + offset;
        }
    }
    if peak_val <= 0.0 {
        return start;
    }

    let edge_thresh = peak_val * 0.25;
    let max_back = ((0.0035 * sample_rate as f32).round() as usize).max(128);
    let quiet_gap = ((0.0008 * sample_rate as f32).round() as usize).max(24);
    let search_lo = peak_idx.saturating_sub(max_back).max(start);

    let mut onset = peak_idx;
    let mut below_run = 0usize;
    for idx in (search_lo..=peak_idx).rev() {
        if filtered[idx].abs() >= edge_thresh {
            onset = idx;
            below_run = 0;
        } else {
            below_run += 1;
            if below_run >= quiet_gap {
                break;
            }
        }
    }
    onset
}

fn high_pass_biquad(samples: &[f32], sample_rate: f32, cutoff_hz: f32) -> Vec<f32> {
    let w0 = 2.0 * PI * cutoff_hz / sample_rate;
    let cos_w0 = w0.cos();
    let sin_w0 = w0.sin();
    let q = std::f32::consts::FRAC_1_SQRT_2;
    let alpha = sin_w0 / (2.0 * q);

    let b0 = (1.0 + cos_w0) * 0.5;
    let b1 = -(1.0 + cos_w0);
    let b2 = (1.0 + cos_w0) * 0.5;
    let a0 = 1.0 + alpha;
    let a1 = -2.0 * cos_w0;
    let a2 = 1.0 - alpha;

    let b0 = b0 / a0;
    let b1 = b1 / a0;
    let b2 = b2 / a0;
    let a1 = a1 / a0;
    let a2 = a2 / a0;

    let mut out = vec![0.0_f32; samples.len()];
    let (mut x1, mut x2, mut y1, mut y2) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);

    for (i, &x0) in samples.iter().enumerate() {
        let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        out[i] = y0;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
    }
    out
}

#[derive(Debug, Clone, Copy)]
pub struct LiveWindowHit {
    pub delta_ms: Option<f64>,
    pub is_hit: bool,
    pub is_missed: bool,
}

/// Scores a single expected hit timestamp inside a rolling recorded buffer.
pub fn score_live_window(
    samples: &[f32],
    sample_rate: u32,
    expected_audio_ms: f64,
    search_radius_ms: f64,
    tolerance_ms: f64,
    cfg: TransientDetectorConfig,
) -> LiveWindowHit {
    if samples.is_empty() || sample_rate == 0 {
        return LiveWindowHit {
            delta_ms: None,
            is_hit: false,
            is_missed: true,
        };
    }

    let sr = sample_rate as f64;
    let radius = search_radius_ms.clamp(20.0, 120.0);
    let slice_start_ms = (expected_audio_ms - 320.0).max(0.0);
    let slice_end_ms = expected_audio_ms + radius + 40.0;
    let s0 = ((slice_start_ms / 1000.0) * sr).floor() as usize;
    let s1 = (((slice_end_ms / 1000.0) * sr).ceil() as usize).min(samples.len());
    if s0 >= s1 || s1 - s0 < cfg.window_size * 2 {
        return LiveWindowHit {
            delta_ms: None,
            is_hit: false,
            is_missed: true,
        };
    }

    let onsets = detect_onsets(&samples[s0..s1], sample_rate, cfg);
    let rel_expected = expected_audio_ms - (s0 as f64 * 1000.0 / sr);

    let mut best_delta: Option<f64> = None;
    let mut max_strength = 0.0_f32;
    let mut cands: Vec<(f64, f32)> = Vec::new();
    for o in &onsets {
        let d = o.time_ms - rel_expected;
        if d.abs() <= radius {
            if o.strength > max_strength {
                max_strength = o.strength;
            }
            cands.push((d, o.strength));
        }
    }
    let floor = max_strength * 0.25;
    for (d, s) in cands {
        if s < floor {
            continue;
        }
        match best_delta {
            None => best_delta = Some(d),
            Some(prev) if d.abs() < prev.abs() => best_delta = Some(d),
            _ => {}
        }
    }

    if let Some(d) = best_delta {
        let rounded = (d * 10.0).round() / 10.0;
        LiveWindowHit {
            delta_ms: Some(rounded),
            is_hit: rounded.abs() <= tolerance_ms,
            is_missed: false,
        }
    } else {
        LiveWindowHit {
            delta_ms: None,
            is_hit: false,
            is_missed: true,
        }
    }
}

pub fn estimate_calibration_latency(
    samples: &[f32],
    sample_rate: u32,
    click_times_ms: &[f64],
) -> Option<(f64, usize)> {
    let onsets = detect_onsets(samples, sample_rate, TransientDetectorConfig::default());
    if onsets.is_empty() || click_times_ms.is_empty() {
        return None;
    }

    let skip = if click_times_ms.len() > 4 { 2 } else { 0 };
    let mut offsets: Vec<f64> = Vec::new();

    for &click_ms in &click_times_ms[skip..] {
        let mut best: Option<f64> = None;
        for onset in &onsets {
            let diff = onset.time_ms - click_ms;
            if (-40.0..=250.0).contains(&diff) {
                match best {
                    None => best = Some(diff),
                    Some(prev) if diff.abs() < prev.abs() => best = Some(diff),
                    _ => {}
                }
            }
        }
        if let Some(d) = best {
            offsets.push(d);
        }
    }

    if offsets.len() < 3 {
        return None;
    }

    offsets.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = offsets[offsets.len() / 2];
    Some((median, offsets.len()))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoopbackCalibrationEstimate {
    pub latency_ms: f64,
    pub jitter_ms: f64,
    pub matched_pulses: usize,
    pub total_pulses: usize,
    pub snr_db: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LoopbackCalibrationError {
    NoLoopbackDetected {
        matched_pulses: usize,
        total_pulses: usize,
        snr_db: f64,
    },
    UnstableResponse {
        jitter_ms: f64,
        matched_pulses: usize,
    },
}

pub fn estimate_loopback_latency(
    samples: &[f32],
    sample_rate: u32,
    pulse_times_ms: &[f64],
) -> Result<LoopbackCalibrationEstimate, LoopbackCalibrationError> {
    let total_pulses = pulse_times_ms.len();
    if samples.is_empty() || sample_rate == 0 || total_pulses < 4 {
        return Err(LoopbackCalibrationError::NoLoopbackDetected {
            matched_pulses: 0,
            total_pulses,
            snr_db: 0.0,
        });
    }

    let filtered = high_pass_biquad(samples, sample_rate as f32, 350.0);
    let sr = sample_rate as f64;

    let first_pulse_ms = pulse_times_ms[0];
    let noise_start = ((0.050 * sr).round() as usize).min(filtered.len());
    let noise_end = ((((first_pulse_ms - 40.0).max(60.0)) / 1000.0 * sr).round() as usize)
        .min(filtered.len());
    let (noise_rms, noise_peak) = if noise_end > noise_start + 64 {
        let slice = &filtered[noise_start..noise_end];
        let mut sum_sq = 0.0_f64;
        let mut peak = 0.0_f32;
        for &s in slice {
            let a = s.abs();
            if a > peak {
                peak = a;
            }
            sum_sq += (s as f64) * (s as f64);
        }
        ((sum_sq / slice.len() as f64).sqrt() as f32, peak)
    } else {
        (1e-4_f32, 5e-4_f32)
    };

    let min_peak = (noise_rms * 6.0).max(noise_peak * 1.8).max(0.0025);

    let mut lags: Vec<f64> = Vec::with_capacity(total_pulses);
    let mut peaks: Vec<f32> = Vec::with_capacity(total_pulses);
    let mut max_seen_peak = 0.0_f32;

    for &t_ms in pulse_times_ms {
        let win_start_ms = (t_ms - 15.0).max(0.0);
        let win_end_ms = t_ms + 240.0;
        let s0 = ((win_start_ms / 1000.0) * sr).floor() as usize;
        let s1 = (((win_end_ms / 1000.0) * sr).ceil() as usize).min(filtered.len());
        if s0 >= s1 || s1 - s0 < 64 {
            continue;
        }

        let local_peak = filtered[s0..s1]
            .iter()
            .fold(0.0_f32, |acc, &x| acc.max(x.abs()));
        if local_peak > max_seen_peak {
            max_seen_peak = local_peak;
        }
        if local_peak < min_peak {
            continue;
        }

        let onset_sample = refine_attack_sample(&filtered, s0, s1, sample_rate);
        let onset_ms = (onset_sample as f64) * 1000.0 / sr;
        let lag = onset_ms - t_ms;
        if (-15.0..=235.0).contains(&lag) {
            lags.push(lag);
            peaks.push(local_peak);
        }
    }

    let ref_peak = if !peaks.is_empty() {
        peaks.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        peaks[peaks.len() / 2]
    } else {
        max_seen_peak
    };
    let snr_db = if ref_peak > 0.0 {
        20.0 * ((ref_peak as f64) / (noise_rms.max(1e-6) as f64)).log10()
    } else {
        0.0
    };

    let min_required = ((total_pulses * 3) / 4).max(5).min(total_pulses);
    if lags.len() < min_required {
        return Err(LoopbackCalibrationError::NoLoopbackDetected {
            matched_pulses: lags.len(),
            total_pulses,
            snr_db,
        });
    }

    lags.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = lags[lags.len() / 2];

    let inliers: Vec<f64> = lags
        .iter()
        .copied()
        .filter(|&l| (l - median).abs() <= 5.0)
        .collect();

    if inliers.len() < min_required {
        let mean = lags.iter().sum::<f64>() / (lags.len() as f64);
        let jitter =
            (lags.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / (lags.len() as f64)).sqrt();
        return Err(LoopbackCalibrationError::UnstableResponse {
            jitter_ms: jitter,
            matched_pulses: lags.len(),
        });
    }

    let final_median = inliers[inliers.len() / 2];
    let mean = inliers.iter().sum::<f64>() / (inliers.len() as f64);
    let jitter_ms =
        (inliers.iter().map(|d| (d - mean).powi(2)).sum::<f64>() / (inliers.len() as f64)).sqrt();

    if jitter_ms > 3.5 {
        return Err(LoopbackCalibrationError::UnstableResponse {
            jitter_ms,
            matched_pulses: inliers.len(),
        });
    }

    Ok(LoopbackCalibrationEstimate {
        latency_ms: final_median,
        jitter_ms,
        matched_pulses: inliers.len(),
        total_pulses,
        snr_db,
    })
}
