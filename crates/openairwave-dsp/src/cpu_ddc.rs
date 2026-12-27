use num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use std::sync::Arc;

use crate::{BatchChannelParam, BatchDdcOutput, SUB_FFT_SIZE, SUB_HOP_SIZE};

/// CPU reference & fallback implementation of the exact same Overlap-Save
/// Frequency-Domain Matrix Batch DDC algorithm used on the Vulkan GPU.
pub struct CpuBatchDdc {
    fft_size: usize,
    sample_rate_hz: u32,
    waterfall_bins: usize,
    invert_spectrum: bool,
    fwd_fft: Arc<dyn Fft<f32>>,
    sub_ifft: Arc<dyn Fft<f32>>,
    wideband_buf: Vec<Complex<f32>>,
    sub_buf: Vec<Complex<f32>>,
}

impl CpuBatchDdc {
    pub fn new(
        fft_size: usize,
        sample_rate_hz: u32,
        waterfall_bins: usize,
        invert_spectrum: bool,
    ) -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fwd_fft = planner.plan_fft_forward(fft_size);
        let sub_ifft = planner.plan_fft_inverse(SUB_FFT_SIZE);
        Self {
            fft_size,
            sample_rate_hz,
            waterfall_bins: waterfall_bins.max(64),
            invert_spectrum,
            fwd_fft,
            sub_ifft,
            wideband_buf: vec![Complex::new(0.0, 0.0); fft_size],
            sub_buf: vec![Complex::new(0.0, 0.0); SUB_FFT_SIZE],
        }
    }

    pub fn fft_size(&self) -> usize {
        self.fft_size
    }

    pub fn channel_sample_rate_hz(&self) -> f64 {
        self.sample_rate_hz as f64 * (SUB_FFT_SIZE as f64 / self.fft_size as f64)
    }

    pub fn process_block(
        &mut self,
        block_index: u64,
        wideband_block: &[Complex<f32>],
        channels: &[BatchChannelParam],
    ) -> BatchDdcOutput {
        debug_assert_eq!(wideband_block.len(), self.fft_size);
        self.wideband_buf.copy_from_slice(wideband_block);
        self.fwd_fft.process(&mut self.wideband_buf);

        let n = self.fft_size;
        let inv_n = 1.0f32 / (n as f32);
        let bin_hz = self.sample_rate_hz as f64 / n as f64;

        // 1. Waterfall PSD (shifted so index 0 = -Fs/2, index len-1 = +Fs/2, flipped if invert_spectrum)
        let mut waterfall_db = vec![-120.0f32; self.waterfall_bins];
        let bins_per_pixel = (n as f32 / self.waterfall_bins as f32).max(1.0);
        for px in 0..self.waterfall_bins {
            let shifted_start = (px as f32 * bins_per_pixel) as usize;
            let shifted_end = (((px + 1) as f32 * bins_per_pixel) as usize)
                .max(shifted_start + 1)
                .min(n);
            let mut max_p = 1e-12f32;
            for sb in shifted_start..shifted_end {
                let raw_bin = (sb + n / 2) % n;
                let c = self.wideband_buf[raw_bin];
                let p = (c.re * c.re + c.im * c.im) * inv_n * inv_n;
                if p > max_p {
                    max_p = p;
                }
            }
            let out_idx = if self.invert_spectrum {
                self.waterfall_bins - 1 - px
            } else {
                px
            };
            waterfall_db[out_idx] = 10.0 * max_p.log10();
        }

        // 2. Batch Frequency-Domain Channel Slice + Filter + Sub-IFFT
        let mut out_channels = Vec::with_capacity(channels.len());
        let scale = 1.0f32 / (n as f32);

        for ch in channels {
            let center_bin = (ch.offset_hz / bin_hz).round() as isize;
            let half_bw_bins = ((ch.bandwidth_hz as f64 * 0.5) / bin_hz).max(1.0) as f32;
            let trans_bins = (half_bw_bins * 0.15).max(1.5);

            for m in 0..SUB_FFT_SIZE {
                let signed_m = if m < SUB_FFT_SIZE / 2 {
                    m as isize
                } else {
                    m as isize - SUB_FFT_SIZE as isize
                };
                let gain = freq_mask_gain(signed_m as f32, half_bw_bins, trans_bins, ch.sideband);
                if gain <= 0.0 {
                    self.sub_buf[m] = Complex::new(0.0, 0.0);
                } else {
                    // For high-side LO spectrum inversion, flip frequency order (-signed_m) AND conjugate
                    let bin_delta = if self.invert_spectrum { -signed_m } else { signed_m };
                    let src_bin = (center_bin + bin_delta).rem_euclid(n as isize) as usize;
                    let mut v = self.wideband_buf[src_bin] * (gain * scale);
                    if self.invert_spectrum {
                        v = v.conj();
                    }
                    self.sub_buf[m] = v;
                }
            }

            self.sub_ifft.process(&mut self.sub_buf);
            // Overlap-save for zero-phase symmetric frequency-domain filter:
            // wrap-around transients live at BOTH ends [0..128] and [384..512],
            // so the clean, wrap-free 256 samples are the middle half [128..384].
            // Inter-block phase continuity for 50% overlap (hop = N/2):
            // delta_phi = 2*pi*k*(N/2)/N = pi*k => multiply by (-1)^(k * block_index).
            let phase_sign = if ((center_bin.unsigned_abs() as u64) & 1) == 1
                && (block_index & 1) == 1
            {
                -1.0f32
            } else {
                1.0f32
            };
            let quarter = SUB_FFT_SIZE / 4;
            let mut row = self.sub_buf[quarter..quarter + SUB_HOP_SIZE].to_vec();
            if phase_sign < 0.0 {
                for s in &mut row {
                    *s = -*s;
                }
            }
            out_channels.push(row);
        }

        BatchDdcOutput {
            channels: out_channels,
            waterfall_db,
            channel_sample_rate_hz: self.channel_sample_rate_hz(),
        }
    }
}

#[inline]
pub fn freq_mask_gain(signed_bin: f32, half_bw_bins: f32, trans_bins: f32, sideband: u32) -> f32 {
    if sideband == 1 && signed_bin < 0.0 {
        return 0.0;
    }
    if sideband == 2 && signed_bin > 0.0 {
        return 0.0;
    }
    let dist = signed_bin.abs();
    if dist <= half_bw_bins - trans_bins {
        1.0
    } else if dist >= half_bw_bins + trans_bins {
        0.0
    } else {
        let t = (dist - (half_bw_bins - trans_bins)) / (2.0 * trans_bins);
        0.5 * (1.0 + (std::f32::consts::PI * t).cos())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    #[test]
    fn test_odd_bin_inter_block_phase_continuity() {
        let fs = 409_600u32;
        let n = 4096usize; // bin width = 100 Hz
        let hop = n / 2;
        // Tone at exact odd bin k = 101 (10_100 Hz)
        let f_tone = 10_100.0f64;
        let total = n + hop;
        let sig: Vec<Complex<f32>> = (0..total)
            .map(|i| {
                let ph = TAU * f_tone * (i as f64) / (fs as f64);
                Complex::new(ph.cos() as f32, ph.sin() as f32)
            })
            .collect();

        let mut ddc = CpuBatchDdc::new(n, fs, 128, false);
        let ch = [BatchChannelParam {
            offset_hz: f_tone,
            bandwidth_hz: 10_000.0,
            sideband: 0,
        }];
        let out0 = ddc.process_block(0, &sig[0..n], &ch);
        // Simulate an interleaved rewind call at an arbitrary historical block_index (e.g. 99)
        let _rewind = ddc.process_block(99, &sig[0..n], &ch);
        let out1 = ddc.process_block(1, &sig[hop..hop + n], &ch);

        // Last sample of block 0 and first sample of block 1 must have the same phase (no 180 deg flip!)
        let a = out0.channels[0][SUB_HOP_SIZE - 1];
        let b = out1.channels[0][0];
        let phase_diff = (b * a.conj()).im.atan2((b * a.conj()).re).abs();
        assert!(
            phase_diff < 0.05,
            "Expected continuous phase across odd-bin blocks, got diff={phase_diff} rad (a={a:?}, b={b:?})"
        );
    }
}
