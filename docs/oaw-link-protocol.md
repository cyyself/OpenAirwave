# OAW-Link v1 — OpenAirwave Distributed Edge Receiver Protocol

## Overview
**OAW-Link v1** is a lightweight, transport-agnostic protocol connecting remote SDR edge nodes (another `openairwave --edge` instance, a Zynq-7020 FPGA PL+PS daemon, Raspberry Pi, etc.) to a central **OpenAirwave Hub**.

Instead of streaming 400–600 Mbps of raw wideband IQ over TCP, the edge node performs local channelization/demodulation/digital decoding and streams only:
1. **Waterfall spectrum** (`0x01`, ~160 kbps @ 20 fps, 1024 `u8` bins);
2. **Squelch-gated channel audio + RF SNR/signal telemetry** (`0x02`, < 1 Mbps average; 21-byte header only when muted, `S16_LE` PCM or Opus when open);
3. **Decoded ACARS / VDL2 messages** (JSON text frames, < 10 kbps, deduplicated at the Hub over a 3-second window).

## Transport & Authentication
- **Endpoint**: `ws://<hub-host>:<port>/ws/edge`
- **Auth**: `Authorization: Bearer <admin_password>` header (preferred; `?token=<admin_password>` query parameter is also accepted for simple clients). Validated in constant time against the Hub's effective admin password (fail-closed; `openairwave --edge` also supports the `OAW_EDGE_TOKEN` environment variable).
- **Reconnect**: Edge clients should automatically reconnect with exponential backoff (1s–5s) if the Hub restarts or the network drops.

## Message Types

### 1. Text Frames (JSON Control & Decoded Digital Events)

#### Edge -> Hub: `hello` (sent immediately on connect)
```json
{
  "type": "hello",
  "protocol": "oaw-link/1",
  "device_id": "pluto-north",
  "backend": "Vulkan / Zynq-7020 PL",
  "center_freq_hz": 126000000,
  "sample_rate_hz": 16000000,
  "audio_sample_rate": 24000
}
```

#### Hub -> Edge: `sync_channels` (sent on `hello`; reconnect to refresh after Hub channel edits)
```json
{
  "type": "sync_channels",
  "device_id": "pluto-north",
  "channels": [
    {
      "slot": 0,
      "channel_id": "__divshadow:pluto-north:tower",
      "name": "Tower",
      "freq_hz": 119325000,
      "mode": "am",
      "bandwidth_hz": 10000,
      "squelch_db": 7.0
    },
    {
      "slot": 1,
      "channel_id": "__divshadow:pluto-north:acars-1",
      "name": "ACARS 131.225",
      "freq_hz": 131225000,
      "mode": "acars",
      "bandwidth_hz": 10000,
      "squelch_db": -105.0
    }
  ]
}
```
- `slot` (`u16`, `0..65534`) is the compact numeric ID used in binary `0x02` audio frames to avoid sending string channel IDs 50 times/sec per channel.

#### Edge -> Hub: `aviation` (decoded ACARS / VDL2 frame)
```json
{
  "type": "aviation",
  "protocol": "ACARS",
  "channel_id": "__divshadow:pluto-north:acars-1",
  "freq_hz": 131225000,
  "flight": "UAL0179",
  "tail": "N0179X",
  "label": "A3",
  "text": "CLRD TO ZZZZ OFF 05 VIA SID1A",
  "signal_db": -14.2
}
```
The Hub normalizes `__divshadow:<edge>:<ch>` to `<ch>` and runs 3-second packet-level deduplication against all other SDRs.

---

### 2. Binary Frames (Little-Endian Media & Telemetry)

#### `0x01` — Wideband Waterfall Frame (13-byte header + N `u8` bins)
| Offset | Size | Type | Field |
|---:|---:|---|---|
| `0` | 1 | `u8` | `0x01` (Waterfall) |
| `1` | 8 | `i64 LE` | `center_freq_hz` |
| `9` | 4 | `u32 LE` | `sample_rate_hz` |
| `13` | `N` | `[u8]` | Log-magnitude spectrum bins (typically `N = 1024`) |

#### `0x02` — Channel Audio + SNR Telemetry Frame (21-byte header + optional PCM payload)
| Offset | Size | Type | Field |
|---:|---:|---|---|
| `0` | 1 | `u8` | `0x02` (Channel Audio / Telemetry) |
| `1` | 2 | `u16 LE` | `slot` (from `sync_channels`) |
| `3` | 1 | `u8` | `codec` (`0 = PCM16_LE mono`, `1 = Opus` reserved) |
| `4` | 1 | `u8` | `flags` (`bit 0 = squelch_open`, `bit 1 = has_rf_snr`, `bit 2 = has_audio_payload`) |
| `5` | 4 | `f32 LE` | `signal_db` (channel RF power in dBFS) |
| `9` | 4 | `f32 LE` | `snr_db` (RF SNR above noise floor in dB) |
| `13` | 8 | `u64 LE` | `ts_ms` (edge monotonic or Unix timestamp in ms) |
| `21` | `2*M` | `[i16 LE]` | Optional mono PCM16 samples (`M = 480` for 20 ms @ 24 kHz). May be empty (`0 bytes`) when `squelch_open == false` to save bandwidth! |

> **Pre-roll recommendation**: When `squelch_open` transitions `false -> true`, the edge node may send up to ~200 ms of buffered pre-roll PCM so the first syllable is never clipped. When `squelch_open == false` and no payload is sent, the Hub synthesizes silence for `Voting Diversity` pacing while still tracking live `signal_db`, `snr_db`, and `fresh` status.
