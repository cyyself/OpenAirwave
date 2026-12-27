use anyhow::{anyhow, Result};
use num_complex::Complex;
use openairwave_core::{DeviceConfig, WidebandRingBuffer};
use std::ffi::{c_char, c_double, c_int, c_long, c_longlong, c_void, CString};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

const SOAPY_SDR_RX: c_int = 1;

#[repr(C)]
struct SoapySDRDevice {
    _private: [u8; 0],
}

#[repr(C)]
struct SoapySDRStream {
    _private: [u8; 0],
}

#[repr(C)]
struct SoapySDRKwargs {
    size: usize,
    keys: *mut *mut c_char,
    vals: *mut *mut c_char,
}

extern "C" {
    fn SoapySDRDevice_makeStrArgs(args: *const c_char) -> *mut SoapySDRDevice;
    fn SoapySDRDevice_unmake(device: *mut SoapySDRDevice) -> c_int;
    fn SoapySDRDevice_setSampleRate(
        device: *mut SoapySDRDevice,
        direction: c_int,
        channel: usize,
        rate: c_double,
    ) -> c_int;
    fn SoapySDRDevice_setBandwidth(
        device: *mut SoapySDRDevice,
        direction: c_int,
        channel: usize,
        bw: c_double,
    ) -> c_int;
    fn SoapySDRDevice_setFrequency(
        device: *mut SoapySDRDevice,
        direction: c_int,
        channel: usize,
        frequency: c_double,
        args: *const SoapySDRKwargs,
    ) -> c_int;
    fn SoapySDRDevice_setGainMode(
        device: *mut SoapySDRDevice,
        direction: c_int,
        channel: usize,
        automatic: bool,
    ) -> c_int;
    fn SoapySDRDevice_setGain(
        device: *mut SoapySDRDevice,
        direction: c_int,
        channel: usize,
        value: c_double,
    ) -> c_int;
    fn SoapySDRDevice_setAntenna(
        device: *mut SoapySDRDevice,
        direction: c_int,
        channel: usize,
        name: *const c_char,
    ) -> c_int;
    fn SoapySDRDevice_setupStream(
        device: *mut SoapySDRDevice,
        direction: c_int,
        format: *const c_char,
        channels: *const usize,
        num_chans: usize,
        args: *const SoapySDRKwargs,
    ) -> *mut SoapySDRStream;
    fn SoapySDRDevice_getStreamMTU(
        device: *const SoapySDRDevice,
        stream: *mut SoapySDRStream,
    ) -> usize;
    fn SoapySDRDevice_activateStream(
        device: *mut SoapySDRDevice,
        stream: *mut SoapySDRStream,
        flags: c_int,
        time_ns: c_longlong,
        num_elems: usize,
    ) -> c_int;
    fn SoapySDRDevice_readStream(
        device: *mut SoapySDRDevice,
        stream: *mut SoapySDRStream,
        buffs: *const *mut c_void,
        num_elems: usize,
        flags: *mut c_int,
        time_ns: *mut c_longlong,
        timeout_us: c_long,
    ) -> c_int;
    fn SoapySDRDevice_deactivateStream(
        device: *mut SoapySDRDevice,
        stream: *mut SoapySDRStream,
        flags: c_int,
        time_ns: c_longlong,
    ) -> c_int;
    fn SoapySDRDevice_closeStream(
        device: *mut SoapySDRDevice,
        stream: *mut SoapySDRStream,
    ) -> c_int;
}

pub struct SoapyDevice {
    id: String,
    dev: *mut SoapySDRDevice,
    stream: *mut SoapySDRStream,
    mtu: usize,
}

unsafe impl Send for SoapyDevice {}

impl SoapyDevice {
    pub fn open(cfg: &DeviceConfig) -> Result<Self> {
        let args_c = CString::new(cfg.soapy_args.as_str())?;
        let dev = unsafe { SoapySDRDevice_makeStrArgs(args_c.as_ptr()) };
        if dev.is_null() {
            return Err(anyhow!(
                "SoapySDRDevice_makeStrArgs failed for device '{}' ({})",
                cfg.id,
                cfg.soapy_args
            ));
        }

        let if_freq = cfg.rf_to_if_hz(cfg.center_freq_hz);
        tracing::info!(
            device = %cfg.id,
            args = %cfg.soapy_args,
            rf_hz = cfg.center_freq_hz,
            if_hz = if_freq,
            offset_hz = cfg.freq_offset_hz,
            invert = cfg.invert_spectrum,
            sample_rate = cfg.sample_rate_hz,
            "Opening SoapySDR device"
        );

        unsafe {
            if let Some(ref ant) = cfg.antenna {
                let ant_c = CString::new(ant.as_str())?;
                let rc = SoapySDRDevice_setAntenna(dev, SOAPY_SDR_RX, 0, ant_c.as_ptr());
                if rc != 0 {
                    tracing::warn!(device = %cfg.id, antenna = %ant, rc, "setAntenna returned non-zero");
                }
            }

            let rc = SoapySDRDevice_setSampleRate(dev, SOAPY_SDR_RX, 0, cfg.sample_rate_hz as f64);
            if rc != 0 {
                SoapySDRDevice_unmake(dev);
                return Err(anyhow!("setSampleRate({}) failed with rc={rc}", cfg.sample_rate_hz));
            }

            let _ = SoapySDRDevice_setBandwidth(
                dev,
                SOAPY_SDR_RX,
                0,
                (cfg.sample_rate_hz as f64) * 0.90,
            );
            // Note: `cfg.ppm_correction` is already applied in `cfg.rf_to_if_hz()` above;
            // do not call `setFrequencyCorrection` to avoid double-scaling frequency!

            let rc = SoapySDRDevice_setFrequency(dev, SOAPY_SDR_RX, 0, if_freq, ptr::null());
            if rc != 0 {
                SoapySDRDevice_unmake(dev);
                return Err(anyhow!("setFrequency({if_freq}) failed with rc={rc}"));
            }

            let _ = SoapySDRDevice_setGainMode(dev, SOAPY_SDR_RX, 0, cfg.agc);
            if !cfg.agc {
                if let Some(gain) = cfg.gain_db {
                    let rc = SoapySDRDevice_setGain(dev, SOAPY_SDR_RX, 0, gain);
                    if rc != 0 {
                        tracing::warn!(device = %cfg.id, gain, rc, "setGain returned non-zero");
                    }
                }
            }

            let fmt_c = CString::new("CS16")?;
            let chan: usize = 0;
            let stream = SoapySDRDevice_setupStream(
                dev,
                SOAPY_SDR_RX,
                fmt_c.as_ptr(),
                &chan,
                1,
                ptr::null(),
            );
            if stream.is_null() {
                SoapySDRDevice_unmake(dev);
                return Err(anyhow!("setupStream(CS16) failed for device '{}'", cfg.id));
            }

            let mtu = SoapySDRDevice_getStreamMTU(dev, stream).clamp(4096, 131072);
            let rc = SoapySDRDevice_activateStream(dev, stream, 0, 0, 0);
            if rc != 0 {
                SoapySDRDevice_closeStream(dev, stream);
                SoapySDRDevice_unmake(dev);
                return Err(anyhow!("activateStream failed with rc={rc}"));
            }

            Ok(Self {
                id: cfg.id.clone(),
                dev,
                stream,
                mtu,
            })
        }
    }

    pub fn stream_into_ring_buffer(
        &mut self,
        rb: &WidebandRingBuffer,
        stop: &AtomicBool,
    ) -> Result<()> {
        let mut buf = vec![Complex::new(0i16, 0i16); self.mtu];
        let mut flags: c_int = 0;
        let mut time_ns: c_longlong = 0;
        let mut overflow_count: u64 = 0;
        let mut consecutive_errors: u32 = 0;
        let mut consecutive_timeouts: u32 = 0;

        while !stop.load(Ordering::Relaxed) {
            let mut ptr_buf = buf.as_mut_ptr() as *mut c_void;
            let ret = unsafe {
                SoapySDRDevice_readStream(
                    self.dev,
                    self.stream,
                    &mut ptr_buf as *const *mut c_void,
                    buf.len(),
                    &mut flags,
                    &mut time_ns,
                    250_000, // 250ms timeout
                )
            };

            if ret > 0 {
                consecutive_errors = 0;
                consecutive_timeouts = 0;
                rb.push_cs16(&buf[..ret as usize]);
            } else if ret == -4 {
                // SOAPY_SDR_OVERFLOW
                consecutive_timeouts = 0;
                overflow_count += 1;
                if overflow_count % 50 == 1 {
                    tracing::warn!(device = %self.id, overflow_count, "SDR RX overflow");
                }
            } else if ret == -1 {
                // SOAPY_SDR_TIMEOUT — detect wedged USB3 bus after 20 consecutive timeouts (5s)
                consecutive_timeouts += 1;
                if consecutive_timeouts >= 20 {
                    return Err(anyhow!("SoapySDR stream stalled after {consecutive_timeouts} consecutive timeouts"));
                }
            } else {
                consecutive_errors += 1;
                tracing::warn!(device = %self.id, ret, consecutive_errors, "SoapySDR readStream returned error");
                std::thread::sleep(std::time::Duration::from_millis(50));
                if consecutive_errors >= 40 {
                    return Err(anyhow!("SoapySDR stream aborted after {consecutive_errors} consecutive errors (last rc={ret})"));
                }
            }
        }
        Ok(())
    }
}

impl Drop for SoapyDevice {
    fn drop(&mut self) {
        unsafe {
            if !self.stream.is_null() {
                let _ = SoapySDRDevice_deactivateStream(self.dev, self.stream, 0, 0);
                let _ = SoapySDRDevice_closeStream(self.dev, self.stream);
            }
            if !self.dev.is_null() {
                let _ = SoapySDRDevice_unmake(self.dev);
            }
        }
        tracing::info!(device = %self.id, "Closed SoapySDR device cleanly");
    }
}
