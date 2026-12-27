use num_complex::Complex;
use openairwave_core::{DeviceConfig, WidebandRingBuffer};
use std::f64::consts::TAU;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Synthetic wideband IQ source for offline testing (generates realistic AM & FM modulated signals + noise).
pub fn run_synthetic_loop(
    cfg: DeviceConfig,
    rb: Arc<WidebandRingBuffer>,
    stop: Arc<AtomicBool>,
) {
    let fs = cfg.sample_rate_hz as f64;
    let chunk_len = (cfg.sample_rate_hz / 50).max(4096) as usize; // 20 ms chunks
    let mut buf = vec![Complex::new(0i16, 0i16); chunk_len];
    let mut sample_idx: u64 = 0;
    let mut rng_state: u64 = 0x1234_5678_9abc_def0;

    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        for slot in buf.iter_mut() {
            let t = sample_idx as f64 / fs;
            // Signal 1: AM carrier at -500 kHz with 1 kHz tone (aligned with Demo Tower 119.500 MHz at 120.0 MHz center)
            let mod1 = 1.0 + 0.6 * (TAU * 1000.0 * t).sin();
            let ph1 = TAU * (-500_000.0) * t;
            let s1 = Complex::new(ph1.cos(), ph1.sin()) * (0.20 * mod1);

            // Signal 2: NFM tone at +250 kHz
            let ph2 = TAU * 250_000.0 * t + 3.0 * (TAU * 600.0 * t).sin();
            let s2 = Complex::new(ph2.cos(), ph2.sin()) * 0.15;

            // Fast xorshift noise floor
            rng_state ^= rng_state << 13;
            rng_state ^= rng_state >> 7;
            rng_state ^= rng_state << 17;
            let n_re = ((rng_state & 0xffff) as f64 / 32768.0 - 1.0) * 0.015;
            let n_im = (((rng_state >> 16) & 0xffff) as f64 / 32768.0 - 1.0) * 0.015;

            let sum = s1 + s2 + Complex::new(n_re, n_im);
            *slot = Complex::new(
                (sum.re * 32767.0).clamp(-32768.0, 32767.0) as i16,
                (sum.im * 32767.0).clamp(-32768.0, 32767.0) as i16,
            );
            sample_idx += 1;
        }
        rb.push_cs16(&buf);
        let target = Duration::from_secs_f64(chunk_len as f64 / fs);
        if let Some(rem) = target.checked_sub(t0.elapsed()) {
            std::thread::sleep(rem);
        }
    }
}
