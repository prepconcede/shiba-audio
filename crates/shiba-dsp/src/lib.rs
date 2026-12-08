pub mod transient;
pub mod voice_engine;

pub use transient::{
    detect_onsets, estimate_calibration_latency, estimate_loopback_latency, score_live_window,
    DetectedOnset, LiveWindowHit, LoopbackCalibrationError, LoopbackCalibrationEstimate,
    TransientDetectorConfig,
};
pub use voice_engine::{ClickLevel, ClickTimbre, VoiceEngine};
