# ADS-B (1090 MHz) & Polar Radar Setup Guide

OpenAirwave integrates live 1090 MHz ADS-B telemetry (altitude, ground speed, heading, distance, squawk, and polar radar tracks) by polling a standard `aircraft.json` endpoint produced by **`dump1090-fa`** or **`readsb`**.

Running `dump1090-fa` as a **systemd service** writing to Linux `/run` (`tmpfs` RAM disk) is the recommended production setup: it auto-starts on boot, auto-recovers on USB hiccups, and causes **zero SSD write wear**.

---

## 1. Install `dump1090-fa` (or `readsb`)

On Debian / Ubuntu / Raspberry Pi OS:

```bash
sudo apt update
sudo apt install -y dump1090-fa
```

> **Note:** If you already run `readsb`, `tar1090`, or FlightAware PiAware on the same machine or on your LAN, you can skip Sections 2–3 and point OpenAirwave directly to your existing `aircraft.json` URL (for example `http://127.0.0.1:8080/data/aircraft.json` or `http://<host>/tar1090/data/aircraft.json`).

---

## 2. Optional: Pin a Specific RTL-SDR Dongle (Multi-SDR Hosts)

If you have multiple RTL-SDR dongles (e.g., one for VHF Airband and one dedicated to 1090 MHz ADS-B), list their serial numbers:

```bash
rtl_test -t
```

You can also assign a custom serial (e.g., `00001090`) with `rtl_eeprom -s 00001090`, then pass `--device 00001090` to `dump1090-fa` so it never grabs your VHF dongle.

---

## 3. Install the Recommended `systemd` Services

Ready-to-use unit files are provided in [`deploy/systemd/`](../deploy/systemd/):

- [`openairwave-adsb.service`](../deploy/systemd/openairwave-adsb.service) — runs `dump1090-fa` and writes `aircraft.json` every 2 seconds to `/run/openairwave-adsb` (`tmpfs` RAM disk).
- [`openairwave-adsb-http.service`](../deploy/systemd/openairwave-adsb-http.service) — serves `/run/openairwave-adsb` locally on `http://127.0.0.1:8088/aircraft.json` (loopback-only).

Install and enable them (replace `User=openairwave` with your Linux username, e.g. `$USER`):

```bash
sudo sed "s/User=openairwave/User=$USER/g" deploy/systemd/openairwave-adsb.service \
  | sudo tee /etc/systemd/system/openairwave-adsb.service >/dev/null
sudo sed "s/User=openairwave/User=$USER/g" deploy/systemd/openairwave-adsb-http.service \
  | sudo tee /etc/systemd/system/openairwave-adsb-http.service >/dev/null

sudo systemctl daemon-reload
sudo systemctl enable --now openairwave-adsb.service openairwave-adsb-http.service
```

---

## 4. Verify the Live JSON Feed

Check service health and verify `aircraft.json`:

```bash
systemctl status openairwave-adsb.service openairwave-adsb-http.service --no-pager
curl -s http://127.0.0.1:8088/aircraft.json | head -c 400
```

You should see JSON containing `"now": ...` and `"aircraft": [...]`.

---

## 5. Enable in OpenAirwave (WebUI or TOML)

### Option A — WebUI (Recommended, Live Hot-Reload)
1. Open **Settings → ADS-B & Radar** (requires admin login).
2. Enable **Live ADS-B Polling**.
3. Set **aircraft.json URL** to `http://127.0.0.1:8088/aircraft.json` and **Poll Interval** to `2` seconds.
4. Enter your receiver **Station Latitude** and **Station Longitude** (decimal degrees) to unlock the Polar Radar Scope and aircraft distance calculation.
5. Click **Save ADS-B & Apply Live**.

### Option B — `config/openairwave.toml`

```toml
[adsb]
enabled = true
aircraft_json_url = "http://127.0.0.1:8088/aircraft.json"
poll_secs = 2
station_lat = 37.6213
station_lon = -122.3790
```

---

## 6. Multi-Receiver ADS-B Merging (Covering Blind Spots Across LAN)

If a building or terrain blocks one direction (for example, north vs. south balcony), you can deploy a second RTL-SDR + `dump1090-fa` on another LAN host and merge both feeds seamlessly:

1. On the secondary host (e.g. `192.168.1.20`), install `openairwave-adsb.service` and bind `openairwave-adsb-http.service` to its LAN IP instead of `127.0.0.1`:
   ```ini
   ExecStart=/usr/bin/python3 -m http.server 8088 --bind 192.168.1.20 -d /run/openairwave-adsb
   ```
2. In OpenAirwave (**Settings → ADS-B & Radar** or `config/openairwave.toml`), list all `aircraft.json` URLs separated by commas:
   ```toml
   aircraft_json_url = "http://127.0.0.1:8088/aircraft.json, http://192.168.1.20:8088/aircraft.json"
   ```

OpenAirwave polls all endpoints concurrently and merges observations by **24-bit ICAO transponder hex**, automatically combining callsigns, squawks, altitudes, and the freshest GPS positions (`seen_pos`) across every active receiver.
