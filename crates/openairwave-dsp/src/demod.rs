use num_complex::Complex;
use openairwave_core::DemodMode;
use std::f32::consts::{PI, TAU};

/// Second-order IIR Biquad filter (Direct Form II Transposed).
#[derive(Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn lowpass(sample_rate: f32, cutoff_hz: f32, q: f32) -> Self {
        let w0 = TAU * (cutoff_hz / sample_rate).clamp(0.001, 0.45);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w0) * 0.5) / a0,
            b1: (1.0 - cos_w0) / a0,
            b2: ((1.0 - cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn highpass(sample_rate: f32, cutoff_hz: f32, q: f32) -> Self {
        let w0 = TAU * (cutoff_hz / sample_rate).clamp(0.001, 0.45);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: -(1.0 + cos_w0) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn update_lowpass(&mut self, sample_rate: f32, cutoff_hz: f32, q: f32) {
        let w0 = TAU * (cutoff_hz / sample_rate).clamp(0.001, 0.45);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        self.b0 = ((1.0 - cos_w0) * 0.5) / a0;
        self.b1 = (1.0 - cos_w0) / a0;
        self.b2 = ((1.0 - cos_w0) * 0.5) / a0;
        self.a1 = (-2.0 * cos_w0) / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Aviation-grade stateful per-channel demodulator featuring:
/// - Sub-bin fine NCO frequency correction (< 1 Hz tuning accuracy)
/// - Soft impulse noise blanker (suppresses ignition/radar clicks before AM envelope)
/// - 4th-order Butterworth Biquad voice bandpass (300 - 3100 Hz for ATC AM)
/// - Hang-AGC (250 ms hold prevents noise pumping between spoken words)
/// - Dual-mode Squelch: supports both absolute dB threshold (< 0) and SNR-adaptive threshold (>= 0, e.g. +6 dB above noise floor)
pub struct ChannelDemodulator {
    mode: DemodMode,
    input_rate: f64,
    eff_rate: f64,
    pre_decim: usize,
    output_rate: f64,
    bandwidth_hz: u32,
    squelch_param: f32,

    // Sub-bin fine NCO
    nco_phase: f64,
    nco_inc: f64,

    // Soft impulse blanker envelope tracker
    iq_mag_ema: f32,

    // FM state
    prev_iq: Complex<f32>,
    deemph_y: f32,
    deemph_alpha: f32,

    // AM DC blocker + Hang-AGC state
    dc_mean: f32,
    agc_gain: f32,
    agc_hold_samples: usize,
    agc_hold_counter: usize,

    // Pre-decimation anti-aliasing LPF at input_rate (prevents WFM 19kHz pilot aliasing & NFM noise folding)
    aa_lpf: Biquad,
    // 4th-order Butterworth voice bandpass (2x LPF + 2x HPF biquads)
    lpf1: Biquad,
    lpf2: Biquad,
    hpf1: Biquad,
    hpf2: Biquad,
    // Out-of-band hiss monitor (> 3.4 kHz HPF) for Hybrid Voice-to-Hiss Aviation Squelch
    hiss_hpf: Biquad,
    voice_energy_ema: f32,
    hiss_energy_ema: f32,

    // Linear resampler accumulator
    resample_phase: f64,
    last_audio: f32,

    // Log-dB Power + Adaptive Minimum-Statistics Noise Floor Squelch tracking
    signal_db_ema: f32,
    noise_floor_db: f32,
    initial_snr_hint_db: f32,
    noise_initialized: bool,
    noise_only_secs: f32,
    cached_block_len: usize,
    cached_nf_down: f32,
    cached_nf_up_closed: f32,
    cached_nf_up_jump: f32,
    squelch_open: bool,
    hang_samples: usize,
    hang_counter: usize,
}

pub struct DemodOutput {
    pub audio_f32: Vec<f32>,
    /// Pre-squelch audio samples so `SquelchRecorder` pre-roll captures real speech before gate opens.
    pub raw_audio_f32: Vec<f32>,
    pub signal_db: f32,
    pub noise_floor_db: f32,
    pub snr_db: f32,
    pub squelch_open: bool,
}

impl ChannelDemodulator {
    pub fn new(mode: DemodMode, input_rate: f64, output_rate: f64, squelch_param: f32) -> Self {
        // 4x complex boxcar pre-decimation for narrowband channels at high channel rates (e.g. 187.5 kHz -> 46.875 kHz)
        // Cuts per-channel CPU demod cost by ~4x (from 256 to 64 samples/block) while keeping 2x+ Nyquist margin.
        let pre_decim = if !matches!(mode, DemodMode::Wfm) && input_rate >= output_rate * 5.0 {
            4usize
        } else {
            1usize
        };
        let eff_rate = input_rate / pre_decim as f64;
        let tau = match mode {
            DemodMode::Wfm => 50e-6_f32,
            _ => 75e-6_f32,
        };
        let dt = 1.0 / eff_rate as f32;
        let deemph_alpha = dt / (tau + dt);

        let sr = output_rate as f32;
        let lpf_cut = match mode {
            DemodMode::Wfm => 11_000.0_f32.min(sr * 0.44),
            DemodMode::Nfm => 3_500.0_f32,
            DemodMode::Acars => 3_600.0_f32,
            DemodMode::Am => 3_100.0_f32,
            _ => 2_900.0_f32,
        };
        let hpf_cut = match mode {
            DemodMode::Wfm => 30.0_f32,
            _ => 280.0_f32,
        };

        // 4th-order Butterworth Q values: 0.5412 and 1.3066
        let aa_cut = (sr * 0.42).min(10_500.0_f32);
        let aa_lpf = Biquad::lowpass(eff_rate as f32, aa_cut, 0.7071);
        let lpf1 = Biquad::lowpass(sr, lpf_cut, 0.5412);
        let lpf2 = Biquad::lowpass(sr, lpf_cut, 1.3066);
        let hpf1 = Biquad::highpass(sr, hpf_cut, 0.5412);
        let hpf2 = Biquad::highpass(sr, hpf_cut, 1.3066);
        let hiss_hpf = Biquad::highpass(sr, 3_400.0_f32.min(sr * 0.42), 0.7071);

        Self {
            mode,
            input_rate,
            eff_rate,
            pre_decim,
            output_rate,
            bandwidth_hz: mode.default_bandwidth_hz(),
            squelch_param,
            nco_phase: 0.0,
            nco_inc: 0.0,
            iq_mag_ema: 1e-3,
            prev_iq: Complex::new(1.0, 0.0),
            deemph_y: 0.0,
            deemph_alpha,
            dc_mean: 1e-4,
            agc_gain: 1.5,
            agc_hold_samples: (output_rate * 0.12) as usize, // 120 ms fast-recover hold
            agc_hold_counter: 0,
            aa_lpf,
            lpf1,
            lpf2,
            hpf1,
            hpf2,
            hiss_hpf,
            voice_energy_ema: 1e-6,
            hiss_energy_ema: 1e-6,
            resample_phase: 0.0,
            last_audio: 0.0,
            signal_db_ema: -85.0,
            noise_floor_db: -85.0,
            initial_snr_hint_db: 0.0,
            noise_initialized: false,
            noise_only_secs: 0.0,
            cached_block_len: 0,
            cached_nf_down: 0.0,
            cached_nf_up_closed: 0.0,
            cached_nf_up_jump: 0.0,
            squelch_open: false,
            hang_samples: (output_rate * 0.55) as usize, // 550 ms ATC tail hang
            hang_counter: 0,
        }
    }

    /// Seed an auto-discovered demodulator with the already-detected RF SNR above wideband floor
    /// so its first IQ block does not mistake the active carrier for the quiet noise floor.
    pub fn seed_active_snr_db(&mut self, snr_db: f32) {
        self.initial_snr_hint_db = snr_db.clamp(0.0, 40.0);
    }

    /// Set residual sub-bin frequency offset (Hz) to shift to exact 0 Hz baseband.
    pub fn set_fine_offset_hz(&mut self, residual_hz: f64) {
        self.nco_inc = -2.0 * std::f64::consts::PI * residual_hz / self.eff_rate;
    }

    pub fn set_squelch_db(&mut self, squelch_param: f32) {
        self.squelch_param = squelch_param;
    }

    /// Dynamically adjust AM/NFM audio LPF cutoff to match interactive IF bandwidth changes
    /// without zeroing filter state (prevents audible clicks on BW switches).
    pub fn set_bandwidth_hz(&mut self, bw_hz: u32) {
        if bw_hz == 0 || bw_hz == self.bandwidth_hz {
            return;
        }
        self.bandwidth_hz = bw_hz;
        let sr = self.output_rate as f32;
        let lpf_cut = match self.mode {
            DemodMode::Am => {
                if bw_hz == self.mode.default_bandwidth_hz() {
                    3_100.0_f32
                } else {
                    ((bw_hz as f32) * 0.42).clamp(2_200.0, (sr * 0.42).min(7_000.0))
                }
            }
            DemodMode::Nfm => {
                if bw_hz == self.mode.default_bandwidth_hz() {
                    3_500.0_f32
                } else {
                    ((bw_hz as f32) * 0.35).clamp(2_500.0, (sr * 0.42).min(6_000.0))
                }
            }
            _ => return,
        };
        self.lpf1.update_lowpass(sr, lpf_cut, 0.5412);
        self.lpf2.update_lowpass(sr, lpf_cut, 1.3066);
    }

    pub fn process(&mut self, iq: &[Complex<f32>]) -> DemodOutput {
        if iq.is_empty() {
            return DemodOutput {
                audio_f32: Vec::new(),
                raw_audio_f32: Vec::new(),
                signal_db: -120.0,
                noise_floor_db: self.noise_floor_db,
                snr_db: 0.0,
                squelch_open: self.squelch_open,
            };
        }

        // Compute block signal power in log-dB domain (prevents -50 dB tower linear power from
        // blinding the receiver to a weak -76 dB aircraft reply right after the tower unkeys!)
        let mut p_sum = 0.0f32;
        for &s in iq {
            p_sum += s.re * s.re + s.im * s.im;
        }
        let block_db = 10.0 * (p_sum / iq.len() as f32).max(1e-12).log10();
        let block_secs = iq.len() as f32 / self.input_rate.max(1.0) as f32;
        let voice_to_hiss = self.voice_energy_ema / self.hiss_energy_ema.max(1e-7);

        if !self.noise_initialized {
            self.signal_db_ema = block_db;
            self.noise_floor_db = block_db - self.initial_snr_hint_db;
            self.noise_initialized = true;
        } else {
            // Fast log-dB attack (0.45) and clean log-dB release (0.30)
            let alpha = if block_db > self.signal_db_ema { 0.45 } else { 0.30 };
            self.signal_db_ema += alpha * (block_db - self.signal_db_ema);
            // Time-constant-normalized EMAs cached by block_len (0 exp() calls/sec in steady state!)
            if iq.len() != self.cached_block_len {
                self.cached_block_len = iq.len();
                self.cached_nf_down = 1.0 - (-block_secs / 0.10).exp();
                self.cached_nf_up_closed = 1.0 - (-block_secs / 14.0).exp();
                self.cached_nf_up_jump = 1.0 - (-block_secs / 0.55).exp();
            }
            let nf_down = self.cached_nf_down;
            let nf_up_closed = self.cached_nf_up_closed;
            let nf_up_jump = self.cached_nf_up_jump;
            if self.signal_db_ema < self.noise_floor_db {
                // Lock onto true quiet noise floor quickly
                self.noise_floor_db += nf_down * (self.signal_db_ema - self.noise_floor_db);
                self.noise_only_secs = 0.0;
            } else if !self.squelch_open {
                // Very slow upward drift while squelch is closed (~14s tau)
                self.noise_floor_db += nf_up_closed * (self.signal_db_ema - self.noise_floor_db);
                self.noise_only_secs = 0.0;
            } else if !self.mode.is_digital() && self.squelch_param >= 0.0 && voice_to_hiss < 1.8 {
                // Sustained broadband noise-floor jump recovery (voice modes only)
                self.noise_only_secs += block_secs;
                if self.noise_only_secs >= 3.5 {
                    self.noise_floor_db += nf_up_jump * (self.signal_db_ema - self.noise_floor_db);
                }
            } else {
                self.noise_only_secs = 0.0;
            }
        }
        let signal_db = self.signal_db_ema;
        let snr_db = (signal_db - self.noise_floor_db).max(0.0);

        // Hybrid Aviation Squelch:
        // Only enable weak_aircraft_voice when DDC passband >= 10 kHz so >3.4 kHz hiss band
        // has sufficient bandwidth to distinguish flat white noise from voice harmonics.
        let weak_aircraft_voice = matches!(self.mode, DemodMode::Am)
            && self.bandwidth_hz >= 10_000
            && snr_db >= 2.5
            && voice_to_hiss >= 3.2;

        let threshold_open = if self.squelch_param >= 0.0 {
            snr_db >= self.squelch_param || weak_aircraft_voice
        } else if self.squelch_param <= -100.0 {
            true
        } else {
            signal_db >= self.squelch_param
        };
        let threshold_keep = if self.squelch_param >= 0.0 {
            snr_db >= (self.squelch_param - 2.0).max(1.5) || weak_aircraft_voice
        } else if self.squelch_param <= -100.0 {
            true
        } else {
            signal_db >= (self.squelch_param - 2.0)
        };

        let pd = self.pre_decim;
        let step = self.eff_rate / self.output_rate;
        let eff_len = if pd > 1 { iq.len() / pd } else { iq.len() };
        let expected_out = ((eff_len as f64) / step).ceil() as usize + 2;
        let mut audio = Vec::with_capacity(expected_out);
        let mut raw_audio = Vec::with_capacity(expected_out);

        // Hoist per-block constants out of the inner loop (eliminates millions of sin_cos/powf calls/sec!)
        let am_carrier_floor = 10.0f32.powf(self.noise_floor_db * 0.05) * 1.8;
        let mag_alpha = (0.005 * pd as f32).min(0.08);
        let dc_alpha = (0.004 * pd as f32).min(0.06);
        let acars_dc_alpha = (0.0015 * pd as f32).min(0.03);
        let use_nco = self.nco_inc != 0.0;
        let (mut osc_re, mut osc_im, rot_re, rot_im) = if use_nco {
            let (s0, c0) = self.nco_phase.sin_cos();
            let (sr, cr) = self.nco_inc.sin_cos();
            (c0 as f32, s0 as f32, cr as f32, sr as f32)
        } else {
            (1.0f32, 0.0f32, 1.0f32, 0.0f32)
        };

        let inv_pd = 1.0f32 / pd as f32;
        for idx in 0..eff_len {
            let raw_s = if pd == 1 {
                iq[idx]
            } else {
                let base = idx * pd;
                let mut acc = Complex::new(0.0f32, 0.0f32);
                for k in 0..pd {
                    acc += iq[base + k];
                }
                acc * inv_pd
            };
            // 1. Optional Sub-bin fine NCO shift via 4-mul complex phasor recurrence
            let s = if use_nco {
                let out_re = raw_s.re * osc_re - raw_s.im * osc_im;
                let out_im = raw_s.re * osc_im + raw_s.im * osc_re;
                let next_re = osc_re * rot_re - osc_im * rot_im;
                let next_im = osc_re * rot_im + osc_im * rot_re;
                osc_re = next_re;
                osc_im = next_im;
                Complex::new(out_re, out_im)
            } else {
                raw_s
            };

            // 2. Soft impulse blanker (for AM/SSB aviation clarity)
            let mag = (s.re * s.re + s.im * s.im).sqrt();
            self.iq_mag_ema += mag_alpha * (mag - self.iq_mag_ema);
            let clipped_mag = if mag > self.iq_mag_ema * 6.0 && self.iq_mag_ema > 1e-6 {
                self.iq_mag_ema * 6.0
            } else {
                mag
            };

            // 3. Mode demodulation
            let raw = match self.mode {
                DemodMode::Am => {
                    // Carrier-Normalized AM: s(t) = Ac * (1 + m(t)) -> m(t) = (|s| - Ac) / (Ac + floor).
                    // Instantly equalizes a 5 km tower and a 100 km aircraft (40+ dB RF power difference)
                    // within ~5 ms without AGC lag swallowing the first syllables of pilot readbacks!
                    self.dc_mean += dc_alpha * (clipped_mag - self.dc_mean);
                    let norm_carrier = self.dc_mean.max(am_carrier_floor).max(1e-5);
                    ((clipped_mag - self.dc_mean) / norm_carrier).clamp(-2.5, 2.5) * 0.45
                }
                DemodMode::Acars => {
                    self.dc_mean += acars_dc_alpha * (clipped_mag - self.dc_mean);
                    let norm_carrier = self.dc_mean.max(am_carrier_floor).max(1e-5);
                    ((clipped_mag - self.dc_mean) / norm_carrier).clamp(-2.5, 2.5) * 0.45
                }
                DemodMode::Nfm => {
                    let prod = s * self.prev_iq.conj();
                    self.prev_iq = s;
                    let phase = prod.im.atan2(prod.re);
                    self.deemph_y += self.deemph_alpha * (phase - self.deemph_y);
                    self.deemph_y * 0.65
                }
                DemodMode::Wfm => {
                    let prod = s * self.prev_iq.conj();
                    self.prev_iq = s;
                    let phase = prod.im.atan2(prod.re);
                    self.deemph_y += self.deemph_alpha * (phase - self.deemph_y);
                    self.deemph_y * 0.45
                }
                DemodMode::Usb | DemodMode::Lsb => s.re,
                DemodMode::Vdl2 => clipped_mag,
            };

            // 3b. Pre-decimation anti-alias filter at input_rate
            let raw = self.aa_lpf.process(raw);

            // 4. Resample -> 4th-order Butterworth Voice Filter -> Hang-AGC -> Squelch
            while self.resample_phase < 1.0 {
                let raw_interp =
                    self.last_audio + (raw - self.last_audio) * (self.resample_phase as f32);

                // Track out-of-band hiss (>3.4 kHz) vs voice-band energy for Hybrid Aviation Squelch
                let hiss_s = self.hiss_hpf.process(raw_interp);
                self.hiss_energy_ema = 0.995 * self.hiss_energy_ema + 0.005 * (hiss_s * hiss_s);

                let mut sample = self.lpf2.process(self.lpf1.process(raw_interp));

                if matches!(
                    self.mode,
                    DemodMode::Am | DemodMode::Nfm | DemodMode::Usb | DemodMode::Lsb
                ) {
                    sample = self.hpf2.process(self.hpf1.process(sample));
                    self.voice_energy_ema =
                        0.995 * self.voice_energy_ema + 0.005 * (sample * sample);

                    // Gentle post-carrier Hang-AGC targeting ~0.30 RMS (clean natural audio for recording & STT)
                    let a_mag = sample.abs();
                    let target = 0.30f32;
                    let max_gain = if snr_db < 8.0 { 3.5 } else { 6.0 };
                    let desired = (target / a_mag.max(1e-3)).clamp(0.4, max_gain);
                    if desired < self.agc_gain {
                        self.agc_gain += 0.04 * (desired - self.agc_gain);
                        self.agc_hold_counter = self.agc_hold_samples;
                    } else if self.agc_hold_counter > 0 {
                        self.agc_hold_counter -= 1;
                    } else {
                        self.agc_gain += 0.0012 * (desired - self.agc_gain);
                    }
                    let x = sample * self.agc_gain;
                    let t = if x >= 3.0 {
                        1.0
                    } else if x <= -3.0 {
                        -1.0
                    } else {
                        let x2 = x * x;
                        x * (27.0 + x2) / (27.0 + 9.0 * x2)
                    };
                    sample = t * 0.92;
                } else {
                    sample = sample.clamp(-0.95, 0.95);
                }

                // Squelch with hysteresis + hang timer
                if threshold_open || (self.squelch_open && threshold_keep) {
                    self.squelch_open = true;
                    self.hang_counter = self.hang_samples;
                } else if self.hang_counter > 0 {
                    self.hang_counter -= 1;
                    self.squelch_open = true;
                } else {
                    self.squelch_open = false;
                }

                raw_audio.push(sample);
                audio.push(if self.squelch_open { sample } else { 0.0 });
                self.resample_phase += step;
            }
            self.resample_phase -= 1.0;
            self.last_audio = raw;
        }
        if use_nco {
            self.nco_phase = (self.nco_phase + self.nco_inc * eff_len as f64)
                .rem_euclid(2.0 * std::f64::consts::PI);
        }

        let _ = PI;
        DemodOutput {
            audio_f32: audio,
            raw_audio_f32: raw_audio,
            signal_db,
            noise_floor_db: self.noise_floor_db,
            snr_db,
            squelch_open: self.squelch_open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_carrier_normalized_am_equalizes_strong_and_weak_stations() {
        // Simulate a strong tower (carrier=0.2) and a 26 dB weaker distant aircraft (carrier=0.01),
        // both with 50% AM modulation at 1 kHz. Demodulated RMS should be closely matched!
        let fs = 48_000.0;
        let n = 4800; // 100 ms
        let make_am = |amp: f32| -> Vec<Complex<f32>> {
            (0..n)
                .map(|i| {
                    let t = i as f32 / fs as f32;
                    let env = amp * (1.0 + 0.5 * (TAU * 1000.0 * t).sin());
                    Complex::new(env, 0.0)
                })
                .collect()
        };

        let mut d_strong = ChannelDemodulator::new(DemodMode::Am, fs, 24_000.0, -120.0);
        let mut d_weak = ChannelDemodulator::new(DemodMode::Am, fs, 24_000.0, -120.0);
        // Warm up carrier & filter state
        let _ = d_strong.process(&make_am(0.2));
        let _ = d_weak.process(&make_am(0.01));
        let out_strong = d_strong.process(&make_am(0.2));
        let out_weak = d_weak.process(&make_am(0.01));

        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len().max(1) as f32).sqrt();
        let r1 = rms(&out_strong.audio_f32);
        let r2 = rms(&out_weak.audio_f32);
        let ratio = (r1 / r2.max(1e-6)).max(r2 / r1.max(1e-6));
        assert!(
            ratio < 1.35,
            "Carrier-normalized AM should equalize 26 dB RF difference: strong_rms={r1:.4} weak_rms={r2:.4} ratio={ratio:.2}"
        );
    }

    fn make_prng_noise(n: usize, amp: f32, seed: &mut u64) -> Vec<Complex<f32>> {
        let mut next_f32 = || {
            *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (((*seed >> 33) as f32) / (u32::MAX as f32)) * 2.0 - 1.0
        };
        (0..n)
            .map(|_| Complex::new(next_f32() * amp, next_f32() * amp))
            .collect()
    }

    #[test]
    fn test_auto_discovered_seeded_snr_opens_immediately() {
        let fs = 48_000.0;
        let n = 1024;
        let active_carrier: Vec<Complex<f32>> = (0..n)
            .map(|i| {
                let t = i as f32 / fs as f32;
                Complex::new(0.05 * (1.0 + 0.5 * (TAU * 1000.0 * t).sin()), 0.0)
            })
            .collect();

        let mut demod = ChannelDemodulator::new(DemodMode::Am, fs, 24_000.0, 6.5);
        demod.seed_active_snr_db(18.0);
        let out = demod.process(&active_carrier);
        assert!(
            out.snr_db >= 15.0 && out.squelch_open,
            "Seeded auto-discovered demodulator must open immediately on active carrier: snr={:.1} open={}",
            out.snr_db,
            out.squelch_open
        );
    }

    #[test]
    fn test_strong_tower_then_weak_aircraft_hybrid_squelch() {
        let fs = 48_000.0;
        let blk = 1024; // ~21.3 ms
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut demod = ChannelDemodulator::new(DemodMode::Am, fs, 24_000.0, 5.5);

        // 1. Establish quiet RF noise floor (~-63 dB)
        for _ in 0..20 {
            let noise = make_prng_noise(blk, 0.0007, &mut seed);
            let _ = demod.process(&noise);
        }
        assert!(!demod.squelch_open, "Squelch should stay closed on quiet floor");

        // 2. Strong local tower (-14 dB carrier with 1 kHz voice modulation)
        for b in 0..25 {
            let mut iq = make_prng_noise(blk, 0.0007, &mut seed);
            for (i, s) in iq.iter_mut().enumerate() {
                let t = (b * blk + i) as f32 / fs as f32;
                s.re += 0.20 * (1.0 + 0.5 * (TAU * 1000.0 * t).sin());
            }
            let out = demod.process(&iq);
            if b > 2 {
                assert!(out.squelch_open, "Strong tower must open squelch");
            }
        }

        // 3. Brief 60 ms pause after tower unkeys, then weak distant aircraft (~4 dB SNR with 1 kHz voice)
        for _ in 0..3 {
            let noise = make_prng_noise(blk, 0.0007, &mut seed);
            let _ = demod.process(&noise);
        }
        let mut weak_opened = false;
        for b in 0..30 {
            let mut iq = make_prng_noise(blk, 0.0007, &mut seed);
            for (i, s) in iq.iter_mut().enumerate() {
                let t = (b * blk + i) as f32 / fs as f32;
                s.re += 0.0014 * (1.0 + 0.65 * (TAU * 1000.0 * t).sin());
            }
            let out = demod.process(&iq);
            if b >= 10 && out.squelch_open {
                weak_opened = true;
            }
        }
        assert!(
            weak_opened,
            "Weak aircraft reply after strong tower must not be blinded by tower power"
        );
    }

    #[test]
    fn test_sustained_broadband_noise_floor_jump_recovers() {
        let fs = 48_000.0;
        let blk = 1024; // ~21.3 ms
        let mut seed = 0xfeed_face_cafe_babeu64;
        let mut demod = ChannelDemodulator::new(DemodMode::Am, fs, 24_000.0, 5.0);

        // 1. Quiet noise floor
        for _ in 0..20 {
            let _ = demod.process(&make_prng_noise(blk, 0.0005, &mut seed));
        }

        // 2. Permanent +15 dB flat broadband white-noise jump for ~8 seconds (380 blocks)
        let mut last_open = true;
        for _ in 0..380 {
            let out = demod.process(&make_prng_noise(blk, 0.0030, &mut seed));
            last_open = out.squelch_open;
        }
        assert!(
            !last_open,
            "Sustained broadband noise-floor increase must recover and close squelch"
        );
    }
}
