use anyhow::{anyhow, Context, Result};
use bytemuck::{Pod, Zeroable};
use num_complex::Complex;
use wgpu::util::DeviceExt;

use crate::{BatchChannelParam, BatchDdcOutput, SUB_FFT_SIZE, SUB_HOP_SIZE};

const MAX_BATCH_CHANNELS: usize = 64;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct TransposeUniform {
    dim: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct FftUniform {
    n: u32,
    dim: u32,      // sqrt(N): 256 for 65536, 64 for 4096
    log2_dim: u32, // 8 for 256, 6 for 64
    pass: u32,     // 0 = row FFT + 4-step twiddle, 1 = row FFT
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WaterfallUniform {
    n: u32,
    waterfall_bins: u32,
    invert_spectrum: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Pod, Zeroable)]
struct ChannelGpuDesc {
    center_bin: i32,
    half_bw_bins: f32,
    trans_bins: f32,
    sideband: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct BatchDdcUniform {
    n: u32,
    num_channels: u32,
    invert_spectrum: u32,
    block_parity: u32,
}

/// Vulkan Compute (wgpu -> Mesa RADV) Frequency-Domain Matrix Batch DDC.
///
/// Optimized GCN4 / RDNA pipeline per wideband IQ block (all in a single command submission):
/// 1. Coalesced 16x16 padded-LDS Tile Transpose + Coalesced Row FFT (2 elems/thread, twiddle LUT, hardware reverseBits)
/// 2. Waterfall PSD reduction directly from shared wideband spectrum
/// 3. 1-dispatch Batched Matrix Slice + Filter + 512-pt Shared-Memory IFFT (twiddle LUT, 10 barriers)
/// 4. Combined single-buffer readback + cached channel descriptors
#[allow(dead_code)]
pub struct VulkanBatchDdc {
    adapter_name: String,
    fft_size: usize,
    dim: u32,
    log2_dim: u32,
    sample_rate_hz: u32,
    waterfall_bins: usize,
    invert_spectrum: bool,

    device: wgpu::Device,
    queue: wgpu::Queue,

    transpose_pipeline: wgpu::ComputePipeline,
    fft_pipeline: wgpu::ComputePipeline,
    wf_pipeline: wgpu::ComputePipeline,
    batch_pipeline: wgpu::ComputePipeline,

    buf_input: wgpu::Buffer,
    buf_scratch: wgpu::Buffer,
    buf_spectrum: wgpu::Buffer,
    buf_wf_out: wgpu::Buffer,
    buf_channels_desc: wgpu::Buffer,
    buf_batch_out: wgpu::Buffer,
    /// Single combined readback buffer: `[0..wf_bytes)` = waterfall_db, `[wf_bytes..)` = batch IQ
    buf_readback: wgpu::Buffer,

    buf_batch_u: wgpu::Buffer,

    bg_tr_in_to_scr: wgpu::BindGroup,
    bg_fft0: wgpu::BindGroup,
    bg_tr_spec_to_scr: wgpu::BindGroup,
    bg_fft1: wgpu::BindGroup,
    bg_wf: wgpu::BindGroup,
    bg_batch: wgpu::BindGroup,

    last_ch_descs: Vec<ChannelGpuDesc>,
    scratch_descs: Vec<ChannelGpuDesc>,
}

impl VulkanBatchDdc {
    pub fn new(
        fft_size: usize,
        sample_rate_hz: u32,
        waterfall_bins: usize,
        invert_spectrum: bool,
    ) -> Result<Self> {
        let (dim, log2_dim) = match fft_size {
            65536 => (256u32, 8u32),
            4096 => (64u32, 6u32),
            other => return Err(anyhow!("Unsupported Vulkan 4-step FFT size: {other}")),
        };
        let waterfall_bins = waterfall_bins.max(64);

        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..Default::default()
        });

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        }))
        .ok_or_else(|| anyhow!("No Vulkan GPU adapter found"))?;

        let info = adapter.get_info();
        if info.device_type == wgpu::DeviceType::Cpu {
            return Err(anyhow!(
                "Only CPU software Vulkan adapter found ({}); preferring native CPU FFT",
                info.name
            ));
        }

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("openairwave-vulkan-dsp"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_defaults(),
                memory_hints: wgpu::MemoryHints::Performance,
            },
            None,
        ))
        .context("Failed to open Vulkan compute device")?;

        // Build shaders
        let transpose_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tile_transpose_16x16"),
            source: wgpu::ShaderSource::Wgsl(TRANSPOSE_WGSL.into()),
        });
        let fft_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("wideband_row_fft"),
            source: wgpu::ShaderSource::Wgsl(build_fft_wgsl(dim).into()),
        });
        let wf_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("waterfall_psd"),
            source: wgpu::ShaderSource::Wgsl(WATERFALL_WGSL.into()),
        });
        let batch_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("batch_slice_ifft_512"),
            source: wgpu::ShaderSource::Wgsl(BATCH_DDC_512_WGSL.into()),
        });

        // Pipelines
        let tr_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tr_bgl"),
            entries: &[
                storage_entry(0, true),
                storage_entry(1, false),
                uniform_entry(2),
            ],
        });
        let transpose_pipeline =
            create_compute_pipeline(&device, "tr_pipe", &tr_bgl, &transpose_shader, "main");

        let fft_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fft_bgl"),
            entries: &[
                storage_entry(0, true),  // src
                storage_entry(1, false), // dst
                storage_entry(2, true),  // twiddle LUT (dim/2 entries)
                uniform_entry(3),
            ],
        });
        let fft_pipeline =
            create_compute_pipeline(&device, "fft_pipe", &fft_bgl, &fft_shader, "main");

        let wf_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wf_bgl"),
            entries: &[
                storage_entry(0, true),
                storage_entry(1, false),
                uniform_entry(2),
            ],
        });
        let wf_pipeline = create_compute_pipeline(&device, "wf_pipe", &wf_bgl, &wf_shader, "main");

        let batch_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("batch_bgl"),
            entries: &[
                storage_entry(0, true),  // wideband spectrum
                storage_entry(1, true),  // channel descriptors
                storage_entry(2, false), // output [K x 256] complex f32
                storage_entry(3, true),  // twiddle LUT (256 entries for 512-pt IFFT)
                uniform_entry(4),
            ],
        });
        let batch_pipeline =
            create_compute_pipeline(&device, "batch_pipe", &batch_bgl, &batch_shader, "main");

        // Precompute twiddle LUTs (eliminates >1.6B sin/cos calls/sec on GPU!)
        let half_dim = (dim / 2) as usize;
        let mut tw_fft = Vec::with_capacity(half_dim * 2);
        for k in 0..half_dim {
            let angle = -std::f64::consts::TAU * (k as f64) / (dim as f64);
            tw_fft.push(angle.cos() as f32);
            tw_fft.push(angle.sin() as f32);
        }
        let buf_tw_fft = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("tw_fft_lut"),
            contents: bytemuck::cast_slice(&tw_fft),
            usage: wgpu::BufferUsages::STORAGE,
        });

        let mut tw_ifft512 = Vec::with_capacity(SUB_HOP_SIZE * 2);
        for k in 0..SUB_HOP_SIZE {
            let angle = std::f64::consts::TAU * (k as f64) / (SUB_FFT_SIZE as f64);
            tw_ifft512.push(angle.cos() as f32);
            tw_ifft512.push(angle.sin() as f32);
        }
        let buf_tw_ifft512 = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("tw_ifft512_lut"),
            contents: bytemuck::cast_slice(&tw_ifft512),
            usage: wgpu::BufferUsages::STORAGE,
        });

        // Buffers
        let complex_bytes = (fft_size * 8) as u64;
        let buf_input = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wb_input"),
            size: complex_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let buf_scratch = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wb_scratch"),
            size: complex_bytes,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });
        let buf_spectrum = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wb_spectrum"),
            size: complex_bytes,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        });

        let wf_bytes = (waterfall_bins * 4) as u64;
        let buf_wf_out = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wf_out"),
            size: wf_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });

        let ch_desc_bytes = (MAX_BATCH_CHANNELS * std::mem::size_of::<ChannelGpuDesc>()) as u64;
        let buf_channels_desc = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ch_desc"),
            size: ch_desc_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let batch_out_bytes = (MAX_BATCH_CHANNELS * SUB_HOP_SIZE * 8) as u64;
        let buf_batch_out = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("batch_out"),
            size: batch_out_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });

        let buf_readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("combined_readback"),
            size: wf_bytes + batch_out_bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let buf_tr_u = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("tr_u"),
            contents: bytemuck::bytes_of(&TransposeUniform {
                dim,
                _pad0: 0,
                _pad1: 0,
                _pad2: 0,
            }),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let buf_fft_u0 = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("fft_u0"),
            contents: bytemuck::bytes_of(&FftUniform {
                n: fft_size as u32,
                dim,
                log2_dim,
                pass: 0,
            }),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let buf_fft_u1 = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("fft_u1"),
            contents: bytemuck::bytes_of(&FftUniform {
                n: fft_size as u32,
                dim,
                log2_dim,
                pass: 1,
            }),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let buf_wf_u = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("wf_u"),
            contents: bytemuck::bytes_of(&WaterfallUniform {
                n: fft_size as u32,
                waterfall_bins: waterfall_bins as u32,
                invert_spectrum: if invert_spectrum { 1 } else { 0 },
                _pad: 0,
            }),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let buf_batch_u = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("batch_u"),
            size: std::mem::size_of::<BatchDdcUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        // 4-step coalesced FFT dataflow (only 2 transposes — consumers index X_T[k1*D + k2] via bit-half swap!):
        // 1. Transpose(buf_input -> buf_scratch)
        // 2. RowFFT0+Twiddle(buf_scratch -> buf_spectrum)
        // 3. Transpose(buf_spectrum -> buf_scratch)
        // 4. RowFFT1(buf_scratch -> buf_spectrum)  <-- transposed spectrum X_T[k1*D + k2] lives in buf_spectrum!
        let bg_tr_in_to_scr = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bg_tr_in_to_scr"),
            layout: &tr_bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: buf_input.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: buf_scratch.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: buf_tr_u.as_entire_binding() },
            ],
        });
        let bg_fft0 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bg_fft0"),
            layout: &fft_bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: buf_scratch.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: buf_spectrum.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: buf_tw_fft.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: buf_fft_u0.as_entire_binding() },
            ],
        });
        let bg_tr_spec_to_scr = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bg_tr_spec_to_scr"),
            layout: &tr_bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: buf_spectrum.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: buf_scratch.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: buf_tr_u.as_entire_binding() },
            ],
        });
        let bg_fft1 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bg_fft1"),
            layout: &fft_bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: buf_scratch.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: buf_spectrum.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: buf_tw_fft.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: buf_fft_u1.as_entire_binding() },
            ],
        });
        // Transposed spectrum X_T[k1*D + k2] is in buf_spectrum after step 4 (eliminates 3rd transpose!)
        let bg_wf = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bg_wf"),
            layout: &wf_bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: buf_spectrum.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: buf_wf_out.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: buf_wf_u.as_entire_binding() },
            ],
        });
        let bg_batch = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bg_batch"),
            layout: &batch_bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: buf_spectrum.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: buf_channels_desc.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: buf_batch_out.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: buf_tw_ifft512.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 4, resource: buf_batch_u.as_entire_binding() },
            ],
        });

        Ok(Self {
            adapter_name: format!("{} ({:?})", info.name, info.backend),
            fft_size,
            dim,
            log2_dim,
            sample_rate_hz,
            waterfall_bins,
            invert_spectrum,
            device,
            queue,
            transpose_pipeline,
            fft_pipeline,
            wf_pipeline,
            batch_pipeline,
            buf_input,
            buf_scratch,
            buf_spectrum,
            buf_wf_out,
            buf_channels_desc,
            buf_batch_out,
            buf_readback,
            buf_batch_u,
            bg_tr_in_to_scr,
            bg_fft0,
            bg_tr_spec_to_scr,
            bg_fft1,
            bg_wf,
            bg_batch,
            last_ch_descs: Vec::with_capacity(MAX_BATCH_CHANNELS),
            scratch_descs: Vec::with_capacity(MAX_BATCH_CHANNELS),
        })
    }

    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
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
    ) -> Result<BatchDdcOutput> {
        if wideband_block.len() != self.fft_size {
            return Err(anyhow!(
                "Expected wideband block of {}, got {}",
                self.fft_size,
                wideband_block.len()
            ));
        }
        if channels.len() > MAX_BATCH_CHANNELS {
            tracing::warn!(
                requested = channels.len(),
                max = MAX_BATCH_CHANNELS,
                "GPU batch channel limit reached; truncating excess channels"
            );
        }
        let k = channels.len().min(MAX_BATCH_CHANNELS);

        // Upload wideband IQ
        let raw_iq: &[u8] = unsafe {
            std::slice::from_raw_parts(
                wideband_block.as_ptr() as *const u8,
                wideband_block.len() * 8,
            )
        };
        self.queue.write_buffer(&self.buf_input, 0, raw_iq);

        // Upload channel descriptors ONLY when changed (saves 732 staging writes/sec)
        let bin_hz = self.sample_rate_hz as f64 / self.fft_size as f64;
        if k > 0 {
            self.scratch_descs.clear();
            for ch in &channels[..k] {
                let center_bin = (ch.offset_hz / bin_hz).round() as i32;
                let half_bw_bins = ((ch.bandwidth_hz as f64 * 0.5) / bin_hz).max(1.0) as f32;
                let trans_bins = (half_bw_bins * 0.15).max(1.5);
                self.scratch_descs.push(ChannelGpuDesc {
                    center_bin,
                    half_bw_bins,
                    trans_bins,
                    sideband: ch.sideband,
                });
            }
            if self.scratch_descs != self.last_ch_descs {
                self.queue.write_buffer(
                    &self.buf_channels_desc,
                    0,
                    bytemuck::cast_slice(&self.scratch_descs),
                );
                self.last_ch_descs.clear();
                self.last_ch_descs.extend_from_slice(&self.scratch_descs);
            }
            self.queue.write_buffer(
                &self.buf_batch_u,
                0,
                bytemuck::bytes_of(&BatchDdcUniform {
                    n: self.fft_size as u32,
                    num_channels: k as u32,
                    invert_spectrum: if self.invert_spectrum { 1 } else { 0 },
                    block_parity: (block_index & 1) as u32,
                }),
            );
        }

        let tr_wg = self.dim / 16;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("ddc") });

        {
            let mut cpass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("openairwave_matrix_ddc"),
                timestamp_writes: None,
            });
            // Coalesced 4-step Wideband FFT
            cpass.set_pipeline(&self.transpose_pipeline);
            cpass.set_bind_group(0, &self.bg_tr_in_to_scr, &[]);
            cpass.dispatch_workgroups(tr_wg, tr_wg, 1);

            cpass.set_pipeline(&self.fft_pipeline);
            cpass.set_bind_group(0, &self.bg_fft0, &[]);
            cpass.dispatch_workgroups(self.dim, 1, 1);

            cpass.set_pipeline(&self.transpose_pipeline);
            cpass.set_bind_group(0, &self.bg_tr_spec_to_scr, &[]);
            cpass.dispatch_workgroups(tr_wg, tr_wg, 1);

            cpass.set_pipeline(&self.fft_pipeline);
            cpass.set_bind_group(0, &self.bg_fft1, &[]);
            cpass.dispatch_workgroups(self.dim, 1, 1);

            // Waterfall PSD (reads transposed spectrum directly via bit-half swap)
            cpass.set_pipeline(&self.wf_pipeline);
            cpass.set_bind_group(0, &self.bg_wf, &[]);
            let wf_wg = (self.waterfall_bins as u32 + 63) / 64;
            cpass.dispatch_workgroups(wf_wg, 1, 1);

            // Batched [K x 512] Slice + Filter + IFFT
            if k > 0 {
                cpass.set_pipeline(&self.batch_pipeline);
                cpass.set_bind_group(0, &self.bg_batch, &[]);
                cpass.dispatch_workgroups(k as u32, 1, 1);
            }
        }

        let wf_bytes = (self.waterfall_bins * 4) as u64;
        let batch_bytes = (k * SUB_HOP_SIZE * 8) as u64;
        encoder.copy_buffer_to_buffer(&self.buf_wf_out, 0, &self.buf_readback, 0, wf_bytes);
        if k > 0 {
            encoder.copy_buffer_to_buffer(
                &self.buf_batch_out,
                0,
                &self.buf_readback,
                wf_bytes,
                batch_bytes,
            );
        }

        self.queue.submit(Some(encoder.finish()));

        // Single combined map_async + unmap per block (cuts Vulkan sync ops in half)
        let total_bytes = wf_bytes + batch_bytes;
        let rb_slice = self.buf_readback.slice(0..total_bytes);
        let (tx, rx) = std::sync::mpsc::channel();
        rb_slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        self.device.poll(wgpu::Maintain::Wait);
        rx.recv()??;

        let (waterfall_db, out_channels) = {
            let view = rb_slice.get_mapped_range();
            let wf_end = wf_bytes as usize;
            let waterfall_db: Vec<f32> = bytemuck::cast_slice(&view[..wf_end]).to_vec();
            let mut out_channels = Vec::with_capacity(k);
            if k > 0 {
                let floats: &[f32] = bytemuck::cast_slice(&view[wf_end..]);
                for ch_idx in 0..k {
                    let base = ch_idx * SUB_HOP_SIZE * 2;
                    let mut row = Vec::with_capacity(SUB_HOP_SIZE);
                    for i in 0..SUB_HOP_SIZE {
                        row.push(Complex::new(floats[base + 2 * i], floats[base + 2 * i + 1]));
                    }
                    out_channels.push(row);
                }
            }
            (waterfall_db, out_channels)
        };
        self.buf_readback.unmap();

        let _ = self.log2_dim;
        Ok(BatchDdcOutput {
            channels: out_channels,
            waterfall_db,
            channel_sample_rate_hz: self.channel_sample_rate_hz(),
        })
    }
}

fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn create_compute_pipeline(
    device: &wgpu::Device,
    label: &str,
    bgl: &wgpu::BindGroupLayout,
    shader: &wgpu::ShaderModule,
    entry_point: &str,
) -> wgpu::ComputePipeline {
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[bgl],
        push_constant_ranges: &[],
    });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: Some(&layout),
        module: shader,
        entry_point: Some(entry_point),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    })
}

/// Coalesced 16x16 shared-memory tile transpose with split f32 +1 padded arrays (true 0 LDS bank conflicts).
const TRANSPOSE_WGSL: &str = r#"
struct TrUniform {
    dim: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
};

@group(0) @binding(0) var<storage, read> src: array<vec2<f32>>;
@group(0) @binding(1) var<storage, read_write> dst: array<vec2<f32>>;
@group(0) @binding(2) var<uniform> u: TrUniform;

var<workgroup> tile_re: array<f32, 272>; // 16 * 17 f32 stride => gcd(17, 32) = 1 (0 bank conflicts)
var<workgroup> tile_im: array<f32, 272>;

@compute @workgroup_size(16, 16, 1)
fn main(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let x = wid.x * 16u + lid.x;
    let y = wid.y * 16u + lid.y;
    let v = src[y * u.dim + x];
    let in_idx = lid.y * 17u + lid.x;
    tile_re[in_idx] = v.x;
    tile_im[in_idx] = v.y;
    workgroupBarrier();
    let ox = wid.y * 16u + lid.x;
    let oy = wid.x * 16u + lid.y;
    let out_idx = lid.x * 17u + lid.y;
    dst[oy * u.dim + ox] = vec2<f32>(tile_re[out_idx], tile_im[out_idx]);
}
"#;

/// Coalesced 1D Row FFT (dim/2 threads handling 2 elements/thread = 0 wasted threads,
/// 0 sin/cos in inner loop via LUT, hardware reverseBits, bitwise indexing, 9 barriers for 256-pt).
fn build_fft_wgsl(dim: u32) -> String {
    let half_dim = dim / 2;
    format!(
        r#"
struct Uniforms {{
    n: u32,
    dim: u32,
    log2_dim: u32,
    pass_id: u32,
}};

@group(0) @binding(0) var<storage, read> src: array<vec2<f32>>;
@group(0) @binding(1) var<storage, read_write> dst: array<vec2<f32>>;
@group(0) @binding(2) var<storage, read> tw_lut: array<vec2<f32>>;
@group(0) @binding(3) var<uniform> u: Uniforms;

var<workgroup> smem: array<vec2<f32>, {dim}>;

fn cmul(a: vec2<f32>, b: vec2<f32>) -> vec2<f32> {{
    return vec2<f32>(a.x * b.x - a.y * b.y, a.x * b.y + a.y * b.x);
}}

@compute @workgroup_size({half_dim}, 1, 1)
fn main(@builtin(workgroup_id) wid: vec3<u32>, @builtin(local_invocation_id) lid: vec3<u32>) {{
    let wg = wid.x;
    let tid = lid.x;
    let row_base = wg * u.dim;
    let shift = 32u - u.log2_dim;

    // Coalesced row load into bit-reversed LDS slots (2 elements per thread)
    let i0 = tid;
    let i1 = tid + {half_dim}u;
    smem[reverseBits(i0) >> shift] = src[row_base + i0];
    smem[reverseBits(i1) >> shift] = src[row_base + i1];
    workgroupBarrier();

    // Radix-2 DIT FFT: every thread owns a disjoint (idx_a, idx_b) butterfly => 1 barrier per stage!
    for (var s = 0u; s < u.log2_dim; s = s + 1u) {{
        let half = 1u << s;
        let block = tid >> s;
        let pos = tid & (half - 1u);
        let idx_a = (block << (s + 1u)) + pos;
        let idx_b = idx_a + half;

        let a = smem[idx_a];
        let b = smem[idx_b];
        let tw = tw_lut[pos << (u.log2_dim - 1u - s)];
        let bt = cmul(b, tw);

        smem[idx_a] = a + bt;
        smem[idx_b] = a - bt;
        workgroupBarrier();
    }}

    var v0 = smem[i0];
    var v1 = smem[i1];
    if (u.pass_id == 0u) {{
        // 4-step twiddle W_N^(wg * col) for col = i0, i1
        let k_scale = -6.283185307179586 / f32(u.n);
        let a0 = k_scale * f32(wg * i0);
        let a1 = k_scale * f32(wg * i1);
        v0 = cmul(v0, vec2<f32>(cos(a0), sin(a0)));
        v1 = cmul(v1, vec2<f32>(cos(a1), sin(a1)));
    }}
    // Coalesced row store
    dst[row_base + i0] = v0;
    dst[row_base + i1] = v1;
}}
"#
    )
}

const WATERFALL_WGSL: &str = r#"
struct WfUniform {
    n: u32,
    waterfall_bins: u32,
    invert_spectrum: u32,
    _pad: u32,
};

@group(0) @binding(0) var<storage, read> spectrum: array<vec2<f32>>;
@group(0) @binding(1) var<storage, read_write> wf_db: array<f32>;
@group(0) @binding(2) var<uniform> u: WfUniform;

@compute @workgroup_size(64, 1, 1)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let px = gid.x;
    if (px >= u.waterfall_bins) {
        return;
    }
    let bins_per_px = max(f32(u.n) / f32(u.waterfall_bins), 1.0);
    let s_start = u32(f32(px) * bins_per_px);
    let s_end = min(max(u32(f32(px + 1u) * bins_per_px), s_start + 1u), u.n);
    let inv_n2 = 1.0 / (f32(u.n) * f32(u.n));
    let half_n = u.n >> 1u;
    let mask = u.n - 1u;
    let log2_d = select(6u, 8u, u.n == 65536u);
    let d_mask = (1u << log2_d) - 1u;

    var max_p = 1e-12;
    for (var sb = s_start; sb < s_end; sb = sb + 1u) {
        let raw_bin = (sb + half_n) & mask;
        let tr_bin = ((raw_bin & d_mask) << log2_d) | (raw_bin >> log2_d);
        let c = spectrum[tr_bin];
        let p = (c.x * c.x + c.y * c.y) * inv_n2;
        if (p > max_p) {
            max_p = p;
        }
    }
    let out_idx = select(px, u.waterfall_bins - 1u - px, u.invert_spectrum != 0u);
    wf_db[out_idx] = 10.0 * log(max_p) / 2.302585092994046;
}
"#;

/// 1 workgroup per channel (256 threads handling 512 points = 2 points/thread).
/// Optimized: hardware reverseBits, twiddle LUT (0 sin/cos), bitwise indexing, 10 barriers total.
const BATCH_DDC_512_WGSL: &str = r#"
struct ChannelDesc {
    center_bin: i32,
    half_bw_bins: f32,
    trans_bins: f32,
    sideband: u32,
};

struct BatchUniform {
    n: u32,
    num_channels: u32,
    invert_spectrum: u32,
    block_parity: u32,
};

@group(0) @binding(0) var<storage, read> spectrum: array<vec2<f32>>;
@group(0) @binding(1) var<storage, read> channels: array<ChannelDesc>;
@group(0) @binding(2) var<storage, read_write> out_iq: array<vec2<f32>>;
@group(0) @binding(3) var<storage, read> tw_lut: array<vec2<f32>>;
@group(0) @binding(4) var<uniform> u: BatchUniform;

var<workgroup> smem: array<vec2<f32>, 512>;

fn cmul(a: vec2<f32>, b: vec2<f32>) -> vec2<f32> {
    return vec2<f32>(a.x * b.x - a.y * b.y, a.x * b.y + a.y * b.x);
}

fn mask_gain(signed_bin: f32, half_bw: f32, trans: f32, sideband: u32) -> f32 {
    if (sideband == 1u && signed_bin < 0.0) { return 0.0; }
    if (sideband == 2u && signed_bin > 0.0) { return 0.0; }
    let d = abs(signed_bin);
    if (d <= half_bw - trans) {
        return 1.0;
    } else if (d >= half_bw + trans) {
        return 0.0;
    }
    let t = (d - (half_bw - trans)) / (2.0 * trans);
    return 0.5 * (1.0 + cos(3.141592653589793 * t));
}

fn fetch_sliced(ch: ChannelDesc, m: u32, scale: f32) -> vec2<f32> {
    let signed_m = select(i32(m) - 512, i32(m), m < 256u);
    let gain = mask_gain(f32(signed_m), ch.half_bw_bins, ch.trans_bins, ch.sideband);
    if (gain <= 0.0) {
        return vec2<f32>(0.0, 0.0);
    }
    let bin_delta = select(signed_m, -signed_m, u.invert_spectrum != 0u);
    let src_bin = bitcast<u32>(ch.center_bin + bin_delta) & (u.n - 1u);
    let log2_d = select(6u, 8u, u.n == 65536u);
    let d_mask = (1u << log2_d) - 1u;
    let tr_bin = ((src_bin & d_mask) << log2_d) | (src_bin >> log2_d);
    var v = spectrum[tr_bin] * (gain * scale);
    if (u.invert_spectrum != 0u) {
        v.y = -v.y;
    }
    return v;
}

@compute @workgroup_size(256, 1, 1)
fn main(@builtin(workgroup_id) wid: vec3<u32>, @builtin(local_invocation_id) lid: vec3<u32>) {
    let ch_idx = wid.x;
    if (ch_idx >= u.num_channels) {
        return;
    }
    let tid = lid.x;
    let ch = channels[ch_idx];
    let scale = 1.0 / f32(u.n);

    // Load 2 elements per thread in bit-reversed order for 512-pt IFFT (hardware reverseBits)
    let i0 = tid;
    let i1 = tid + 256u;
    smem[i0] = fetch_sliced(ch, reverseBits(i0) >> 23u, scale);
    smem[i1] = fetch_sliced(ch, reverseBits(i1) >> 23u, scale);
    workgroupBarrier();

    // 9-stage Radix-2 IFFT: disjoint (idx_a, idx_b) per thread => 1 barrier per stage + LUT twiddles
    for (var s = 0u; s < 9u; s = s + 1u) {
        let half = 1u << s;
        let block = tid >> s;
        let pos = tid & (half - 1u);
        let idx_a = (block << (s + 1u)) + pos;
        let idx_b = idx_a + half;

        let a = smem[idx_a];
        let b = smem[idx_b];
        let tw = tw_lut[pos << (8u - s)];
        let bt = cmul(b, tw);

        smem[idx_a] = a + bt;
        smem[idx_b] = a - bt;
        workgroupBarrier();
    }

    // Overlap-Save for zero-phase symmetric frequency-domain filter:
    // keep middle half [128..384] so both ends have 128 samples of guard band against circular wrap-around.
    // Inter-block phase continuity for 50% overlap: multiply by (-1)^(center_bin * block_parity).
    let odd_bin = (abs(ch.center_bin) & 1) != 0;
    let sign = select(1.0, -1.0, odd_bin && (u.block_parity != 0u));
    out_iq[ch_idx * 256u + tid] = smem[tid + 128u] * sign;
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu_ddc::CpuBatchDdc;

    #[test]
    fn test_vulkan_matches_cpu_exact_multi_channel_and_bench() {
        let fft_size = 65536usize;
        let fs = 24_000_000u32;
        let wf_bins = 1024usize;
        let mut vk = match VulkanBatchDdc::new(fft_size, fs, wf_bins, false) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("Skipping Vulkan test (no GPU available): {e:#}");
                return;
            }
        };
        let mut cpu = CpuBatchDdc::new(fft_size, fs, wf_bins, false);

        // Build multi-tone + AM-modulated wideband IQ signal
        let hop = fft_size / 2;
        let total = fft_size + hop * 2;
        let mut wb = Vec::with_capacity(total);
        for n in 0..total {
            let t = n as f64 / fs as f64;
            let am = 1.0 + 0.6 * (std::f64::consts::TAU * 1000.0 * t).cos();
            let s1 = Complex::from_polar(0.25 * am, std::f64::consts::TAU * (-2_345_000.0) * t);
            let s2 = Complex::from_polar(0.18, std::f64::consts::TAU * (5_125_000.0) * t);
            let s3 = Complex::from_polar(0.12, std::f64::consts::TAU * (8_975_000.0) * t);
            let sum = s1 + s2 + s3;
            wb.push(Complex::new(sum.re as f32, sum.im as f32));
        }

        let channels = vec![
            BatchChannelParam { offset_hz: -2_345_000.0, bandwidth_hz: 10_000.0, sideband: 0 },
            BatchChannelParam { offset_hz: 5_125_000.0, bandwidth_hz: 12_500.0, sideband: 0 },
            BatchChannelParam { offset_hz: 8_975_000.0, bandwidth_hz: 25_000.0, sideband: 0 },
            BatchChannelParam { offset_hz: -2_345_000.0, bandwidth_hz: 6_000.0, sideband: 1 },
        ];

        // Verify exact equivalence across even AND odd block_index!
        for blk in 0..3u64 {
            let start = blk as usize * hop;
            let slice = &wb[start..start + fft_size];
            let out_vk = vk.process_block(blk, slice, &channels).unwrap();
            let out_cpu = cpu.process_block(blk, slice, &channels);

            let mut max_iq_err = 0.0f32;
            for ch in 0..channels.len() {
                for i in 0..SUB_HOP_SIZE {
                    let err = (out_vk.channels[ch][i] - out_cpu.channels[ch][i]).norm();
                    if err > max_iq_err {
                        max_iq_err = err;
                    }
                }
            }
            let mut max_wf_err = 0.0f32;
            for i in 0..wf_bins {
                let err = (out_vk.waterfall_db[i] - out_cpu.waterfall_db[i]).abs();
                if err > max_wf_err {
                    max_wf_err = err;
                }
            }
            assert!(
                max_iq_err < 2e-4,
                "block {blk}: Vulkan vs CPU IQ mismatch: max_err={max_iq_err}"
            );
            assert!(
                max_wf_err < 0.05,
                "block {blk}: Vulkan vs CPU waterfall_db mismatch: max_err={max_wf_err} dB"
            );
        }

        // Verify exact equivalence across (65536/4096) x (invert=false/true), sideband 0/1/2, k=0, and descriptor mutation!
        for &(test_n, inv) in &[(4096usize, false), (4096usize, true), (65536usize, false), (65536usize, true)] {
            let mut v = VulkanBatchDdc::new(test_n, fs, wf_bins, inv).unwrap();
            let mut c = CpuBatchDdc::new(test_n, fs, wf_bins, inv);
            let test_ch = vec![
                BatchChannelParam { offset_hz: -2_345_000.0, bandwidth_hz: 10_000.0, sideband: 0 },
                BatchChannelParam { offset_hz: 5_125_000.0, bandwidth_hz: 12_500.0, sideband: 1 },
                BatchChannelParam { offset_hz: 8_975_000.0, bandwidth_hz: 25_000.0, sideband: 2 },
            ];
            let s0 = &wb[0..test_n];
            // Also test k=0 (waterfall only)
            let wf_only_vk = v.process_block(0, s0, &[]).unwrap();
            let wf_only_cpu = c.process_block(0, s0, &[]);
            assert!(wf_only_vk.channels.is_empty());
            for i in 0..wf_bins {
                assert!((wf_only_vk.waterfall_db[i] - wf_only_cpu.waterfall_db[i]).abs() < 0.05);
            }
            // Test even + odd blocks with full channels
            for blk in 0..2u64 {
                let st = blk as usize * (test_n / 2);
                let sl = &wb[st..st + test_n];
                let ov = v.process_block(blk, sl, &test_ch).unwrap();
                let oc = c.process_block(blk, sl, &test_ch);
                for ch in 0..test_ch.len() {
                    for i in 0..SUB_HOP_SIZE {
                        let err = (ov.channels[ch][i] - oc.channels[ch][i]).norm();
                        assert!(err < 2e-4, "n={test_n} inv={inv} blk={blk} ch={ch}: err={err}");
                    }
                }
            }
        }

        // Benchmark 30 channels (typical wideband airband deployment)
        let bench_ch: Vec<BatchChannelParam> = (0..30)
            .map(|i| BatchChannelParam {
                offset_hz: -9_000_000.0 + (i as f64) * 600_000.0,
                bandwidth_hz: 10_000.0,
                sideband: 0,
            })
            .collect();
        let slice = &wb[0..fft_size];
        for b in 0..10u64 {
            let _ = vk.process_block(b, slice, &bench_ch).unwrap();
        }
        let iters = 100u64;
        let t0 = std::time::Instant::now();
        for b in 0..iters {
            let _ = vk.process_block(b, slice, &bench_ch).unwrap();
        }
        let avg_ms = t0.elapsed().as_secs_f64() * 1000.0 / (iters as f64);
        eprintln!(
            "VulkanBatchDdc ({}) 65536-pt + 30ch: {:.3} ms/block (budget 1.365 ms)",
            vk.adapter_name(),
            avg_ms
        );
    }
}
