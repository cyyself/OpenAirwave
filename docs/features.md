# OpenAirwave Feature & Architecture Reference

This document covers the detailed DSP pipeline, multi-SDR hardware options, audio processing, aviation intelligence modules, and AI transcription/dataset workflow in **OpenAirwave**.

---

## 1. Unified Batched Matrix DDC (Vulkan Compute & CPU SIMD)

Instead of spawning dozens of separate demodulator processes, OpenAirwave runs a single shared frequency-domain channelizer per SDR:

- **Shared Wideband FFT**: 65,536-pt 4-step FFT (coalesced 16×16 split-array `tile_re`/`tile_im` with zero LDS bank conflicts, 2-transpose path via 1-cycle bit-half swap, precomputed twiddle LUTs, and hardware `reverseBits`).
- **Batched `[K × 512]` Overlap-Save Channelizer**: Extracts all pinned channels, SNR-prioritized auto-discovered channels, and dynamic VFO listeners in a single GPU dispatch with a 128-sample guard band (`[128..384]`) to eliminate periodic AM carrier buzz, sub-bin fine NCO correction, and cached static Vulkan descriptors.
- **Measured Performance (AMD Radeon 540X, RADV Vulkan @ 24 MSPS, FFT=65536)**: `~0.65–0.72 ms/block` (34+ simultaneous channels well within the `1.365 ms` hop budget).
- **Cross-Arch CPU Fallback**: Automatic Rust SIMD CPU DDC fallback when no Vulkan compute adapter is available. Run `cargo run --release --bin dsp_bench` to benchmark your hardware.

---

## 2. Multi-SDR & External Downconverter Support (`SoapySDR`)

OpenAirwave concurrently drives multiple heterogeneous SDRs via `SoapySDR`:

- **Supported Hardware**: USRP B210 (`uhd`), ADALM-Pluto (`plutosdr` via `SoapyPlutoSDR` + `libiio`/`libad9361`), RX888 (`SDDC`), multiple RTL-SDR dongles (`serial=...`), HackRF (`hackrf`), Airspy (`airspy`), LimeSDR (`lime`), bladeRF (`bladerf`), and an offline `synthetic` demo driver.
- **Hardware Controls**: External LO `freq_offset_hz`, high-side LO `invert_spectrum`, `ppm_correction`, hardware AGC / manual gain, analog front-end bandwidth tuning, automatic USB stall/disconnect recovery, and graceful `SIGTERM` release.

### Multiple RTL-SDRs
Assign unique EEPROM serials with `rtl_eeprom -d 0 -s 00000101` and reference them in `config/openairwave.toml`:
```toml
soapy_args = "driver=rtlsdr,serial=00000101"
```

---

## 3. Aviation-Grade Audio, Squelch & Recording Storage

- **AM / Voice Pipeline**: Carrier-normalized AM (instantaneously equalizes strong nearby towers and weak distant aircraft), 4th-order Butterworth voice bandpass (`280–3100 Hz`), pre-decimation anti-alias filtering, soft impulse blanker, Hang-AGC, and **Hybrid Log-dB + Voice-to-Hiss Ratio (>3.4 kHz) Aviation Squelch** with automatic broadband noise-floor recovery.
- **Client-Side WebAudio Processing** (never alters saved recordings):
  - **`NR`**: 256-pt overlap-add Wiener spectral denoiser + analog voice bandpass/de-hiss.
  - **`TAIL`**: Lookahead squelch-tail cutter with smooth cosine fade-in/fade-out.
- **Sharded Storage & Compression**:
  - Recordings are stored in `YYYY/MM/DD/HH/MM/` sharded directories with optional inline or nighttime **Opus / AAC / FLAC** compression via `ffmpeg` and zero-waste HTTP `206 Range` byte-range seeking.
  - Backed by **SQLite WAL** and an indexed FIFO disk-quota pruner (`max_recordings_mb`).

---

## 4. Interactive Waterfall, Click-to-Replay & Focus Mode

- **`1x–128x` Zoomable/Pannable Waterfall**: Live history rescaling on zoom/pan, physically accurate IF passband display, 5 colormaps (`OpenWebRX`, `Black-Gold`, `Inferno`, `Thermal`, `Mono`), `25k / 8.33k / 12.5k / 5k` channel steps, and a **docked zero-occlusion top toolbar**.
- **Click-to-Replay & Ring-Buffer Capture (`⏪ Replay` / `🎯 Tune`)**:
  - Clicking any historical waterfall burst plays back the complete saved recording (`0s` start, clock-skew-proof `age_secs` server lookup).
  - If no saved recording exists for that spot (e.g. an unmonitored frequency or an in-progress transmission), OpenAirwave captures and demodulates the historical slice (`+2.0s` lead-in) directly from the live CS16 wideband ring buffer.
  - **Magnetic Snapping (`🧲`)** snaps clicks/drags cleanly onto monitored pinned and auto-discovered channels.
  - **Auto-Pause Live Listen**: Playing any recording from anywhere in the UI automatically pauses live `Listen` audio and resumes when playback ends or closes.
- **Focus Mode (`⛶ Focus`) & Mobile Ergonomics**:
  - One-click collapse of the SDR waterfall and left tuner/channel sidebar for full-screen Map / Flights / Multi-Track viewing.
  - Mobile-first (`<= 640px`) responsive layout with a collapsible channel rack drawer and horizontally scrollable feed tabs.

---

## 5. SNR-Priority Auto-Discovery Scanner

- Continuously scans the wideband spectrum using EMA-smoothed 3-bin peak SNR ranking to allocate up to `auto_scan_max_channels` GPU slots to the strongest unmonitored signals.
- Uses idle-first preemption (preferring unkeyed slots before preempting active recordings) and automatically calls `SquelchRecorder::flush()` on eviction so in-progress audio is never lost.

---

## 6. Aviation Intelligence: Interactive Map, Polar Scope, ADS-B Logger, ACARS & VDL2

- **Dedicated `🗺 Map` Tab & Classic `◎ Scope`**:
  - Full-height interactive dark Leaflet map (locally vendored, zero external JS CDN dependency) supporting **OpenStreetMap** (dark mode), **ArcGIS Dark**, **CARTO Dark**, and **No Tiles** (third-party tile servers are subject to their respective Terms of Use), with 50/100/200/300 km range rings, rotated aircraft icons (green = ADS-B Live, amber = VHF + ADS-B Active, red = Emergency `7700/7600/7500`), and 1-click jump to flight radio logs.
  - Classic **STARS/TRACON Canvas Polar Radar Scope** available as a 1-click toggle.
- **ADS-B Setup & Daily Track Logger**:
  - Polls local `dump1090-fa` / `readsb` `aircraft.json` and optionally writes compact daily JSONL track logs (`data/adsb/YYYY-MM-DD.jsonl`) with configurable interval and daily size cap. See [adsb-setup.md](adsb-setup.md) for the recommended `systemd` + RAM `tmpfs` guide.
- **ACARS, VDL Mode 2 & METAR**:
  - Structured visual **ACARS** (`acarsdec` bridge + pure-Rust fallback) and GPU-fed **VDL Mode 2** (`dumpvdl2` bridge) cards with ARINC-620 label decoding, route arrows, and ACK/Link filtering.
  - Live topbar **METAR** weather ribbon (`aviationweather.gov`).

---

## 7. AI Transcription, Speaker Diarization & Fine-Tuning Corpus

- **OpenAI-Compatible STT & LLM**:
  - Connects to any `/v1/audio/transcriptions` server (e.g. `MOSS-Transcribe-Diarize` via vLLM FP8, `Qwen3-ASR`, `whisper.cpp`) and optional `/v1/chat/completions` LLM to label `[ATC]` (Controller) vs `[ACFT]` (Aircraft) turns, extract multiple flight callsigns per clip, and automatically backfill missed clips after STT outages.
- **Customizable Prompts & `llm_logs` Persistence**:
  - Edit the global **LLM System Prompt** and per-channel **`stt_prompt`** hotwords directly in the Admin Console.
  - Every LLM request/response (including thinking/reasoning traces) is logged in SQLite `llm_logs` for auditing and fine-tuning.
- **Verification & Dataset Export**:
  - Inline Admin transcript & flight editor (`✎`) with verification bookmarks and one-click `.jsonl` dataset export (`/api/admin/dataset/export`).

---

## 8. Feeds, Security & Observability

- **Feeds**: Multi-Track DAW timeline (`1m`–`6h` + dynamic history), **Recordings frequency filter + infinite scroll**, and **scroll-preserving / frozen-on-scroll** Flights & Transcripts panels.
- **Hardened Auth**: Constant-time password comparison, brute-force login throttling, 7-day session TTL, optional login-to-listen, and dynamic VFO quota limits.
- **Observability & i18n**: Prometheus metrics at `GET /metrics`, TOML config export, and full 4-language UI (`EN` / `中文` / `日本語` / `DE`).
