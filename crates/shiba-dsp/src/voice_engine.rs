use serde::{Deserialize, Serialize};
use std::f32::consts::TAU;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClickTimbre {
    Sine,
    Woodblock,
    Rimshot,
    HiHat,
}

impl Default for ClickTimbre {
    fn default() -> Self {
        Self::Sine
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClickLevel {
    Accent,
    Beat,
    Subdivision,
}

#[derive(Debug, Clone, Copy)]
struct ClickVoice {
    elapsed: u32,
    duration: u32,
    freq_hz: f32,
    gain: f32,
    level: ClickLevel,
    is_count_in: bool,
}

pub struct VoiceEngine {
    sample_rate: u32,
    timbre: ClickTimbre,
    voices: [Option<ClickVoice>; 4],
    noise_state: u32,
    prev_noise: f32,
}

impl VoiceEngine {
    pub fn new(sample_rate: u32, timbre: ClickTimbre) -> Self {
        Self {
            sample_rate: sample_rate.max(8000),
            timbre,
            voices: [None; 4],
            noise_state: 0x1234_5678,
            prev_noise: 0.0,
        }
    }

    #[inline]
    fn next_noise(&mut self) -> f32 {
        self.noise_state = self
            .noise_state
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        let u = ((self.noise_state >> 9) as f32) / ((1u32 << 23) as f32);
        u * 2.0 - 1.0
    }

    #[inline]
    pub fn trigger(&mut self, level: ClickLevel, is_count_in: bool) {
        let (freq_hz, gain, dur_ms) = match (self.timbre, level) {
            (ClickTimbre::Sine, ClickLevel::Accent) => {
                if is_count_in { (1950.0, 0.80, 14.0) } else { (1550.0, 0.78, 13.0) }
            }
            (ClickTimbre::Sine, ClickLevel::Beat) => {
                if is_count_in { (1300.0, 0.50, 11.0) } else { (950.0, 0.45, 10.0) }
            }
            (ClickTimbre::Sine, ClickLevel::Subdivision) => {
                if is_count_in { (1050.0, 0.24, 6.5) } else { (760.0, 0.22, 6.0) }
            }
            (ClickTimbre::Woodblock, ClickLevel::Accent) => {
                if is_count_in { (1180.0, 0.85, 30.0) } else { (1040.0, 0.82, 28.0) }
            }
            (ClickTimbre::Woodblock, ClickLevel::Beat) => {
                if is_count_in { (920.0, 0.58, 24.0) } else { (780.0, 0.55, 22.0) }
            }
            (ClickTimbre::Woodblock, ClickLevel::Subdivision) => {
                if is_count_in { (1380.0, 0.28, 11.0) } else { (1220.0, 0.25, 10.0) }
            }
            (ClickTimbre::Rimshot, ClickLevel::Accent) => {
                if is_count_in { (1800.0, 0.85, 24.0) } else { (1650.0, 0.82, 24.0) }
            }
            (ClickTimbre::Rimshot, ClickLevel::Beat) => {
                if is_count_in { (1350.0, 0.55, 18.0) } else { (1150.0, 0.52, 18.0) }
            }
            (ClickTimbre::Rimshot, ClickLevel::Subdivision) => {
                if is_count_in { (1550.0, 0.25, 9.0) } else { (1400.0, 0.22, 8.5) }
            }
            (ClickTimbre::HiHat, ClickLevel::Accent) => {
                if is_count_in { (4400.0, 0.78, 36.0) } else { (4100.0, 0.72, 34.0) }
            }
            (ClickTimbre::HiHat, ClickLevel::Beat) => {
                if is_count_in { (3900.0, 0.48, 20.0) } else { (3600.0, 0.44, 18.0) }
            }
            (ClickTimbre::HiHat, ClickLevel::Subdivision) => {
                if is_count_in { (4800.0, 0.24, 10.0) } else { (4500.0, 0.21, 9.0) }
            }
        };

        let new_voice = ClickVoice {
            elapsed: 0,
            duration: ((dur_ms / 1000.0) * (self.sample_rate as f32)).max(1.0) as u32,
            freq_hz,
            gain,
            level,
            is_count_in,
        };

        let mut target_idx = 0usize;
        let mut max_elapsed = 0u32;
        for (i, slot) in self.voices.iter().enumerate() {
            match slot {
                None => {
                    target_idx = i;
                    break;
                }
                Some(v) => {
                    if v.elapsed >= max_elapsed {
                        max_elapsed = v.elapsed;
                        target_idx = i;
                    }
                }
            }
        }
        self.voices[target_idx] = Some(new_voice);
    }

    #[inline]
    pub fn render_sample(&mut self) -> f32 {
        if self.voices.iter().all(|v| v.is_none()) {
            return 0.0;
        }
        let white = self.next_noise();
        let hp_noise = (white - self.prev_noise) * 0.5;
        self.prev_noise = white;

        let sr = self.sample_rate as f32;
        let timbre = self.timbre;
        let mut sum = 0.0_f32;

        for slot in &mut self.voices {
            let Some(voice) = slot.as_mut() else {
                continue;
            };
            let t = (voice.elapsed as f32) / sr;
            let s = match timbre {
                ClickTimbre::Sine => {
                    let decay = if voice.level == ClickLevel::Subdivision { 420.0 } else { 280.0 };
                    let env = (-t * decay).exp();
                    (TAU * voice.freq_hz * t).sin() * env * voice.gain
                }
                ClickTimbre::Woodblock => {
                    let decay = if voice.level == ClickLevel::Subdivision { 260.0 } else { 145.0 };
                    let body_env = (-t * decay).exp();
                    let body = (TAU * voice.freq_hz * t).sin() * 0.72
                        + (TAU * (voice.freq_hz * 1.47) * t).sin() * 0.28;
                    let click_env = (-t * 950.0).exp();
                    let transient = hp_noise * click_env * 0.35;
                    (body * body_env + transient) * voice.gain
                }
                ClickTimbre::Rimshot => {
                    let pitch = voice.freq_hz * (0.32 + 0.68 * (-t * 320.0).exp());
                    let body = (TAU * pitch * t).sin() * (-t * 220.0).exp();
                    let snap = hp_noise * (-t * 360.0).exp() * 0.65;
                    let boost = match voice.level {
                        ClickLevel::Accent => 1.05,
                        ClickLevel::Beat => 0.9,
                        ClickLevel::Subdivision => 0.78,
                    };
                    (body * 0.55 + snap * 0.65) * voice.gain * boost
                }
                ClickTimbre::HiHat => {
                    let decay = match voice.level {
                        ClickLevel::Subdivision => 340.0,
                        ClickLevel::Accent => 115.0,
                        ClickLevel::Beat => if voice.is_count_in { 115.0 } else { 210.0 },
                    };
                    let env = (-t * decay).exp();
                    let metal = (TAU * voice.freq_hz * t).sin() * 0.3
                        + (TAU * (voice.freq_hz * 1.37) * t).sin() * 0.25
                        + (TAU * (voice.freq_hz * 1.79) * t).sin() * 0.2;
                    (hp_noise * 0.78 + metal * 0.32) * env * voice.gain
                }
            };

            sum += s;
            voice.elapsed += 1;
            if voice.elapsed >= voice.duration {
                *slot = None;
            }
        }

        sum.clamp(-0.98, 0.98)
    }

    #[inline]
    pub fn is_idle(&self) -> bool {
        self.voices.iter().all(|v| v.is_none())
    }
}
