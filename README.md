# shiba-audio

Общая Rust-библиотека DSP, метронома и аудио-калибровки для проектов **Bonk** и **Monk**.

## Крейты
- `shiba-dsp` — чистый Rust (без OS/аудио-зависимостей): детерминированный детектор транзиентов (`HPF 350 Гц` -> `STFT Spectral Flux` -> `rising-edge refinement` + `attack_peak_db`/`short_rms_db`), математика Loopback/Tap-калибровки и 4-голосый `VoiceEngine` метронома.
- `shiba-audio` — `cpal`-слой: список устройств, синхронизация потоков `StreamSyncState` с фиксом Windows WASAPI `OutputStreamTimestamp`, VU-монитор, а также полные потоки Loopback, Tap и Live-тюнера калибровки.
