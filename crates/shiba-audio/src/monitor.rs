use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::StreamTrait;

use crate::devices::find_input_device;
use crate::streams::build_input_stream;

pub fn start_input_monitor(
    input_device: Option<String>,
    channel_index: usize,
    level_bits: Arc<AtomicU32>,
) -> Result<Arc<AtomicBool>, String> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    thread::spawn(move || {
        let dev = match find_input_device(input_device.as_deref()) {
            Ok(d) => d,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        let lvl = level_bits.clone();
        let epoch = Instant::now();
        let stream_res = build_input_stream(
            &dev,
            channel_index,
            None,
            epoch,
            move |mono| {
                let peak = mono.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
                let prev = f32::from_bits(lvl.load(Ordering::Relaxed));
                let smoothed = peak.max(prev * 0.82);
                lvl.store(smoothed.to_bits(), Ordering::Relaxed);
            },
            None,
        );
        let (stream, _) = match stream_res {
            Ok(pair) => pair,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        if let Err(e) = stream.play() {
            let _ = ready_tx.send(Err(format!("Ошибка запуска мониторинга: {e}")));
            return;
        }
        let _ = ready_tx.send(Ok(()));

        while !stop_clone.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(30));
        }
        let _ = stream.pause();
        drop(stream);
        level_bits.store(0.0_f32.to_bits(), Ordering::Relaxed);
    });

    ready_rx
        .recv_timeout(Duration::from_secs(3))
        .map_err(|_| "Таймаут запуска VU-метра".to_string())?
        .map(|()| stop)
}
