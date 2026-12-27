# OpenAirwave

**OpenAirwave** is a high-performance, multi-SDR wideband WebSDR and aviation ATC intelligence platform written in **Rust**. It combines a **Vulkan Compute / CPU SIMD batched matrix channelizer**, **1x–128x interactive click-to-replay waterfall**, **1090 MHz ADS-B live map & polar radar**, **ACARS / VDL2 decoding**, **SQLite Multi-Track timeline**, and optional **AI transcription & `[ATC]`/`[ACFT]` speaker diarization**.

![OpenAirwave Cockpit](docs/screenshot.png)

---

## Highlights

- **GPU-Accelerated Wideband DSP** — Shared 65,536-pt 4-step FFT + batched `[K × 512]` channelizer (`~0.65 ms/block` @ 24 MSPS on AMD Radeon 540X Vulkan, with cross-arch CPU SIMD fallback).
- **Multi-SDR via SoapySDR** — USRP B210 (`uhd`), ADALM-Pluto (`plutosdr`), RX888 (`SDDC`), multiple RTL-SDRs, HackRF, Airspy, LimeSDR, bladeRF, plus external downconverter LO offset & spectrum inversion.
- **Interactive Waterfall & Click-to-Replay** — `1x–128x` zoom, magnetic channel snapping (`🧲`), click any past signal to replay saved audio or capture directly from the wideband IQ ring buffer, auto-pause live Listen on replay, and **`⛶ Focus` full-screen mode**.
- **Aviation Intelligence** — Dedicated **`🗺 Map` tab** (OpenStreetMap / ArcGIS Dark / CARTO Dark + classic Polar Scope), `✈ Flights` board with ADS-B fusion & METAR weather, daily ADS-B JSONL logger, and visual **ACARS / VDL2** cards.
- **AI Transcription & Dataset Pipeline** — OpenAI-compatible STT/LLM (`MOSS-Transcribe-Diarize`, `Qwen3-ASR`, `whisper.cpp`, etc.), `[ATC]`/`[ACFT]` role separation, configurable prompts & per-channel hotwords, `llm_logs` persistence, inline verification (`✎`), and `.jsonl` dataset export.
- **24/7 Production Ready** — SQLite WAL + sharded Opus/AAC/FLAC/WAV storage with FIFO disk-quota pruning, SNR-priority auto-scanner, hardened auth, Prometheus `/metrics`, and full `EN / 中文 / 日本語 / DE` i18n on Desktop & Mobile.

> For the full technical & feature breakdown, see **[docs/features.md](docs/features.md)** and **[docs/adsb-setup.md](docs/adsb-setup.md)**.

---

## Screenshots

### Interactive ADS-B Map (`⛶ Focus` Full-Screen Mode)
![ADS-B Map](docs/map.png)

### Flights & `[ATC]` / `[Aircraft]` Live Dialogue
![Flights & ATC Dialogue](docs/flights.png)

### Structured ACARS / VDL Mode 2 Cards
![ACARS / VDL2](docs/acars.png)

### Mobile Responsive Cockpit
<p align="center">
  <img src="docs/mobile.png" alt="Mobile Cockpit" width="340" />
</p>

---

## Architecture

```mermaid
flowchart LR
    SDR["Multi-SDR (B210 / PlutoSDR / RX888 / RTL-SDRs)"] --> RB["Wideband CS16 Ring Buffer"]
    RB --> DDC["Shared 65k FFT + [K x 512] Matrix DDC (Vulkan / CPU)"]
    DDC --> PIN["Pinned Channels (Recorder, RTMP/TCP, ACARS, VDL2)"]
    DDC --> AUTO["SNR-Priority Auto-Scanner"]
    DDC --> VFO["Dynamic VFO & IQ Capture"]
    ADSB["1090 MHz ADS-B (dump1090 / readsb)"] --> ENGINE["SQLite WAL + Sharded Store + ADS-B Logger"]
    PIN & AUTO --> STT["OpenAI-Compatible STT + LLM"] --> ENGINE
    ENGINE & VFO --> UI["Axum Web Cockpit + Map + Multi-Track"]
```

---

## Quick Start

### Prerequisites
- **Rust 1.85+** and **`libSoapySDR`** (`libsoapysdr-dev`) + your SDR driver (`uhd`, `rtlsdr`, `plutosdr`, `SDDC`, etc.)
- Optional: `ffmpeg` (Opus/AAC/FLAC archival & RTMP), Vulkan driver (e.g. Mesa RADV), `dump1090-fa`/`readsb` (ADS-B), `acarsdec` (ACARS), `dumpvdl2` (VDL2).

### Build & Run
```bash
cargo build --release --workspace

# 1. Hardware-free synthetic demo
./target/release/openairwave config/synthetic.toml

# 2. Single RTL-SDR VHF Airband
cp config/rtl-sdr-airband.toml config/openairwave.toml
./target/release/openairwave config/openairwave.toml

# 3. Multi-SDR workstation
cp config/openairwave.example.toml config/openairwave.toml
./target/release/openairwave config/openairwave.toml
```

Open **`http://localhost:8073`**, click **Settings**, and sign in with the temporary startup password printed in logs (or set `OPENAIRWAVE_ADMIN_PASSWORD`).

### Docker & systemd
```bash
docker build -t openairwave .
docker run -d --name openairwave -p 127.0.0.1:8073:8073 \
  --device /dev/bus/usb --device /dev/dri \
  -v openairwave-data:/app/data \
  -e OPENAIRWAVE_ADMIN_PASSWORD=change-me \
  openairwave
```
- **systemd**: See [`deploy/openairwave.service`](deploy/openairwave.service) and [`docs/adsb-setup.md`](docs/adsb-setup.md).
- **Benchmark**: `cargo run --release --bin dsp_bench` | **Metrics**: `GET /metrics`.

## Legal & Regulatory Notice

OpenAirwave is a **receive-only** software-defined radio (SDR) DSP tool provided strictly for personal offline study, signal-processing research, and educational use. Laws governing the **reception, recording, storage, transcription, and rebroadcasting** of aviation radio and flight data vary significantly by jurisdiction (the summary below is informational only and not legal advice):

- **United States / Canada / Australia**: Non-commercial hobbyist reception and streaming of unencrypted civil VHF ATC and ADS-B are generally permitted (e.g., U.S. 18 U.S.C. § 2511(2)(g)(ii)(IV) and 47 U.S.C. § 605 exemptions for readily accessible aeronautical communications; Canadian *Radiocommunication Act*; Australian *Radiocommunications Act 1992*), while commercial exploitation or intercepting private/encrypted communications remains restricted.
- **Japan**: Under the **Radio Act (電波法), Article 59**, disclosing or making use of the existence or contents of non-public radio communications addressed to specific recipients (including ATC) to third parties is prohibited — restricting any public streaming or sharing of recordings/transcripts.
- **United Kingdom**: Under the **Wireless Telegraphy Act 2006, Section 48**, obtaining information about the contents, sender, or addressee of non-public transmissions (including civil ATC) without authorization is an offence, which restricts unauthorized reception, recording, storage, and disclosure.
- **Germany & EU**: In Germany, **TDDDG § 5** (formerly TTDSG, secrecy of non-public radio) and **StGB § 201** (unauthorized recording of non-publicly spoken words) restrict listening to, recording, storing, and disclosing non-public ATC transmissions. Across the EU, **GDPR (Regulation (EU) 2016/679)** may also apply to retained voice recordings, transcripts, or ADS-B/ACARS logs attributable to identifiable individuals.
- **China**: Under the **Regulations on Radio Administration (无线电管理条例)**, **Data Security Law (数据安全法)**, and **Counter-Espionage Law (反间谍法)**, aviation VHF voice (ATC), ACARS, and VDL2 are dedicated non-public aeronautical bands; unauthorized public Internet rebroadcasting/live-streaming, sensitive-area collection or retention, and unauthorized cross-border forwarding of domestic aviation/ADS-B data are prohibited.

**Users are solely responsible** for verifying and complying with all applicable local and national radio, civil aviation, privacy, and data-security laws. Do not receive, record, store, transcribe, publicly rebroadcast, live-stream, redistribute, or forward aviation communications or flight data unless permitted by applicable law, and never monitor restricted/military bands. Never use inferred callsigns, transcripts, or decodes for operational navigation or safety-of-life decisions.

## License

MIT License — see [LICENSE](LICENSE). Vendored Leaflet 1.9.4 is licensed under BSD-2-Clause — see [web/vendor/LICENSE-leaflet.txt](web/vendor/LICENSE-leaflet.txt). Optional third-party map tiles (OSM/Esri/CARTO) and opt-in online lookups (`aviationweather.gov`, `api.adsbdb.com` when `route_lookup_enabled = true`) are subject to their respective providers' Terms of Use.
