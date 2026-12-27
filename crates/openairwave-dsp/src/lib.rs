pub mod cpu_ddc;
pub mod demod;
pub mod vulkan_ddc;

pub use demod::*;

use anyhow::Result;
use num_complex::Complex;

pub const SUB_FFT_SIZE: usize = 512;
pub const SUB_HOP_SIZE: usize = SUB_FFT_SIZE / 2; // 256 valid overlap-save output samples per block

#[derive(Debug, Clone, Copy)]
pub struct BatchChannelParam {
    /// Signed baseband offset in Hz (already adjusted for spectrum inversion).
    pub offset_hz: f64,
    /// Passband width in Hz.
    pub bandwidth_hz: f32,
    /// Sideband mode: 0 = symmetric (AM/FM/WFM/ACARS/VDL2), 1 = USB, 2 = LSB.
    pub sideband: u32,
}

pub struct BatchDdcOutput {
    /// Decimated baseband IQ for each channel: `channels[k]` has length `SUB_HOP_SIZE` (256).
    pub channels: Vec<Vec<Complex<f32>>>,
    /// Log-power spectrum in dB (0..255 quantized or f32 dB), length `waterfall_bins`.
    pub waterfall_db: Vec<f32>,
    /// Output baseband sample rate in Hz (`sample_rate_hz * SUB_FFT_SIZE / fft_size`).
    pub channel_sample_rate_hz: f64,
}

/// Unified Batch DDC engine supporting Vulkan Compute (RADV) with transparent CPU fallback.
pub enum BatchDdcEngine {
    Vulkan(vulkan_ddc::VulkanBatchDdc),
    Cpu(cpu_ddc::CpuBatchDdc),
}

impl BatchDdcEngine {
    pub fn new(
        preferred_backend: &str,
        sample_rate_hz: u32,
        waterfall_bins: usize,
        invert_spectrum: bool,
    ) -> Result<Self> {
        let fft_size = select_fft_size(sample_rate_hz);
        if preferred_backend == "cpu" {
            return Ok(Self::Cpu(cpu_ddc::CpuBatchDdc::new(
                fft_size,
                sample_rate_hz,
                waterfall_bins,
                invert_spectrum,
            )));
        }

        match vulkan_ddc::VulkanBatchDdc::new(
            fft_size,
            sample_rate_hz,
            waterfall_bins,
            invert_spectrum,
        ) {
            Ok(vk) => {
                tracing::info!(
                    adapter = %vk.adapter_name(),
                    fft_size,
                    sample_rate_hz,
                    "Initialized Vulkan Compute Batch DDC engine"
                );
                Ok(Self::Vulkan(vk))
            }
            Err(err) if preferred_backend == "auto" => {
                tracing::warn!("Vulkan Batch DDC unavailable ({err:#}); falling back to CPU");
                Ok(Self::Cpu(cpu_ddc::CpuBatchDdc::new(
                    fft_size,
                    sample_rate_hz,
                    waterfall_bins,
                    invert_spectrum,
                )))
            }
            Err(err) => Err(err),
        }
    }

    pub fn backend_name(&self) -> String {
        match self {
            Self::Vulkan(vk) => format!("Vulkan ({})", vk.adapter_name()),
            Self::Cpu(_) => "CPU (rustfft)".to_string(),
        }
    }

    pub fn fft_size(&self) -> usize {
        match self {
            Self::Vulkan(vk) => vk.fft_size(),
            Self::Cpu(cpu) => cpu.fft_size(),
        }
    }

    pub fn hop_size(&self) -> usize {
        self.fft_size() / 2
    }

    pub fn channel_sample_rate_hz(&self) -> f64 {
        match self {
            Self::Vulkan(vk) => vk.channel_sample_rate_hz(),
            Self::Cpu(cpu) => cpu.channel_sample_rate_hz(),
        }
    }

    /// Process one overlapping wideband IQ block of length `self.fft_size()` at monotonic
    /// `block_index` (`start_sample_index / hop_size`) into `channels.len()` decimated baseband IQ rows.
    pub fn process_block(
        &mut self,
        block_index: u64,
        wideband_block: &[Complex<f32>],
        channels: &[BatchChannelParam],
    ) -> Result<BatchDdcOutput> {
        match self {
            Self::Vulkan(vk) => vk.process_block(block_index, wideband_block, channels),
            Self::Cpu(cpu) => Ok(cpu.process_block(block_index, wideband_block, channels)),
        }
    }
}

/// Choose a 4-step-friendly power-of-two FFT size (65536 = 256x256 for wideband, 4096 = 64x64 for narrowband).
pub fn select_fft_size(sample_rate_hz: u32) -> usize {
    if sample_rate_hz >= 8_000_000 {
        65536
    } else {
        4096
    }
}
