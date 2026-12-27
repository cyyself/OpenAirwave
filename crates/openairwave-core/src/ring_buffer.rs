use num_complex::Complex;
use parking_lot::RwLock;

/// Compact wideband IQ ring buffer storing CS16 (4 bytes/sample) for
/// zero-miss time-shift rewind and squelch pre-roll across arbitrary frequencies.
pub struct WidebandRingBuffer {
    sample_rate_hz: u32,
    capacity: usize,
    inner: RwLock<RingInner>,
}

struct RingInner {
    data: Vec<Complex<i16>>,
    write_pos: usize,
    total_written: u64,
}

impl WidebandRingBuffer {
    pub fn new(sample_rate_hz: u32, capacity_samples: usize) -> Self {
        let cap = capacity_samples.max(sample_rate_hz as usize);
        Self {
            sample_rate_hz,
            capacity: cap,
            inner: RwLock::new(RingInner {
                data: vec![Complex::new(0, 0); cap],
                write_pos: 0,
                total_written: 0,
            }),
        }
    }

    pub fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    pub fn capacity_samples(&self) -> usize {
        self.capacity
    }

    pub fn max_seconds(&self) -> f32 {
        self.capacity as f32 / self.sample_rate_hz as f32
    }

    pub fn available_seconds(&self) -> f32 {
        let inner = self.inner.read();
        let avail = (inner.total_written as usize).min(self.capacity);
        avail as f32 / self.sample_rate_hz as f32
    }

    pub fn total_written(&self) -> u64 {
        self.inner.read().total_written
    }

    /// Push CS16 samples into the ring buffer.
    pub fn push_cs16(&self, samples: &[Complex<i16>]) {
        if samples.is_empty() {
            return;
        }
        let mut inner = self.inner.write();
        let cap = self.capacity;
        if samples.len() >= cap {
            let tail = &samples[samples.len() - cap..];
            inner.data.copy_from_slice(tail);
            inner.write_pos = 0;
            inner.total_written += samples.len() as u64;
            return;
        }
        let wp = inner.write_pos;
        let first = (cap - wp).min(samples.len());
        inner.data[wp..wp + first].copy_from_slice(&samples[..first]);
        let rem = samples.len() - first;
        if rem > 0 {
            inner.data[..rem].copy_from_slice(&samples[first..]);
        }
        inner.write_pos = (wp + samples.len()) % cap;
        inner.total_written += samples.len() as u64;
    }

    /// Push CF32 samples (normalized in [-1.0, 1.0]) into the CS16 ring buffer.
    pub fn push_cf32(&self, samples: &[Complex<f32>]) {
        if samples.is_empty() {
            return;
        }
        let mut inner = self.inner.write();
        let cap = self.capacity;
        let mut wp = inner.write_pos;
        for s in samples {
            let re = (s.re * 32767.0).clamp(-32768.0, 32767.0) as i16;
            let im = (s.im * 32767.0).clamp(-32768.0, 32767.0) as i16;
            inner.data[wp] = Complex::new(re, im);
            wp += 1;
            if wp == cap {
                wp = 0;
            }
        }
        inner.write_pos = wp;
        inner.total_written += samples.len() as u64;
    }

    /// Read `out.len()` samples as normalized CF32 starting at `start_sample_index` (monotonic).
    /// Returns `true` if the requested window is still in the buffer, `false` if evicted or not yet written.
    pub fn read_window_cf32(&self, start_sample_index: u64, out: &mut [Complex<f32>]) -> bool {
        let inner = self.inner.read();
        let len = out.len() as u64;
        let oldest = inner.total_written.saturating_sub(self.capacity as u64);
        if start_sample_index < oldest || start_sample_index + len > inner.total_written {
            return false;
        }
        let cap = self.capacity;
        // write_pos corresponds to total_written % cap
        let samples_behind = (inner.total_written - start_sample_index) as usize;
        let start_pos = (inner.write_pos + cap - (samples_behind % cap)) % cap;
        let scale = 1.0f32 / 32768.0;
        let first = (cap - start_pos).min(out.len());
        for i in 0..first {
            let c = inner.data[start_pos + i];
            out[i] = Complex::new(c.re as f32 * scale, c.im as f32 * scale);
        }
        let rem = out.len() - first;
        for i in 0..rem {
            let c = inner.data[i];
            out[first + i] = Complex::new(c.re as f32 * scale, c.im as f32 * scale);
        }
        true
    }

    /// Read the latest `out.len()` samples ending `seconds_ago` before the current head.
    pub fn read_ending_at_offset_cf32(&self, seconds_ago: f32, out: &mut [Complex<f32>]) -> bool {
        let total = self.total_written();
        let offset_samples = (seconds_ago.max(0.0) as f64 * self.sample_rate_hz as f64) as u64;
        let end_idx = total.saturating_sub(offset_samples);
        if end_idx < out.len() as u64 {
            return false;
        }
        self.read_window_cf32(end_idx - out.len() as u64, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ring_buffer_wrap_and_rewind() {
        let rb = WidebandRingBuffer::new(1000, 1000);
        let chunk: Vec<Complex<i16>> = (0..1500).map(|i| Complex::new(i as i16, -(i as i16))).collect();
        rb.push_cs16(&chunk);
        assert_eq!(rb.total_written(), 1500);
        let mut out = vec![Complex::new(0.0, 0.0); 10];
        // Read window starting at sample 1000 (0.5s ago)
        assert!(rb.read_window_cf32(1000, &mut out));
        assert!((out[0].re - 1000.0 / 32768.0).abs() < 1e-5);
        // Sample 400 has been overwritten
        assert!(!rb.read_window_cf32(400, &mut out));
    }
}
