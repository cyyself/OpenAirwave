pub mod soapy;
pub mod synthetic;

use anyhow::Result;
use num_complex::Complex;
use openairwave_core::{DeviceConfig, WidebandRingBuffer};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

/// Handle to a running SDR ingestion thread feeding a `WidebandRingBuffer`.
pub struct SdrSourceHandle {
    pub config: DeviceConfig,
    pub ring_buffer: Arc<WidebandRingBuffer>,
    stop_flag: Arc<AtomicBool>,
    running_flag: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl SdrSourceHandle {
    pub fn start(config: DeviceConfig) -> Result<Self> {
        let cap = config.ring_buffer_capacity_samples();
        let ring_buffer = Arc::new(WidebandRingBuffer::new(config.sample_rate_hz, cap));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let running_flag = Arc::new(AtomicBool::new(true));

        let rb_clone = Arc::clone(&ring_buffer);
        let stop_clone = Arc::clone(&stop_flag);
        let run_clone = Arc::clone(&running_flag);
        let cfg_clone = config.clone();

        let join_handle = if config.driver.eq_ignore_ascii_case("synthetic") {
            std::thread::Builder::new()
                .name(format!("sdr-synth-{}", config.id))
                .spawn(move || {
                    synthetic::run_synthetic_loop(cfg_clone, rb_clone, stop_clone);
                    run_clone.store(false, Ordering::SeqCst);
                })?
        } else {
            // Open & configure SoapySDR device synchronously so startup errors surface immediately,
            // then run an automatic reconnect watchdog on USB stall/disconnect for 24/7 operation.
            let initial_dev = soapy::SoapyDevice::open(&config)?;
            std::thread::Builder::new()
                .name(format!("sdr-soapy-{}", config.id))
                .spawn(move || {
                    let mut current_dev = Some(initial_dev);
                    let mut backoff_secs = 1u64;
                    while !stop_clone.load(Ordering::Relaxed) {
                        let dev_res = match current_dev.take() {
                            Some(d) => Ok(d),
                            None => soapy::SoapyDevice::open(&cfg_clone),
                        };
                        match dev_res {
                            Ok(mut dev) => {
                                run_clone.store(true, Ordering::SeqCst);
                                backoff_secs = 1;
                                if let Err(e) = dev.stream_into_ring_buffer(&rb_clone, &stop_clone) {
                                    tracing::error!(device = %cfg_clone.id, "SoapySDR stream error (will auto-reconnect): {e:#}");
                                }
                                drop(dev);
                                run_clone.store(false, Ordering::SeqCst);
                            }
                            Err(e) => {
                                run_clone.store(false, Ordering::SeqCst);
                                tracing::warn!(device = %cfg_clone.id, backoff_secs, "SoapySDR reopen failed: {e:#}");
                            }
                        }
                        if stop_clone.load(Ordering::Relaxed) {
                            break;
                        }
                        for _ in 0..(backoff_secs * 10) {
                            if stop_clone.load(Ordering::Relaxed) {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(100));
                        }
                        backoff_secs = (backoff_secs * 2).min(10);
                    }
                    run_clone.store(false, Ordering::SeqCst);
                })?
        };

        Ok(Self {
            config,
            ring_buffer,
            stop_flag,
            running_flag,
            join_handle: Some(join_handle),
        })
    }

    pub fn is_running(&self) -> bool {
        self.running_flag.load(Ordering::Relaxed) && !self.stop_flag.load(Ordering::Relaxed)
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for SdrSourceHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Convert CF32 chunk into CS16 chunk (helper for devices that prefer CF32).
pub fn cf32_to_cs16(src: &[Complex<f32>], dst: &mut Vec<Complex<i16>>) {
    dst.clear();
    dst.reserve(src.len());
    for s in src {
        dst.push(Complex::new(
            (s.re * 32767.0).clamp(-32768.0, 32767.0) as i16,
            (s.im * 32767.0).clamp(-32768.0, 32767.0) as i16,
        ));
    }
}
