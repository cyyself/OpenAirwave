use anyhow::Result;
use num_complex::Complex;
use openairwave_dsp::{
    cpu_ddc::CpuBatchDdc, vulkan_ddc::VulkanBatchDdc, BatchChannelParam,
};
use std::f32::consts::TAU;
use std::time::Instant;

fn main() -> Result<()> {
    let sample_rate = 24_000_000u32;
    let fft_size = 65536usize;
    let wf_bins = 1024usize;

    // Synthesize a 24 MSPS wideband IQ block containing 3 distinct RF tones
    let mut wb = vec![Complex::new(0.0f32, 0.0); fft_size];
    let tones = [-5_000_000.0f32, 1_200_000.0, 6_500_000.0];
    for (i, slot) in wb.iter_mut().enumerate() {
        let t = i as f32 / sample_rate as f32;
        let mut s = Complex::new(0.0f32, 0.0);
        for &f in &tones {
            let ph = TAU * f * t;
            s += Complex::new(ph.cos(), ph.sin()) * 0.25;
        }
        *slot = s;
    }

    let mut cpu = CpuBatchDdc::new(fft_size, sample_rate, wf_bins, false);
    let mut vk = VulkanBatchDdc::new(fft_size, sample_rate, wf_bins, false)?;
    println!("=== OpenAirwave Matrix Batch DDC Benchmark (24 MSPS, FFT=65536) ===");
    println!("GPU Adapter: {}", vk.adapter_name());

    // 1. Numerical accuracy check (GPU vs CPU)
    let verify_channels = vec![
        BatchChannelParam { offset_hz: -5_000_000.0, bandwidth_hz: 10_000.0, sideband: 0 },
        BatchChannelParam { offset_hz: 1_200_000.0, bandwidth_hz: 10_000.0, sideband: 0 },
        BatchChannelParam { offset_hz: 6_500_000.0, bandwidth_hz: 10_000.0, sideband: 0 },
    ];
    let cpu_ref = cpu.process_block(0, &wb, &verify_channels);
    let vk_out = vk.process_block(0, &wb, &verify_channels)?;
    let mut max_err = 0.0f32;
    for (c_row, v_row) in cpu_ref.channels.iter().zip(vk_out.channels.iter()) {
        for (a, b) in c_row.iter().zip(v_row.iter()) {
            let err = (*a - *b).norm();
            if err > max_err {
                max_err = err;
            }
        }
    }
    println!("Accuracy check (GPU vs CPU max complex abs error): {:.6}", max_err);

    // 2. Throughput sweep across K = 1, 8, 16, 32, 64 simultaneous channels
    println!("\n{:>8} | {:>12} | {:>12} | {:>10} | {:>14}", "Channels", "CPU ms/blk", "GPU ms/blk", "Speedup", "GPU Real-Time?");
    println!("{}", "-".repeat(68));

    // Real-time budget for 1 hop (32768 samples @ 24 MSPS) = 1.365 ms
    let rt_budget_ms = (fft_size as f64 / 2.0) / (sample_rate as f64) * 1000.0;
    for &k in &[1usize, 8, 16, 32, 64] {
        let channels: Vec<BatchChannelParam> = (0..k)
            .map(|idx| BatchChannelParam {
                offset_hz: -10_000_000.0 + (idx as f64) * 300_000.0,
                bandwidth_hz: 10_000.0,
                sideband: 0,
            })
            .collect();

        // Warmup
        let _ = cpu.process_block(0, &wb, &channels);
        let _ = vk.process_block(0, &wb, &channels)?;

        let iters = 25;
        let t0 = Instant::now();
        for i in 0..iters {
            let _ = cpu.process_block(i as u64, &wb, &channels);
        }
        let cpu_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        let t1 = Instant::now();
        for i in 0..iters {
            let _ = vk.process_block(i as u64, &wb, &channels)?;
        }
        let gpu_ms = t1.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        let speedup = cpu_ms / gpu_ms;
        let rt_str = if gpu_ms < rt_budget_ms {
            format!("YES ({:.1}x)", rt_budget_ms / gpu_ms)
        } else {
            format!("NO ({:.2}x)", rt_budget_ms / gpu_ms)
        };
        println!(
            "{:>8} | {:>12.3} | {:>12.3} | {:>9.2}x | {:>14}",
            k, cpu_ms, gpu_ms, speedup, rt_str
        );
    }
    println!("\n(Real-time hop budget at 24 MSPS, hop=32768: {:.3} ms/block)", rt_budget_ms);
    Ok(())
}
