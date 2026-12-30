// OpenAirwave V2 Pro Workstation Cockpit
const state = {
  devices: [],
  channels: [],
  discovered: [],
  activeDeviceId: null,
  centerFreqHz: 128_000_000,
  sampleRateHz: 24_000_000,
  // Viewport zoom & pan
  viewZoom: 1,
  viewCenterHz: 128_000_000,
  // Tuner
  tunedFreqHz: 118_100_000,
  stepHz: parseInt(localStorage.getItem("oaw_step_hz") || "25000", 10),
  bandwidthHz: parseInt(localStorage.getItem("oaw_bw_hz") || "10000", 10),
  useUtc: localStorage.getItem("oaw_utc") === "1",
  codeMode: localStorage.getItem("oaw_code_mode") || "icao",
  mode: "am",
  autoSquelch: true,
  squelchDb: parseFloat(localStorage.getItem("oaw_auto_sql") || "7.0"),
  manualSquelchDb: -82,
  timeOffsetSecs: 0,
  // Waterfall
  wfSource: localStorage.getItem("oaw_wf_src") || "merged",
  audioSource: localStorage.getItem("oaw_audio_src") || "auto",
  colormap: localStorage.getItem("oaw_colormap") || "openwebrx",
  wfGainOffset: parseFloat(localStorage.getItem("oaw_wfgain") || "0"),
  wfAutoFloor: null,
  wfRowTs: [],
  wfReplayMode: localStorage.getItem("oaw_wf_replay") !== "0",
  wfReplayBusy: false,
  // Filters & Audio
  rackFilter: "all",
  rackSort: localStorage.getItem("oaw_ch_sort") || "default",
  audioEnabled: false,
  livePausedByReplay: false,
  replayPending: false,
  replaySeq: 0,
  nrEnabled: localStorage.getItem("oaw_nr") === "1",
  tailCutEnabled: localStorage.getItem("oaw_tail_cut") !== "0",
  pcmLookahead: [],
  tailWasMuted: true,
  wsRadio: null,
  wsEvents: null,
  audioCtx: null,
  nrChain: null,
  recSourceWired: false,
  nextPlayTime: 0,
  counts: { tr: 0, rec: 0, av: 0 },
  // Multi-track NLE timeline state
  transcripts: [],
  flights: new Map(),
  aviationMsgs: [],
  adsb: {},
  routes: {},
  routePending: new Set(),
  bookmarks: new Set(JSON.parse(localStorage.getItem("oaw_bookmarks") || "[]")),
  fltFilter: "",
  fltDirty: false,
  recOldestTs: null,
  recLoadingMore: false,
  recReachedEnd: false,
  recReqSeq: 0,
  recTotal: null,
  trOldestTs: null,
  trLoadingMore: false,
  trReachedEnd: false,
  trReqSeq: 0,
  trTotal: null,
  avOldestTs: null,
  avLoadingMore: false,
  avReachedEnd: false,
  avReqSeq: 0,
  avTotal: null,
  fltDbMode: false,
  fltDbOffset: 0,
  fltDbTotal: 0,
  fltDbLoading: false,
  fltDbReachedEnd: false,
  fltDbReqSeq: 0,
  tlWindowSecs: 300,
  tlExtraPastSecs: 0,
  tlLoadingMore: false,
  tlReachedStart: false,
  tlAutoFollow: true,
  tlProgrammaticScroll: false,
  tlPausedAtMs: null,
  tlSelectedId: null,
  tlLastLoadMs: 0,
  tlLastRenderScrollL: -1,
  tlScrollRaf: 0,
};

// ===== Non-Blue Classic RF Colormaps =====
const PALETTES = {
  openwebrx: [
    [0.00, 0, 0, 0],
    [0.18, 8, 10, 18],
    [0.34, 18, 42, 64],
    [0.50, 32, 138, 128],
    [0.68, 242, 214, 56],
    [0.84, 255, 112, 16],
    [0.94, 235, 32, 24],
    [1.00, 255, 255, 255],
  ],
  blackgold: [
    [0.00, 3, 4, 6],
    [0.25, 22, 16, 8],
    [0.50, 96, 58, 12],
    [0.72, 218, 146, 28],
    [0.90, 255, 218, 110],
    [1.00, 255, 252, 236],
  ],
  inferno: [
    [0.00, 0, 0, 4],
    [0.24, 48, 12, 66],
    [0.48, 138, 34, 106],
    [0.70, 224, 86, 56],
    [0.88, 252, 188, 68],
    [1.00, 252, 254, 208],
  ],
  thermal: [
    [0.00, 0, 0, 0],
    [0.28, 72, 6, 14],
    [0.54, 196, 36, 12],
    [0.78, 252, 162, 18],
    [0.93, 255, 238, 120],
    [1.00, 255, 255, 255],
  ],
  mono: [
    [0.00, 2, 2, 4],
    [0.35, 42, 46, 52],
    [0.70, 152, 160, 170],
    [1.00, 252, 254, 255],
  ],
};

function buildColormap(name) {
  const stops = PALETTES[name] || PALETTES.openwebrx;
  const lut = new Uint8ClampedArray(256 * 3);
  for (let i = 0; i < 256; i++) {
    const t = i / 255;
    let r = 0, g = 0, b = 0;
    for (let j = 0; j < stops.length - 1; j++) {
      const [p0, r0, g0, b0] = stops[j];
      const [p1, r1, g1, b1] = stops[j + 1];
      if (t >= p0 && t <= p1) {
        const f = (t - p0) / Math.max(1e-6, p1 - p0);
        r = Math.round(r0 + (r1 - r0) * f);
        g = Math.round(g0 + (g1 - g0) * f);
        b = Math.round(b0 + (b1 - b0) * f);
        break;
      }
    }
    lut[i * 3] = r;
    lut[i * 3 + 1] = g;
    lut[i * 3 + 2] = b;
  }
  return lut;
}
let activeLut = buildColormap(state.colormap);

// ===== Viewport Math (Zoom & Pan) =====
function viewSpanHz() {
  return state.sampleRateHz / state.viewZoom;
}
function clampViewCenter() {
  const halfFull = state.sampleRateHz / 2;
  const halfView = viewSpanHz() / 2;
  const minC = state.centerFreqHz - halfFull + halfView;
  const maxC = state.centerFreqHz + halfFull - halfView;
  state.viewCenterHz = Math.min(maxC, Math.max(minC, state.viewCenterHz));
}
function viewBounds() {
  clampViewCenter();
  const half = viewSpanHz() / 2;
  return { start: state.viewCenterHz - half, end: state.viewCenterHz + half, span: half * 2 };
}
let wfScratchCanvas = null;
function rescaleWaterfallHistory(oldB, newB) {
  if (!wfCanvas || !wfCtx || !oldB || !newB) return;
  const w = wfCanvas.width, h = wfCanvas.height;
  if (w <= 0 || h <= 0 || newB.span <= 0) return;
  if (Math.abs(oldB.start - newB.start) < 1 && Math.abs(oldB.span - newB.span) < 1) return;
  if (!wfScratchCanvas) wfScratchCanvas = document.createElement("canvas");
  if (wfScratchCanvas.width !== w || wfScratchCanvas.height !== h) {
    wfScratchCanvas.width = w;
    wfScratchCanvas.height = h;
  }
  const sctx = wfScratchCanvas.getContext("2d");
  sctx.clearRect(0, 0, w, h);
  sctx.drawImage(wfCanvas, 0, 0);

  wfCtx.fillStyle = "#05070b";
  wfCtx.fillRect(0, 0, w, h);
  const dstX = ((oldB.start - newB.start) / newB.span) * w;
  const dstW = (oldB.span / newB.span) * w;
  if (Number.isFinite(dstX) && Number.isFinite(dstW) && dstW > 0.5 && dstX < w && dstX + dstW > 0) {
    wfCtx.imageSmoothingEnabled = true;
    wfCtx.drawImage(wfScratchCanvas, 0, 0, w, h, dstX, 0, dstW, h);
  }
}

function setZoom(z, anchorHz) {
  const oldB = viewBounds();
  state.viewZoom = Math.min(128, Math.max(1, z));
  if (anchorHz !== undefined) state.viewCenterHz = anchorHz;
  clampViewCenter();
  const newB = viewBounds();
  rescaleWaterfallHistory(oldB, newB);
  document.querySelectorAll(".hud-btn[data-zoom]").forEach((b) => {
    b.classList.toggle("active", parseFloat(b.dataset.zoom) === state.viewZoom);
  });
  drawRuler();
  updateCursor();
}

// ===== Canvases =====
const wfCanvas = document.getElementById("waterfall-canvas");
const wfCtx = wfCanvas.getContext("2d");
const specCanvas = document.getElementById("spectrum-canvas");
const specCtx = specCanvas.getContext("2d");
const rulerCanvas = document.getElementById("ruler-canvas");
const rulerCtx = rulerCanvas.getContext("2d");

function resizeCanvases() {
  const prevWfW = wfCanvas.width, prevWfH = wfCanvas.height;
  for (const c of [wfCanvas, specCanvas, rulerCanvas]) {
    const rect = c.parentElement.getBoundingClientRect();
    c.width = Math.max(300, Math.floor(rect.width));
    c.height = Math.max(20, Math.floor(rect.height));
  }
  if (wfCanvas.width !== prevWfW || wfCanvas.height !== prevWfH) {
    state.wfRowTs = [];
  }
  drawRuler();
  updateCursor();
}
window.addEventListener("resize", resizeCanvases);

function drawRuler() {
  const w = rulerCanvas.width, h = rulerCanvas.height;
  rulerCtx.clearRect(0, 0, w, h);
  rulerCtx.fillStyle = "#848d9e";
  rulerCtx.strokeStyle = "rgba(255,255,255,0.16)";
  rulerCtx.font = "10.5px ui-monospace, SFMono-Regular, Menlo, monospace";

  const { start, span } = viewBounds();
  const ticks = w < 520 ? 4 : 10;
  const decimals = span < 4_000_000 ? 3 : 2;
  for (let i = 0; i <= ticks; i++) {
    const x = (i / ticks) * w;
    const hz = start + (i / ticks) * span;
    rulerCtx.beginPath();
    rulerCtx.moveTo(x, h - 5);
    rulerCtx.lineTo(x, h);
    rulerCtx.stroke();
    if (i > 0 && i < ticks) {
      rulerCtx.fillText((hz / 1e6).toFixed(decimals), x - 20, h - 8);
    }
  }
  renderPins();
}

function renderPins() {
  const layer = document.getElementById("pin-layer");
  layer.innerHTML = "";
  const { start, end, span } = viewBounds();
  const showLabels = state.viewZoom >= 4;
  const tooltip = document.getElementById("hover-tooltip");

  const addPin = (freqHz, cls, label, mode, deviceId) => {
    if (freqHz < start || freqHz > end) return;
    const pct = ((freqHz - start) / span) * 100;
    const pin = document.createElement("div");
    pin.className = "sig-pin " + cls;
    pin.style.left = pct + "%";
    if (showLabels) {
      const lbl = document.createElement("span");
      lbl.className = "pin-lbl";
      lbl.textContent = label;
      pin.appendChild(lbl);
    }
    pin.onmouseenter = (e) => {
      tooltip.textContent = `${label} · ${(freqHz / 1e6).toFixed(3)} MHz`;
      tooltip.style.left = Math.min(wfCanvas.width - 180, Math.max(10, e.clientX - wfCanvas.getBoundingClientRect().left + 10)) + "px";
      tooltip.classList.remove("hidden");
    };
    pin.onmouseleave = () => tooltip.classList.add("hidden");
    pin.onclick = () => tuneTo(deviceId, freqHz, mode);
    layer.appendChild(pin);
  };

  for (const ch of state.channels) {
    if (!channelVisibleOnDevice(ch, state.activeDeviceId)) continue;
    const isDig = ch.mode === "acars" || ch.mode === "vdl2";
    addPin(ch.freq_hz, isDig ? "digital" : "", ch.name, isDig ? "am" : ch.mode, state.activeDeviceId);
  }
  for (const d of dedupDiscovered(state.discovered.filter((x) => x.active && discoveredVisibleOnWaterfall(x)))) {
    addPin(d.freq_hz, "auto", `AUTO ${(d.freq_hz / 1e6).toFixed(3)}`, "am", state.activeDeviceId);
  }
}

function passbandVisualPx(span, cssW) {
  const bwHz = state.mode === "wfm" ? 180_000 : state.mode === "nfm" ? 12_500 : state.mode === "usb" || state.mode === "lsb" ? 3_000 : state.bandwidthHz;
  const truePx = (bwHz / Math.max(1, span)) * cssW;
  return Math.max(2, truePx);
}

function updateCursor() {
  const { start, span } = viewBounds();
  const pct = ((state.tunedFreqHz - start) / span) * 100;
  const cursor = document.getElementById("tuner-cursor");
  cursor.style.display = pct < -2 || pct > 102 ? "none" : "block";
  cursor.style.left = pct + "%";
  const cssW = wfWrap.clientWidth || wfCanvas.clientWidth || 1000;
  const bwPx = passbandVisualPx(span, cssW);
  const pb = document.getElementById("tuner-passband");
  pb.style.width = bwPx + "px";
  pb.style.left = -(bwPx / 2) + "px";
  const freqInput = document.getElementById("freq-input");
  if (document.activeElement !== freqInput) {
    freqInput.value = (state.tunedFreqHz / 1e6).toFixed(3);
  }
  renderChannelList();
}

function drawWaterfallRow(bins) {
  const w = wfCanvas.width, h = wfCanvas.height;
  const n = bins.length;

  // Map viewport [start, end] to bin indices inside [0..n]
  const fullStart = state.centerFreqHz - state.sampleRateHz / 2;
  const { start, span } = viewBounds();
  const binStartF = ((start - fullStart) / state.sampleRateHz) * n;
  const binSpanF = (span / state.sampleRateHz) * n;

  // Auto noise floor tracking
  const sample = [];
  for (let i = 4; i < n - 4; i += 8) sample.push(bins[i]);
  sample.sort((a, b) => a - b);
  const p20 = sample[Math.floor(sample.length * 0.2)] || 25;
  state.wfAutoFloor = state.wfAutoFloor == null ? p20 : state.wfAutoFloor * 0.92 + p20 * 0.08;

  const floor = Math.max(0, state.wfAutoFloor - 2 - state.wfGainOffset);
  const dynSpan = 62;

  const rowH = 2;
  state.wfRowTs.unshift(Date.now());
  const maxRows = Math.ceil(h / rowH) + 24;
  if (state.wfRowTs.length > maxRows) state.wfRowTs.length = maxRows;
  wfCtx.drawImage(wfCanvas, 0, 0, w, h - rowH, 0, rowH, w, h - rowH);
  const rowImg = wfCtx.createImageData(w, rowH);
  const d = rowImg.data;
  for (let x = 0; x < w; x++) {
    const bIdx = Math.min(n - 1, Math.max(0, Math.floor(binStartF + (x / w) * binSpanF)));
    const norm = Math.max(0, Math.min(255, Math.round(((bins[bIdx] - floor) / dynSpan) * 255)));
    const r = activeLut[norm * 3], g = activeLut[norm * 3 + 1], b = activeLut[norm * 3 + 2];
    for (let y = 0; y < rowH; y++) {
      const off = (y * w + x) * 4;
      d[off] = r; d[off + 1] = g; d[off + 2] = b; d[off + 3] = 255;
    }
  }
  wfCtx.putImageData(rowImg, 0, 0);

  // Live spectrum trace (warm gold)
  const sw = specCanvas.width, sh = specCanvas.height;
  specCtx.clearRect(0, 0, sw, sh);
  specCtx.strokeStyle = "rgba(255,255,255,0.045)";
  specCtx.lineWidth = 1;
  for (let g = 1; g <= 2; g++) {
    const gy = Math.round((sh * g) / 3);
    specCtx.beginPath(); specCtx.moveTo(0, gy); specCtx.lineTo(sw, gy); specCtx.stroke();
  }
  specCtx.beginPath();
  for (let x = 0; x < sw; x++) {
    const bIdx = Math.min(n - 1, Math.max(0, Math.floor(binStartF + (x / sw) * binSpanF)));
    const norm = Math.max(0, Math.min(1, (bins[bIdx] - floor) / dynSpan));
    const y = sh - norm * (sh - 8) - 3;
    if (x === 0) specCtx.moveTo(x, y); else specCtx.lineTo(x, y);
  }
  specCtx.strokeStyle = "#f59e0b";
  specCtx.lineWidth = 1.3;
  specCtx.stroke();
  specCtx.lineTo(sw, sh); specCtx.lineTo(0, sh); specCtx.closePath();
  const grad = specCtx.createLinearGradient(0, 0, 0, sh);
  grad.addColorStop(0, "rgba(245, 158, 11, 0.22)");
  grad.addColorStop(1, "rgba(245, 158, 11, 0.0)");
  specCtx.fillStyle = grad;
  specCtx.fill();

  // Draw matching IF passband highlight on spectrum canvas so BW changes are immediately visible
  const curFrac = (state.tunedFreqHz - start) / Math.max(1, span);
  if (curFrac >= -0.05 && curFrac <= 1.05) {
    const cx = curFrac * sw;
    const cssW = wfWrap.clientWidth || sw;
    const scale = sw / Math.max(1, cssW);
    const pbW = passbandVisualPx(span, cssW) * scale;
    specCtx.fillStyle = "rgba(245, 158, 11, 0.18)";
    specCtx.fillRect(cx - pbW / 2, 0, pbW, sh);
    specCtx.strokeStyle = "rgba(245, 158, 11, 0.65)";
    specCtx.lineWidth = 1;
    specCtx.beginPath();
    specCtx.moveTo(cx - pbW / 2, 0); specCtx.lineTo(cx - pbW / 2, sh);
    specCtx.moveTo(cx + pbW / 2, 0); specCtx.lineTo(cx + pbW / 2, sh);
    specCtx.stroke();
  }
}

// ===== WebAudio + Client-Side RF Noise Reduction (runs on user device, never alters WAV) =====
function ensureAudioGraph() {
  if (!state.audioCtx) {
    state.audioCtx = new (window.AudioContext || window.webkitAudioContext)();
  }
  if (!state.nrChain) {
    const ctx = state.audioCtx;
    const input = ctx.createGain();
    // Clean analog-style voice RF NR: 320-2400 Hz bandpass + -11 dB high-shelf de-hiss + gentle dynamics compressor
    const hpf = ctx.createBiquadFilter();
    hpf.type = "highpass"; hpf.frequency.value = 320; hpf.Q.value = 0.7;
    const lpf = ctx.createBiquadFilter();
    lpf.type = "lowpass"; lpf.frequency.value = 2400; lpf.Q.value = 0.7;
    const hiss = ctx.createBiquadFilter();
    hiss.type = "highshelf"; hiss.frequency.value = 1800; hiss.gain.value = -11;
    const comp = ctx.createDynamicsCompressor();
    comp.threshold.value = -24; comp.knee.value = 18; comp.ratio.value = 4;
    comp.attack.value = 0.005; comp.release.value = 0.12;
    const wetGain = ctx.createGain();
    const dryGain = ctx.createGain();
    const out = ctx.createGain();

    input.connect(dryGain); dryGain.connect(out);
    input.connect(hpf); hpf.connect(lpf); lpf.connect(hiss); hiss.connect(comp); comp.connect(wetGain); wetGain.connect(out);
    out.connect(ctx.destination);
    state.nrChain = { input, dryGain, wetGain };
    applyNrState();
  }
  if (!state.recSourceWired) {
    const recAudio = document.getElementById("rec-audio");
    if (recAudio) {
      const src = state.audioCtx.createMediaElementSource(recAudio);
      src.connect(state.nrChain.input);
      state.recSourceWired = true;
    }
  }
  return state.audioCtx;
}

function applyNrState() {
  const btn = document.getElementById("btn-nr");
  if (btn) {
    btn.classList.toggle("active", state.nrEnabled);
    btn.textContent = state.nrEnabled ? "NR ON" : "NR";
  }
  if (state.nrChain) {
    state.nrChain.dryGain.gain.value = state.nrEnabled ? 0.0 : 1.0;
    state.nrChain.wetGain.gain.value = state.nrEnabled ? 1.15 : 0.0;
  }
}

// Pure-JS 256-pt Overlap-Add Wiener Spectral Denoiser (removes broadband static INSIDE 300-2800 Hz
// voice band, including noisy mid-transmission gaps, with zero musical-noise artifacts & zero WAV impact!)
const spectralDenoiser = (() => {
  const N = 256, HOP = 128, HALF = N / 2 + 1;
  const win = new Float32Array(N);
  for (let i = 0; i < N; i++) win[i] = Math.sin((Math.PI * i) / N); // sqrt-Hann for exact COLA
  const inRing = new Float32Array(N);
  const outRing = new Float32Array(N);
  const re = new Float32Array(N);
  const im = new Float32Array(N);
  const noisePsd = new Float32Array(HALF);
  const gainPrev = new Float32Array(HALF).fill(1.0);
  let initialized = false;
  let fill = 0;

  // Bit-reversal table & twiddles for fast radix-2 FFT
  const bitRev = new Uint16Array(N);
  for (let i = 0; i < N; i++) {
    let x = i, r = 0;
    for (let b = 0; b < 8; b++) { r = (r << 1) | (x & 1); x >>= 1; }
    bitRev[i] = r;
  }
  const cosT = new Float32Array(N / 2);
  const sinT = new Float32Array(N / 2);
  for (let i = 0; i < N / 2; i++) {
    const a = (-2 * Math.PI * i) / N;
    cosT[i] = Math.cos(a); sinT[i] = Math.sin(a);
  }
  function fft(r, imArr, inv) {
    for (let i = 0; i < N; i++) {
      const j = bitRev[i];
      if (j > i) {
        let t = r[i]; r[i] = r[j]; r[j] = t;
        t = imArr[i]; imArr[i] = imArr[j]; imArr[j] = t;
      }
    }
    const sign = inv ? -1 : 1;
    for (let size = 2; size <= N; size <<= 1) {
      const half = size >> 1, step = N / size;
      for (let i = 0; i < N; i += size) {
        for (let k = 0; k < half; k++) {
          const wr = cosT[k * step], wi = sign * sinT[k * step];
          const idx1 = i + k, idx2 = idx1 + half;
          const tr = wr * r[idx2] - wi * imArr[idx2];
          const ti = wr * imArr[idx2] + wi * r[idx2];
          r[idx2] = r[idx1] - tr; imArr[idx2] = imArr[idx1] - ti;
          r[idx1] += tr; imArr[idx1] += ti;
        }
      }
    }
    if (inv) {
      const invN = 1 / N;
      for (let i = 0; i < N; i++) { r[i] *= invN; imArr[i] *= invN; }
    }
  }

  return {
    reset() {
      inRing.fill(0); outRing.fill(0); noisePsd.fill(0); gainPrev.fill(1.0);
      initialized = false; fill = 0;
    },
    process(floats, sampleRate) {
      const out = new Float32Array(floats.length);
      const binHz = sampleRate / N;
      const minBin = Math.max(1, Math.floor(260 / binHz));
      const maxBin = Math.min(HALF - 1, Math.ceil(2850 / binHz));

      let pos = 0;
      while (pos < floats.length) {
        const take = Math.min(HOP - fill, floats.length - pos);
        inRing.set(floats.subarray(pos, pos + take), HOP + fill);
        out.set(outRing.subarray(fill, fill + take), pos);
        fill += take;
        pos += take;

        if (fill === HOP) {
          for (let i = 0; i < N; i++) { re[i] = inRing[i] * win[i]; im[i] = 0; }
          fft(re, im, false);

          // Estimate frame speech vs noise activity
          let voiceE = 0, hissE = 0;
          for (let k = minBin; k <= maxBin; k++) voiceE += re[k] * re[k] + im[k] * im[k];
          for (let k = maxBin + 1; k < HALF; k++) hissE += re[k] * re[k] + im[k] * im[k];
          const isNoiseFrame = voiceE < hissE * 2.4 + 1e-6;

          for (let k = 0; k < HALF; k++) {
            const p = re[k] * re[k] + im[k] * im[k];
            if (!initialized) {
              noisePsd[k] = p * 0.6;
            } else if (p < noisePsd[k]) {
              noisePsd[k] = 0.85 * noisePsd[k] + 0.15 * p;
            } else if (isNoiseFrame) {
              noisePsd[k] = 0.94 * noisePsd[k] + 0.06 * p;
            } else {
              noisePsd[k] = 0.997 * noisePsd[k] + 0.003 * p;
            }

            let g = 0.0;
            if (k >= minBin && k <= maxBin) {
              // Over-subtracted Wiener gain (beta=1.8, floor=0.07 ≈ -23 dB noise suppression)
              const snrClean = Math.max(0, p - 1.8 * noisePsd[k]);
              const rawG = Math.max(0.07, snrClean / (p + 1e-9));
              // Smooth gain over time (fast attack, gentle release) to eliminate musical noise
              g = rawG > gainPrev[k]
                ? 0.55 * gainPrev[k] + 0.45 * rawG
                : 0.78 * gainPrev[k] + 0.22 * rawG;
            }
            gainPrev[k] = g;
            re[k] *= g; im[k] *= g;
            if (k > 0 && k < N / 2) {
              re[N - k] *= g; im[N - k] *= g;
            }
          }
          initialized = true;

          fft(re, im, true);
          // Overlap-add into output ring
          outRing.copyWithin(0, HOP, N);
          outRing.fill(0, HOP, N);
          for (let i = 0; i < N; i++) outRing[i] += re[i] * win[i];

          inRing.copyWithin(0, HOP, N);
          fill = 0;
        }
      }
      return out;
    },
  };
})();

function schedulePcmFloats(ctx, sampleRate, floats) {
  const processed = state.nrEnabled ? spectralDenoiser.process(floats, sampleRate) : floats;
  const buf = ctx.createBuffer(1, processed.length, sampleRate);
  buf.getChannelData(0).set(processed);
  const src = ctx.createBufferSource();
  src.buffer = buf;
  src.connect(state.nrChain.input);
  const now = ctx.currentTime;
  if (state.nextPlayTime < now + 0.005 || state.nextPlayTime > now + 0.85) {
    state.nextPlayTime = now + 0.12;
  }
  src.start(state.nextPlayTime);
  state.nextPlayTime += buf.duration;
}

function applyCosineFade(floats, fadeOut, sampleRate) {
  // Silky broadcast-style fade: 35 ms fade-in, 40 ms full-chunk fade-out (never chops last syllable!)
  const secs = fadeOut ? 0.040 : 0.035;
  const n = Math.min(floats.length, Math.round(sampleRate * secs));
  if (fadeOut) {
    const start = floats.length - n;
    for (let i = 0; i < n; i++) {
      floats[start + i] *= 0.5 * (1 + Math.cos((Math.PI * i) / n));
    }
  } else {
    for (let i = 0; i < n; i++) {
      floats[i] *= 0.5 * (1 - Math.cos((Math.PI * i) / n));
    }
  }
}

function playPcmChunk(sampleRate, int16Array) {
  let rms = 0;
  let hpE = 0, lpE = 0, lp = 0, prev = 0;
  const floats = new Float32Array(int16Array.length);
  for (let i = 0; i < int16Array.length; i++) {
    const v = int16Array[i] / 32768.0;
    floats[i] = v;
    rms += v * v;
    const d = v - prev;
    hpE += d * d;
    prev = v;
    lp = 0.65 * lp + 0.35 * v;
    lpE += lp * lp;
  }
  const len = Math.max(1, floats.length);
  rms = Math.sqrt(rms / len);
  document.getElementById("vu-bar").style.width = Math.min(100, rms * 280) + "%";

  if (!state.audioEnabled || state.livePausedByReplay) {
    state.pcmLookahead.length = 0;
    state.tailWasMuted = true;
    return;
  }
  const ctx = ensureAudioGraph();
  if (ctx.state === "suspended") ctx.resume();

  if (!state.tailCutEnabled) {
    if (state.pcmLookahead.length) state.pcmLookahead.length = 0;
    schedulePcmFloats(ctx, sampleRate, floats);
    return;
  }

  // Pure-frontend 6-chunk (~245 ms) lookahead squelch-tail cutter:
  // When PTT unkeys and squelch closes (or >=2 consecutive broadband hiss chunks appear),
  // retroactively mute the unplayed static tail in the lookahead buffer with a smooth 16 ms fade-out!
  const isSilent = rms < 0.004;
  const vhRatio = lpE / Math.max(hpE, 1e-9);
  const isHiss = !isSilent && vhRatio < 2.25;
  const q = state.pcmLookahead;
  q.push({ sr: sampleRate, floats, isSilent, isHiss, muted: isSilent, fadeOut: false });

  if (isSilent) {
    // Squelch just closed -> keep 1 smooth fade-out chunk after voice, mute only the static tail behind it
    let lastVoiceIdx = -1;
    for (let i = q.length - 2; i >= 0; i--) {
      if (q[i].isSilent) break;
      if (q[i].isHiss || i >= q.length - 3) {
        q[i].muted = true;
      } else {
        lastVoiceIdx = i;
        break;
      }
    }
    if (lastVoiceIdx >= 0 && lastVoiceIdx + 1 < q.length - 1) {
      // Fade out gently on the chunk right AFTER the last voice chunk so speech endings stay intact
      q[lastVoiceIdx + 1].muted = false;
      q[lastVoiceIdx + 1].fadeOut = true;
    } else if (lastVoiceIdx >= 0) {
      q[lastVoiceIdx].fadeOut = true;
    }
  } else if (isHiss && q.length >= 3 && q[q.length - 2].isHiss && q[q.length - 3].isHiss) {
    // Wait for 3 consecutive hiss chunks (~123 ms) before muting, with a smooth fade-out on the 1st hiss chunk
    q[q.length - 1].muted = true;
    q[q.length - 2].muted = true;
    if (!q[q.length - 3].muted) {
      q[q.length - 3].fadeOut = true;
    }
  }

  const LOOKAHEAD_CHUNKS = 6; // ~245 ms lookahead
  while (q.length > LOOKAHEAD_CHUNKS) {
    const item = q.shift();
    if (item.muted) {
      item.floats.fill(0);
      state.tailWasMuted = true;
    } else {
      if (state.tailWasMuted) {
        applyCosineFade(item.floats, false, item.sr);
        state.tailWasMuted = false;
      }
      if (item.fadeOut) {
        applyCosineFade(item.floats, true, item.sr);
        state.tailWasMuted = true;
      }
    }
    schedulePcmFloats(ctx, item.sr, item.floats);
  }
}

document.getElementById("btn-tail-cut")?.addEventListener("click", (e) => {
  state.tailCutEnabled = !state.tailCutEnabled;
  localStorage.setItem("oaw_tail_cut", state.tailCutEnabled ? "1" : "0");
  e.currentTarget.classList.toggle("active", state.tailCutEnabled);
});
(() => {
  const b = document.getElementById("btn-tail-cut");
  if (b) b.classList.toggle("active", state.tailCutEnabled);
})();

// ===== Tuning & Device Selection =====
function isCompanionDevice(dev) {
  return !!(
    dev &&
    dev.diversity_parent_id &&
    state.devices.some((p) => p.id === dev.diversity_parent_id && p.id !== dev.id)
  );
}

function resolvePrimaryDevice(id) {
  let dev = state.devices.find((d) => d.id === id);
  if (dev && isCompanionDevice(dev)) {
    dev = state.devices.find((p) => p.id === dev.diversity_parent_id) || dev;
  }
  return dev || null;
}

function getRunningCompanions(primaryId) {
  if (!primaryId) return [];
  return state.devices.filter(
    (d) => d.running && d.id !== primaryId && d.diversity_parent_id === primaryId
  );
}

function getActiveWaterfallDevice() {
  const primary = state.devices.find((d) => d.id === state.activeDeviceId);
  if (!primary) return null;
  if (state.wfSource && state.wfSource !== "merged") {
    if (state.wfSource === primary.id) return primary;
    const comp = getRunningCompanions(primary.id).find((c) => c.id === state.wfSource);
    if (comp) return comp;
  }
  return primary;
}

function dedupDiscovered(list) {
  const sorted = [...list].sort((a, b) => (Number(b.active) - Number(a.active)) || ((b.snr_db || 0) - (a.snr_db || 0)));
  const out = [];
  for (const d of sorted) {
    if (!out.some((x) => Math.abs(x.freq_hz - d.freq_hz) <= 12_500)) {
      out.push(d);
    }
  }
  return out.sort((a, b) => a.freq_hz - b.freq_hz);
}

function discoveredVisibleOnReceiver(disc) {
  if (!disc || !state.activeDeviceId) return false;
  if (disc.device_id === state.activeDeviceId) return true;
  return getRunningCompanions(state.activeDeviceId).some((c) => c.id === disc.device_id);
}

function discoveredVisibleOnWaterfall(disc) {
  if (!disc || !state.activeDeviceId) return false;
  if (state.wfSource && state.wfSource !== "merged") {
    return disc.device_id === state.wfSource;
  }
  return discoveredVisibleOnReceiver(disc);
}

function syncWaterfallSourceUi() {
  const seg = document.getElementById("wf-source-seg");
  const sep = document.getElementById("wf-source-sep");
  if (!seg) return;
  const prevSource = state.wfSource;
  const primary = state.devices.find((d) => d.id === state.activeDeviceId);
  const comps = primary ? getRunningCompanions(primary.id) : [];
  if (!primary || comps.length === 0) {
    state.wfSource = "merged";
    seg.classList.add("hidden");
    sep?.classList.add("hidden");
    seg.innerHTML = "";
    delete seg.dataset.sig;
    if (prevSource !== state.wfSource && state.wsRadio && state.wsRadio.readyState === WebSocket.OPEN) {
      state.wsRadio.send(JSON.stringify({ type: "set_waterfall", wf_source: state.wfSource }));
    }
    return;
  }
  const validValues = new Set(["merged", primary.id, ...comps.map((c) => c.id)]);
  if (!validValues.has(state.wfSource)) {
    state.wfSource = "merged";
    if (prevSource !== state.wfSource && state.wsRadio && state.wsRadio.readyState === WebSocket.OPEN) {
      state.wsRadio.send(JSON.stringify({ type: "set_waterfall", wf_source: state.wfSource }));
    }
  }
  const opts = [
    {
      value: "merged",
      label: window.t("wf_src_merged"),
      tip: `${window.t("wf_src_merged")} · ${(primary.center_freq_hz / 1e6).toFixed(1)} MHz / ${(primary.sample_rate_hz / 1e6).toFixed(1)} MSPS`,
    },
    {
      value: primary.id,
      label: `${primary.name} · ${(primary.sample_rate_hz / 1e6).toFixed(0)}M`,
      tip: `${primary.name} · ${(primary.center_freq_hz / 1e6).toFixed(1)} MHz / ${(primary.sample_rate_hz / 1e6).toFixed(1)} MSPS`,
    },
    ...comps.map((c) => ({
      value: c.id,
      label: `${c.name} · ${(c.sample_rate_hz / 1e6).toFixed(0)}M`,
      tip: `${c.name} · ${(c.center_freq_hz / 1e6).toFixed(1)} MHz / ${(c.sample_rate_hz / 1e6).toFixed(1)} MSPS`,
    })),
  ];
  const sig = opts.map((o) => `${o.value}:${o.label}`).join("|");
  if (seg.dataset.sig !== sig) {
    seg.dataset.sig = sig;
    seg.innerHTML = "";
    for (const o of opts) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "hud-btn" + (o.value === state.wfSource ? " active" : "");
      btn.dataset.wfSrc = o.value;
      btn.textContent = o.label;
      btn.title = o.tip;
      btn.onclick = () => setWaterfallSource(o.value);
      seg.appendChild(btn);
    }
  } else {
    seg.querySelectorAll(".hud-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.wfSrc === state.wfSource);
    });
  }
  seg.title = window.t("wf_src_title");
  seg.classList.remove("hidden");
  sep?.classList.remove("hidden");
}

function updateTelemetryPill() {
  const primary = state.devices.find((d) => d.id === state.activeDeviceId);
  if (!primary) return;
  const wfDev = getActiveWaterfallDevice() || primary;
  const comps = getRunningCompanions(primary.id);
  const shownMs = (state.wfSource === "merged" && comps.length > 0)
    ? Math.max(primary.dsp_frame_ms, ...comps.map((c) => c.dsp_frame_ms))
    : wfDev.dsp_frame_ms;
  document.getElementById("stat-backend").textContent = wfDev.dsp_backend.startsWith("Vulkan") ? "Vulkan" : "CPU";
  document.getElementById("stat-ms").textContent = `${shownMs.toFixed(1)}ms`;
  document.getElementById("ts-slider").max = Math.max(5, Math.floor(wfDev.buffer_seconds_available));
}

function setWaterfallSource(src) {
  const primary = state.devices.find((d) => d.id === state.activeDeviceId);
  if (!primary) return;
  const comps = getRunningCompanions(primary.id);
  const valid = src === "merged" || src === primary.id || comps.some((c) => c.id === src);
  state.wfSource = valid ? src : "merged";
  localStorage.setItem("oaw_wf_src", state.wfSource);
  const wfDev = getActiveWaterfallDevice() || primary;
  state.centerFreqHz = wfDev.center_freq_hz;
  state.sampleRateHz = wfDev.sample_rate_hz;
  state.wfAutoFloor = null;
  state.wfRowTs = [];
  if (wfCtx && wfCanvas) {
    wfCtx.fillStyle = "#05070b";
    wfCtx.fillRect(0, 0, wfCanvas.width, wfCanvas.height);
  }
  clampViewCenter();
  syncWaterfallSourceUi();
  syncAudioSourceUi();
  updateTelemetryPill();
  drawRuler();
  updateCursor();
  if (state.wsRadio && state.wsRadio.readyState === WebSocket.OPEN) {
    state.wsRadio.send(JSON.stringify({ type: "set_waterfall", wf_source: state.wfSource }));
  }
}

function syncAudioSourceUi() {
  const row = document.getElementById("audio-div-row");
  const seg = document.getElementById("audio-div-seg");
  if (!row || !seg) return;
  const prev = state.audioSource;
  const primary = state.devices.find((d) => d.id === state.activeDeviceId);
  const comps = primary ? getRunningCompanions(primary.id) : [];
  if (!primary || comps.length === 0) {
    state.audioSource = "auto";
    row.classList.add("hidden");
    seg.innerHTML = "";
    delete seg.dataset.sig;
    if (prev !== state.audioSource && state.wsRadio && state.wsRadio.readyState === WebSocket.OPEN) {
      state.wsRadio.send(JSON.stringify({ type: "set_audio_source", audio_source: state.audioSource }));
    }
    return;
  }
  const validValues = new Set(["auto", primary.id, ...comps.map((c) => c.id)]);
  if (!validValues.has(state.audioSource)) {
    state.audioSource = "auto";
    if (prev !== state.audioSource && state.wsRadio && state.wsRadio.readyState === WebSocket.OPEN) {
      state.wsRadio.send(JSON.stringify({ type: "set_audio_source", audio_source: state.audioSource }));
    }
  }
  const shortLabel = (name) => {
    const s = String(name || "").split("·")[0].trim();
    return s.length > 14 ? s.slice(0, 14) : s;
  };
  const opts = [
    { value: "auto", label: window.t("audio_div_auto"), tip: window.t("audio_div_auto") },
    { value: primary.id, label: shortLabel(primary.name), tip: primary.name },
    ...comps.map((c) => ({ value: c.id, label: shortLabel(c.name), tip: c.name })),
  ];
  const sig = opts.map((o) => `${o.value}:${o.label}`).join("|");
  if (seg.dataset.sig !== sig) {
    seg.dataset.sig = sig;
    seg.innerHTML = "";
    for (const o of opts) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "hud-btn" + (o.value === state.audioSource ? " active" : "");
      btn.dataset.audSrc = o.value;
      btn.textContent = o.label;
      btn.title = o.tip;
      btn.onclick = () => setAudioSource(o.value);
      seg.appendChild(btn);
    }
  } else {
    seg.querySelectorAll(".hud-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.audSrc === state.audioSource);
    });
  }
  row.classList.remove("hidden");
}

function setAudioSource(src) {
  const primary = state.devices.find((d) => d.id === state.activeDeviceId);
  if (!primary) return;
  const comps = getRunningCompanions(primary.id);
  const valid = src === "auto" || src === primary.id || comps.some((c) => c.id === src);
  state.audioSource = valid ? src : "auto";
  localStorage.setItem("oaw_audio_src", state.audioSource);
  state.pcmLookahead.length = 0;
  state.tailWasMuted = true;
  spectralDenoiser.reset();
  syncAudioSourceUi();
  if (state.wsRadio && state.wsRadio.readyState === WebSocket.OPEN) {
    state.wsRadio.send(JSON.stringify({ type: "set_audio_source", audio_source: state.audioSource }));
  }
}

function sendTune() {
  if (!state.wsRadio || state.wsRadio.readyState !== WebSocket.OPEN) return;
  state.wsRadio.send(JSON.stringify({
    type: "tune",
    device_id: state.activeDeviceId,
    freq_hz: Math.round(state.tunedFreqHz),
    mode: state.mode,
    bandwidth_hz: state.mode === "am" ? state.bandwidthHz : state.mode === "wfm" ? 180000 : state.mode === "usb" || state.mode === "lsb" ? 3000 : 12500,
    squelch_db: state.squelchDb,
    time_offset_secs: state.timeOffsetSecs,
    wf_source: state.wfSource,
    audio_source: state.audioSource,
  }));
}

function tuneTo(deviceId, freqHz, mode) {
  const resolved = deviceId ? resolvePrimaryDevice(deviceId) : null;
  if (resolved && resolved.id !== state.activeDeviceId) selectDevice(resolved.id);
  state.tunedFreqHz = freqHz;
  state.pcmLookahead.length = 0;
  state.tailWasMuted = true;
  spectralDenoiser.reset();
  if (mode) {
    state.mode = mode;
    document.querySelectorAll("#mode-pills .mode-btn").forEach((b) => {
      b.classList.toggle("active", b.dataset.mode === mode);
    });
  }
  // If zoomed in and tuned frequency is outside view, gently center viewport
  const oldB = viewBounds();
  if (state.viewZoom > 1 && (freqHz < oldB.start || freqHz > oldB.end)) {
    state.viewCenterHz = freqHz;
    rescaleWaterfallHistory(oldB, viewBounds());
    drawRuler();
  }
  updateCursor();
  sendTune();
}

function selectDevice(id) {
  const dev = resolvePrimaryDevice(id);
  if (!dev) return;
  const prevDevId = state.activeDeviceId;
  state.activeDeviceId = dev.id;
  if (prevDevId && prevDevId !== dev.id) {
    state.wfSource = "merged";
    state.audioSource = "auto";
  }
  syncWaterfallSourceUi();
  syncAudioSourceUi();
  const wfDev = getActiveWaterfallDevice() || dev;
  state.centerFreqHz = wfDev.center_freq_hz;
  state.sampleRateHz = wfDev.sample_rate_hz;
  state.viewZoom = 1;
  state.viewCenterHz = wfDev.center_freq_hz;
  state.wfAutoFloor = null;
  state.wfRowTs = [];
  if (wfCtx && wfCanvas) {
    wfCtx.fillStyle = "#05070b";
    wfCtx.fillRect(0, 0, wfCanvas.width, wfCanvas.height);
  }
  if (state.tunedFreqHz < dev.center_freq_hz - dev.sample_rate_hz / 2 ||
      state.tunedFreqHz > dev.center_freq_hz + dev.sample_rate_hz / 2) {
    state.tunedFreqHz = dev.center_freq_hz;
  }
  renderDeviceSwitcher();
  setZoom(1, wfDev.center_freq_hz);
  sendTune();
}

function deviceCoversChannel(dev, ch) {
  if (!dev) return false;
  const bw = ch.bandwidth_hz || (ch.mode === "wfm" ? 180000 : ch.mode === "nfm" ? 12500 : ch.mode === "vdl2" ? 25000 : (ch.mode === "usb" || ch.mode === "lsb") ? 3000 : 10000);
  const halfSr = (dev.sample_rate_hz || 0) * 0.5;
  const halfCh = bw * 0.5;
  return halfSr > halfCh && Math.abs(ch.freq_hz - dev.center_freq_hz) <= (halfSr - halfCh);
}

function channelVisibleOnDevice(ch, devId) {
  if (!ch || !devId) return false;
  if (ch.device_id === devId) return true;
  const dev = state.devices.find((d) => d.id === devId);
  return !!(dev && dev.diversity_parent_id === ch.device_id && deviceCoversChannel(dev, ch));
}

function getChannelDiversityPeers(ch) {
  if (!ch) return [];
  const primary = state.devices.find((d) => d.id === ch.device_id && d.running);
  if (!primary || primary.diversity_parent_id) return [];
  const comps = state.devices.filter(
    (d) => d.running && d.id !== primary.id && d.diversity_parent_id === primary.id && deviceCoversChannel(d, ch)
  );
  return comps.length > 0 ? [primary, ...comps] : [];
}

function renderDeviceSwitcher() {
  const el = document.getElementById("device-switcher");
  el.innerHTML = "";
  const topDevices = state.devices.filter((d) => !isCompanionDevice(d));
  for (const d of topDevices) {
    const comps = getRunningCompanions(d.id);
    const btn = document.createElement("button");
    btn.className = "dev-tab" + (d.id === state.activeDeviceId ? " active" : "");
    if (topDevices.length === 1) {
      btn.style.cursor = "default";
    } else {
      btn.onclick = () => selectDevice(d.id);
    }
    const divTitle = comps.length > 0
      ? [d, ...comps].map((x) => `${x.name} (${(x.sample_rate_hz / 1e6).toFixed(1)} MSPS)`).join(" + ")
      : "";
    const divBadge = comps.length > 0
      ? `<span class="ch-div-badge" title="${escapeHtml(divTitle)}">⇄${1 + comps.length}×</span>`
      : "";
    btn.innerHTML = `<span class="dev-dot"></span><span>${escapeHtml(d.name)}</span>${divBadge}<span class="mono-dim">${(d.sample_rate_hz / 1e6).toFixed(1)}M</span>`;
    el.appendChild(btn);
  }
  syncWaterfallSourceUi();
  syncAudioSourceUi();
  updateTelemetryPill();
}

function renderChannelList() {
  const list = document.getElementById("channel-list");
  const prevTop = list.scrollTop;
  list.innerHTML = "";
  const visibleDisc = dedupDiscovered(state.discovered.filter((d) => discoveredVisibleOnReceiver(d)));
  document.getElementById("cnt-auto").textContent = visibleDisc.length;

  const items = [];
  if (state.rackFilter !== "auto") {
    for (const c of state.channels) {
      if (!channelVisibleOnDevice(c, state.activeDeviceId)) continue;
      const divPeers = getChannelDiversityPeers(c);
      items.push({
        name: c.name,
        freq_hz: c.freq_hz,
        mode: c.mode,
        device_id: state.activeDeviceId,
        kind: c.mode === "acars" || c.mode === "vdl2" ? "digital" : "pinned",
        divPeers,
      });
    }
  }
  if (state.rackFilter !== "pinned") {
    for (const d of visibleDisc) {
      items.push({
        name: `AUTO ${(d.freq_hz / 1e6).toFixed(3)}`,
        freq_hz: d.freq_hz,
        mode: "am",
        device_id: state.activeDeviceId,
        kind: "auto",
        active: d.active,
        divPeers: [],
      });
    }
  }

  if (state.rackSort === "freq") {
    items.sort((a, b) => a.freq_hz - b.freq_hz || a.name.localeCompare(b.name));
  } else if (state.rackSort === "name") {
    items.sort((a, b) => a.name.localeCompare(b.name) || a.freq_hz - b.freq_hz);
  }

  for (const it of items) {
    const row = document.createElement("div");
    const isTuned = Math.abs(it.freq_hz - state.tunedFreqHz) <= 5000;
    row.className = "ch-row" + (isTuned ? " tuned" : "");
    row.onclick = () => tuneTo(it.device_id, it.freq_hz, it.kind === "digital" ? "am" : it.mode);
    const divHtml = it.divPeers && it.divPeers.length >= 2
      ? `<span class="ch-div-badge" title="${escapeHtml("Voting Diversity: " + it.divPeers.map((p) => p.name).join(" + "))}">⇄${it.divPeers.length}×</span>`
      : "";
    row.innerHTML = `
      <div class="ch-row-left">
        <span class="ch-dot ${it.kind}"></span>
        <span class="ch-name">${escapeHtml(it.name)}</span>
      </div>
      <div class="ch-row-right">
        ${divHtml}<span class="ch-freq">${(it.freq_hz / 1e6).toFixed(3)}</span>
        <span class="ch-mode">${it.mode.toUpperCase()}</span>
      </div>
    `;
    list.appendChild(row);
  }
  if (prevTop > 0) list.scrollTop = prevTop;
  syncRecChannelFilterOptions();
}

function syncRecChannelFilterOptions() {
  const sorted = [...state.channels].sort((a, b) => a.freq_hz - b.freq_hz || a.name.localeCompare(b.name));
  const sig = sorted.map((c) => `${c.id}:${c.freq_hz}:${c.name}`).join("|");
  for (const [id, allLabel, autoLabel] of [
    ["rec-ch-filter", "All Frequencies", "Auto-Discovered Only"],
    ["tr-ch-filter", "All Channels", "Auto-Discovered"],
  ]) {
    const sel = document.getElementById(id);
    if (!sel || sel.dataset.sig === sig) continue;
    const cur = sel.value || "all";
    sel.dataset.sig = sig;
    sel.innerHTML = `<option value="all">${allLabel}</option><option value="auto">${autoLabel}</option>`;
    for (const c of sorted) {
      const o = document.createElement("option");
      o.value = c.id;
      o.textContent = `${(c.freq_hz / 1e6).toFixed(3)} MHz · ${c.name}`;
      sel.appendChild(o);
    }
    sel.value = cur;
    if (sel.value !== cur) {
      sel.value = "all";
      if (id === "rec-ch-filter") reloadRecordingsByFilter();
      else reloadTranscriptsByFilter();
    }
  }
}

// ===== Waterfall Mouse Wheel Zoom + Touch/Pointer Drag-to-Tune + History Replay/Capture =====
const wfWrap = document.getElementById("waterfall-wrap");
const hoverEl = document.getElementById("hover-tooltip");
let isDragging = false;
let wfDownX = 0, wfDownY = 0, wfDownShift = false;

// Magnetic snapping for monitored/recorded frequencies (pinned + active auto-discovered channels)
function snapToMonitoredFreq(rawHz, span, cssW) {
  const snapPx = 12;
  const maxSnapHz = Math.min(120_000, Math.max(1_500, (snapPx / Math.max(1, cssW)) * span));
  let bestHz = null, bestLabel = null, bestDiff = maxSnapHz + 1;
  for (const ch of state.channels) {
    if (!channelVisibleOnDevice(ch, state.activeDeviceId)) continue;
    const diff = Math.abs(ch.freq_hz - rawHz);
    if (diff < bestDiff) {
      bestDiff = diff;
      bestHz = ch.freq_hz;
      bestLabel = ch.name;
    }
  }
  for (const d of state.discovered) {
    if (!d.active || !discoveredVisibleOnWaterfall(d)) continue;
    const diff = Math.abs(d.freq_hz - rawHz);
    if (diff < bestDiff) {
      bestDiff = diff;
      bestHz = d.freq_hz;
      bestLabel = `AUTO ${(d.freq_hz / 1e6).toFixed(3)}`;
    }
  }
  if (bestHz !== null) {
    return { hz: bestHz, snapped: true, label: bestLabel };
  }
  const step = Math.max(1000, state.stepHz || 5000);
  return { hz: Math.round(rawHz / step) * step, snapped: false, label: null };
}

function freqAtX(clientX, clientY = null) {
  const rect = wfWrap.getBoundingClientRect();
  const frac = Math.min(1, Math.max(0, (clientX - rect.left) / rect.width));
  const { start, span } = viewBounds();
  const rawHz = start + frac * span;
  const snap = snapToMonitoredFreq(rawHz, span, rect.width);
  let clickedMs = Date.now();
  let ageSecs = 0;
  let localY = 0;
  if (clientY !== null) {
    localY = Math.min(rect.height, Math.max(0, clientY - rect.top));
    const totalRows = Math.max(1, wfCanvas.height / 2);
    const rowIdx = Math.max(0, Math.floor((localY / Math.max(1, rect.height)) * totalRows));
    if (rowIdx < state.wfRowTs.length) {
      clickedMs = state.wfRowTs[rowIdx];
    } else if (state.wfRowTs.length >= 2) {
      const avgStep = Math.max(20, (state.wfRowTs[0] - state.wfRowTs[state.wfRowTs.length - 1]) / (state.wfRowTs.length - 1));
      clickedMs = state.wfRowTs[0] - rowIdx * avgStep;
    } else {
      clickedMs = Date.now() - rowIdx * 50;
    }
    ageSecs = Math.max(0, (Date.now() - clickedMs) / 1000);
  }
  return {
    hz: snap.hz,
    rawHz,
    snapped: snap.snapped,
    snapLabel: snap.label,
    localX: clientX - rect.left,
    localY,
    width: rect.width,
    height: rect.height,
    clickedMs,
    ageSecs,
  };
}

function stopRecAudio() {
  const audio = document.getElementById("rec-audio");
  state.replaySeq++;
  state.replayPending = false;
  state.livePausedByReplay = false;
  if (audio) {
    audio.onloadedmetadata = null;
    audio.pause();
  }
  syncAudioBtnUi();
}

async function replayWaterfallAt(snappedHz, clickedMs, ageSecs) {
  if (state.wfReplayBusy || !state.activeDeviceId) return;
  const mhzStr = (snappedHz / 1e6).toFixed(3);
  state.wfReplayBusy = true;
  const bar = document.getElementById("mini-player");
  const nowPlaying = document.getElementById("rec-now-playing");
  try {
    const wfDev = getActiveWaterfallDevice() || state.devices.find((d) => d.id === state.activeDeviceId);
    const preferredDevId = wfDev ? wfDev.id : state.activeDeviceId;
    const qs = new URLSearchParams({
      freq_hz: String(snappedHz),
      age_secs: ageSecs.toFixed(2),
      tol_hz: "15000",
      device_id: preferredDevId,
    });
    const res = await fetch(`/api/recordings-at?${qs.toString()}`);
    if (res.status === 401) {
      stopRecAudio();
      bar?.classList.remove("hidden");
      if (nowPlaying) nowPlaying.textContent = "⚠ Login required to replay";
      return;
    }
    const rec = res.ok ? await res.json() : null;
    if (rec && rec.file_name) {
      const url = `/api/recordings/${rec.file_name.split("/").map(encodeURIComponent).join("/")}`;
      window.playRecording(url, `⏪ ${rec.channel_name} · ${(rec.freq_hz / 1e6).toFixed(3)} MHz (-${ageSecs.toFixed(1)}s)`, 0);
      return;
    }
    // No saved recording yet — capture directly from the live wideband IQ ring buffer!
    const capMode = (state.mode === "acars" || state.mode === "vdl2") ? "am" : (state.mode || "am");
    const capBw = capMode === "wfm" ? 180000 : capMode === "nfm" ? 12500 : (capMode === "usb" || capMode === "lsb") ? 3000 : (state.bandwidthHz || 10000);
    const fakeCh = { freq_hz: snappedHz, mode: capMode, bandwidth_hz: capBw };
    const capDev = (wfDev && deviceCoversChannel(wfDev, fakeCh))
      ? wfDev
      : [
          state.devices.find((d) => d.id === state.activeDeviceId),
          ...getRunningCompanions(state.activeDeviceId),
        ].find((d) => d && deviceCoversChannel(d, fakeCh)) || wfDev;
    const maxBuf = Number(capDev?.buffer_seconds_available || 12);
    if (ageSecs <= maxBuf + 1.0) {
      stopRecAudio();
      bar?.classList.remove("hidden");
      if (nowPlaying) nowPlaying.textContent = `⏺ Capturing ${mhzStr} MHz (-${ageSecs.toFixed(1)}s)...`;
      const capRes = await fetch("/api/recordings-capture", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          device_id: capDev ? capDev.id : state.activeDeviceId,
          freq_hz: snappedHz,
          mode: capMode,
          age_secs: Math.min(Math.max(1.2, maxBuf - 0.7), Math.max(1.2, ageSecs + 2.0)),
          duration_secs: Math.min(10.0, Math.max(3.0, ageSecs + 2.0)),
          bandwidth_hz: capBw,
        }),
      });
      if (capRes.ok) {
        const capRec = await capRes.json();
        const url = `/api/recordings/${capRec.file_name.split("/").map(encodeURIComponent).join("/")}`;
        window.playRecording(url, `⏺ ${capRec.channel_name} · ${(capRec.freq_hz / 1e6).toFixed(3)} MHz (-${ageSecs.toFixed(1)}s)`, 0);
      } else {
        const err = await capRes.json().catch(() => ({}));
        if (nowPlaying) nowPlaying.textContent = `⚠ ${err.error || "Capture unavailable"}`;
      }
    } else {
      stopRecAudio();
      bar?.classList.remove("hidden");
      if (nowPlaying) nowPlaying.textContent = `⚠ No recording at ${mhzStr} MHz (-${ageSecs.toFixed(1)}s)`;
    }
  } catch (_) {
    if (nowPlaying) nowPlaying.textContent = "⚠ Replay request failed";
  } finally {
    state.wfReplayBusy = false;
  }
}

wfWrap.addEventListener("wheel", (e) => {
  e.preventDefault();
  const { hz } = freqAtX(e.clientX, e.clientY);
  const nextZ = e.deltaY < 0 ? state.viewZoom * 1.45 : state.viewZoom / 1.45;
  setZoom(nextZ, hz);
}, { passive: false });

wfWrap.addEventListener("contextmenu", (e) => {
  if (e.target.closest("#wf-hud")) return;
  e.preventDefault();
  const { hz, clickedMs, ageSecs } = freqAtX(e.clientX, e.clientY);
  replayWaterfallAt(hz, clickedMs, ageSecs);
});

const btnWfReplay = document.getElementById("btn-wf-replay");
function syncWfReplayUi() {
  if (btnWfReplay) {
    btnWfReplay.classList.toggle("active", state.wfReplayMode);
    btnWfReplay.textContent = state.wfReplayMode
      ? "⏪ " + window.t("wf_replay_mode")
      : "🎯 " + window.t("wf_tune_mode");
  }
  wfWrap.classList.toggle("replay-mode", state.wfReplayMode);
}
syncWfReplayUi();
if (btnWfReplay) {
  btnWfReplay.onclick = () => {
    state.wfReplayMode = !state.wfReplayMode;
    localStorage.setItem("oaw_wf_replay", state.wfReplayMode ? "1" : "0");
    syncWfReplayUi();
  };
}

wfWrap.addEventListener("pointerdown", (e) => {
  if (e.target.closest("#wf-hud") || e.button !== 0) return;
  isDragging = true;
  wfDownX = e.clientX;
  wfDownY = e.clientY;
  wfDownShift = e.shiftKey || state.wfReplayMode;
  wfWrap.setPointerCapture(e.pointerId);
  if (!wfDownShift) {
    const { hz } = freqAtX(e.clientX, e.clientY);
    tuneTo(state.activeDeviceId, hz, null);
  }
});
wfWrap.addEventListener("pointermove", (e) => {
  if (e.target.closest("#wf-hud")) return;
  const { hz, snapped, snapLabel, localX, width, ageSecs } = freqAtX(e.clientX, e.clientY);
  const freqTxt = snapped ? `🧲 ${snapLabel} · ${(hz / 1e6).toFixed(3)} MHz` : `${(hz / 1e6).toFixed(3)} MHz`;
  if (state.wfReplayMode) {
    hoverEl.textContent = `⏪ ${freqTxt} · -${ageSecs.toFixed(1)}s`;
  } else {
    hoverEl.textContent = ageSecs >= 1.5
      ? `${freqTxt} · -${ageSecs.toFixed(1)}s (R-click: ⏪)`
      : `${freqTxt} · LIVE`;
  }
  hoverEl.style.left = Math.min(width - 250, Math.max(8, localX + 12)) + "px";
  hoverEl.classList.remove("hidden");
  if (isDragging && !wfDownShift) tuneTo(state.activeDeviceId, hz, null);
});
wfWrap.addEventListener("pointerup", (e) => {
  const wasDragging = isDragging;
  isDragging = false;
  if (!wasDragging || e.button !== 0 || e.target.closest("#wf-hud")) return;
  const moved = Math.hypot(e.clientX - wfDownX, e.clientY - wfDownY);
  if (moved < 6 && wfDownShift) {
    const { hz, clickedMs, ageSecs } = freqAtX(e.clientX, e.clientY);
    replayWaterfallAt(hz, clickedMs, ageSecs);
  }
});
wfWrap.addEventListener("pointercancel", () => { isDragging = false; });
wfWrap.addEventListener("pointerleave", () => { if (!isDragging) hoverEl.classList.add("hidden"); });

// HUD controls
document.querySelectorAll(".hud-btn[data-zoom]").forEach((b) => {
  b.onclick = () => setZoom(parseFloat(b.dataset.zoom), state.tunedFreqHz);
});
document.getElementById("btn-center-view").onclick = () => {
  const oldB = viewBounds();
  state.viewCenterHz = state.tunedFreqHz;
  clampViewCenter();
  rescaleWaterfallHistory(oldB, viewBounds());
  drawRuler();
  updateCursor();
};
document.getElementById("wf-gain-slider").value = state.wfGainOffset;
document.getElementById("wf-gain-slider").oninput = (e) => {
  state.wfGainOffset = parseFloat(e.target.value);
  localStorage.setItem("oaw_wfgain", String(state.wfGainOffset));
};
document.getElementById("colormap-select").value = state.colormap;
document.getElementById("colormap-select").onchange = (e) => {
  state.colormap = e.target.value;
  localStorage.setItem("oaw_colormap", state.colormap);
  activeLut = buildColormap(state.colormap);
};

// Tuner controls, Aviation Channel Step (25k / 8.33k / 12.5k / 5k), UTC (Zulu) Clock & Keyboard Shortcuts
const STEP_OPTIONS = [
  { hz: 25000, label: "25k" },
  { hz: 8333, label: "8.33k" },
  { hz: 12500, label: "12.5k" },
  { hz: 5000, label: "5k" },
];

function fmtTime(ts) {
  const d = ts instanceof Date ? ts : new Date(ts);
  if (Number.isNaN(d.getTime())) return "";
  if (state.useUtc) {
    return d.toISOString().slice(11, 19) + "Z";
  }
  return d.toLocaleTimeString([], { hour12: false });
}

function syncStepUi() {
  const opt = STEP_OPTIONS.find((o) => o.hz === state.stepHz) || STEP_OPTIONS[0];
  const down = document.getElementById("btn-step-down");
  const up = document.getElementById("btn-step-up");
  const cyc = document.getElementById("btn-step-cycle");
  if (down) down.textContent = "−" + opt.label;
  if (up) up.textContent = "+" + opt.label;
  if (cyc) cyc.textContent = opt.label;
}

const focusBtn = document.getElementById("btn-focus-feed");
if (focusBtn) {
  let focusOn = localStorage.getItem("oaw_focus_feed") === "1";
  const applyFocus = () => {
    document.querySelector(".app")?.classList.toggle("focus-feed", focusOn);
    focusBtn.classList.toggle("active", focusOn);
    setTimeout(() => {
      if (!focusOn) resizeCanvases();
      if (radarMap) radarMap.invalidateSize();
      if (document.getElementById("tab-timeline")?.classList.contains("active")) renderTimeline();
    }, 60);
  };
  applyFocus();
  focusBtn.onclick = () => {
    focusOn = !focusOn;
    localStorage.setItem("oaw_focus_feed", focusOn ? "1" : "0");
    applyFocus();
  };
}

const codeBtn = document.getElementById("btn-code-mode");
if (codeBtn) {
  const syncCodeMode = () => {
    codeBtn.textContent = state.codeMode === "iata" ? "IATA" : "ICAO";
    codeBtn.classList.toggle("active", state.codeMode === "iata");
  };
  syncCodeMode();
  codeBtn.onclick = () => {
    state.codeMode = state.codeMode === "iata" ? "icao" : "iata";
    localStorage.setItem("oaw_code_mode", state.codeMode);
    syncCodeMode();
    renderFlightBoard(true);
    renderTimeline();
    renderRadarScope();
    // Refresh transcript card flight badges in place
    document.querySelectorAll("#transcript-list .tr-card .flt-badge[data-icao]").forEach((el) => {
      el.textContent = `✈ ${fmtFlightCode(el.dataset.icao)}`;
    });
    if (state.tlSelectedId) {
      const sel = state.transcripts.find((x) => x.id === state.tlSelectedId);
      if (sel) showInspector(sel, false);
    }
  };
}

const tzBtn = document.getElementById("btn-tz");
if (tzBtn) {
  const syncTz = () => {
    tzBtn.textContent = state.useUtc ? "UTC" : "LOCAL";
    tzBtn.classList.toggle("active", state.useUtc);
  };
  syncTz();
  tzBtn.onclick = () => {
    state.useUtc = !state.useUtc;
    localStorage.setItem("oaw_utc", state.useUtc ? "1" : "0");
    syncTz();
    document.querySelectorAll(".ts-cell[data-ts]").forEach((el) => {
      el.textContent = fmtTime(el.dataset.ts);
    });
    if (state.tlSelectedId) {
      const sel = state.transcripts.find((x) => x.id === state.tlSelectedId);
      if (sel) showInspector(sel, false);
    }
    if (editingTr) {
      const metaEl = document.getElementById("edit-tr-meta");
      if (metaEl) {
        metaEl.textContent = `${editingTr.channel_name} · ${(editingTr.freq_hz / 1e6).toFixed(3)} MHz · ${fmtTime(editingTr.timestamp)} · ${(Number(editingTr.duration_secs) || 0).toFixed(1)}s`;
      }
    }
    renderTimeline();
    renderFlightBoard(true);
  };
}

const stepCyc = document.getElementById("btn-step-cycle");
if (stepCyc) {
  stepCyc.onclick = () => {
    const idx = STEP_OPTIONS.findIndex((o) => o.hz === state.stepHz);
    const next = STEP_OPTIONS[(idx + 1) % STEP_OPTIONS.length];
    state.stepHz = next.hz;
    localStorage.setItem("oaw_step_hz", String(state.stepHz));
    syncStepUi();
  };
}
syncStepUi();

const BW_OPTIONS = [6000, 8000, 10000, 12000, 15000];
const bwCyc = document.getElementById("btn-bw-cycle");
function syncBwUi() {
  if (bwCyc) bwCyc.textContent = `BW ${(state.bandwidthHz / 1000).toFixed(0)}k`;
}
if (bwCyc) {
  bwCyc.onclick = () => {
    const idx = BW_OPTIONS.indexOf(state.bandwidthHz);
    state.bandwidthHz = BW_OPTIONS[(idx + 1) % BW_OPTIONS.length];
    localStorage.setItem("oaw_bw_hz", String(state.bandwidthHz));
    syncBwUi();
    updateCursor();
    sendTune();
  };
}
syncBwUi();

document.getElementById("btn-step-down").onclick = () => tuneTo(state.activeDeviceId, state.tunedFreqHz - state.stepHz, null);
document.getElementById("btn-step-up").onclick = () => tuneTo(state.activeDeviceId, state.tunedFreqHz + state.stepHz, null);

window.addEventListener("keydown", (e) => {
  if (e.target && (e.target.tagName === "INPUT" || e.target.tagName === "TEXTAREA" || e.target.tagName === "SELECT")) return;
  if (e.code === "Space") { e.preventDefault(); document.getElementById("btn-audio")?.click(); }
  else if (e.key === "ArrowLeft") { e.preventDefault(); tuneTo(state.activeDeviceId, state.tunedFreqHz - state.stepHz, null); }
  else if (e.key === "ArrowRight") { e.preventDefault(); tuneTo(state.activeDeviceId, state.tunedFreqHz + state.stepHz, null); }
  else if (e.key === "n" || e.key === "N") { document.getElementById("btn-nr")?.click(); }
  else if (e.key === "a" || e.key === "A") { document.getElementById("btn-auto-sql")?.click(); }
});
document.getElementById("freq-input").addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    const mhz = parseFloat(e.target.value);
    if (!isNaN(mhz)) tuneTo(state.activeDeviceId, Math.round(mhz * 1e6), null);
  }
});
document.querySelectorAll("#mode-pills .mode-btn").forEach((b) => {
  b.onclick = () => tuneTo(state.activeDeviceId, state.tunedFreqHz, b.dataset.mode);
});
document.getElementById("btn-audio").onclick = () => {
  const ctx = ensureAudioGraph();
  ctx.resume();
  const recAudio = document.getElementById("rec-audio");
  if (state.livePausedByReplay || state.replayPending || (recAudio && !recAudio.paused)) {
    stopRecAudio();
    state.audioEnabled = true;
  } else {
    state.audioEnabled = !state.audioEnabled;
  }
  syncAudioBtnUi();
};
function syncAudioBtnUi() {
  const btn = document.getElementById("btn-audio");
  if (!btn) return;
  if (state.audioEnabled && state.livePausedByReplay) {
    btn.textContent = "⏸ " + window.t("listening");
    btn.classList.remove("playing");
  } else {
    btn.textContent = state.audioEnabled ? "🔊 " + window.t("listening") : "▶ " + window.t("listen");
    btn.classList.toggle("playing", state.audioEnabled);
  }
}
document.getElementById("btn-nr").onclick = () => {
  state.nrEnabled = !state.nrEnabled;
  localStorage.setItem("oaw_nr", state.nrEnabled ? "1" : "0");
  applyNrState();
};
applyNrState();

function setTimeOffset(sec) {
  state.timeOffsetSecs = Math.max(0, sec);
  document.getElementById("ts-slider").value = state.timeOffsetSecs;
  const live = document.getElementById("btn-live");
  if (state.timeOffsetSecs > 0.2) {
    live.textContent = `⏪ -${state.timeOffsetSecs.toFixed(1)}s`;
    live.classList.add("rewound");
  } else {
    live.textContent = "● " + window.t("live");
    live.classList.remove("rewound");
  }
  sendTune();
}
document.querySelectorAll(".ts-btn").forEach((b) => { b.onclick = () => setTimeOffset(parseFloat(b.dataset.offset)); });
document.getElementById("ts-slider").oninput = (e) => setTimeOffset(parseFloat(e.target.value));
document.getElementById("btn-live").onclick = () => setTimeOffset(0);
function syncSquelchUi() {
  const btn = document.getElementById("btn-auto-sql");
  const sl = document.getElementById("squelch-slider");
  const val = document.getElementById("squelch-val");
  if (!sl || !val) return;
  if (state.autoSquelch) {
    sl.min = "2.0"; sl.max = "20"; sl.step = "0.5";
    sl.value = String(state.squelchDb);
    val.textContent = `SNR +${Number(state.squelchDb).toFixed(1)} dB`;
    if (btn) { btn.classList.add("active"); btn.textContent = "AUTO"; }
  } else {
    sl.min = "-110"; sl.max = "-25"; sl.step = "1";
    sl.value = String(state.manualSquelchDb);
    state.squelchDb = state.manualSquelchDb;
    val.textContent = state.manualSquelchDb <= -105 ? "OPEN" : `${state.manualSquelchDb} dB`;
    if (btn) { btn.classList.remove("active"); btn.textContent = "MAN"; }
  }
}

document.getElementById("btn-auto-sql").onclick = () => {
  state.autoSquelch = !state.autoSquelch;
  if (state.autoSquelch) state.squelchDb = parseFloat(localStorage.getItem("oaw_auto_sql") || "7.0");
  else state.squelchDb = state.manualSquelchDb;
  syncSquelchUi();
  sendTune();
};
document.getElementById("squelch-slider").oninput = (e) => {
  const v = parseFloat(e.target.value);
  if (state.autoSquelch) {
    state.squelchDb = v;
    localStorage.setItem("oaw_auto_sql", String(v));
  } else {
    state.manualSquelchDb = v;
    state.squelchDb = v;
  }
  syncSquelchUi();
  sendTune();
};
syncSquelchUi();

// Channel Rack filters, sort & Feed tabs
const chSortBtn = document.getElementById("btn-ch-sort");
function syncChSortBtn() {
  if (!chSortBtn) return;
  const labels = { freq: "⇅ Freq", name: "⇅ Name", default: "⇅ Ord" };
  chSortBtn.textContent = labels[state.rackSort] || "⇅ Freq";
  chSortBtn.classList.toggle("active", state.rackSort !== "default");
}
if (chSortBtn) {
  syncChSortBtn();
  chSortBtn.onclick = () => {
    const order = ["freq", "name", "default"];
    state.rackSort = order[(order.indexOf(state.rackSort) + 1) % order.length];
    localStorage.setItem("oaw_ch_sort", state.rackSort);
    syncChSortBtn();
    renderChannelList();
  };
}
const btnRackToggle = document.getElementById("btn-rack-toggle");
const channelRackEl = document.getElementById("channel-rack");
if (channelRackEl && window.matchMedia("(max-width: 640px)").matches) {
  channelRackEl.classList.add("mobile-collapsed");
}
if (btnRackToggle && channelRackEl) {
  btnRackToggle.onclick = () => {
    if (!window.matchMedia("(max-width: 640px)").matches) return;
    channelRackEl.classList.toggle("mobile-collapsed");
  };
}

document.querySelectorAll(".rf-btn").forEach((b) => {
  b.onclick = () => {
    document.querySelectorAll(".rf-btn").forEach((x) => x.classList.remove("active"));
    b.classList.add("active");
    state.rackFilter = b.dataset.filter;
    renderChannelList();
  };
});
document.querySelectorAll(".feed-tab").forEach((t) => {
  t.onclick = () => {
    document.querySelectorAll(".feed-tab").forEach((x) => x.classList.remove("active"));
    document.querySelectorAll(".feed-panel").forEach((p) => p.classList.remove("active"));
    t.classList.add("active");
    document.getElementById("tab-" + t.dataset.tab).classList.add("active");
    if (t.dataset.tab === "flights") renderFlightBoard();
    if (t.dataset.tab === "radar") syncRadarViewMode();
    if (t.dataset.tab === "timeline") renderTimeline();
  };
});

// ===== Feed Cards & Inline Audio Replay =====
function getScrollHost(el) {
  return el?.closest(".feed-panel") || el;
}
function isOlderIso(ts, curOldest) {
  if (!ts) return false;
  if (!curOldest) return true;
  const t = Date.parse(ts);
  const c = Date.parse(curOldest);
  if (Number.isFinite(t) && Number.isFinite(c) && t !== c) return t < c;
  return ts < curOldest;
}
function prependPreservingScroll(listEl, card, maxItems = 200) {
  const host = getScrollHost(listEl);
  const wasScrolled = host && host.scrollTop > 12;
  const prevTop = wasScrolled ? host.scrollTop : 0;
  const prevHeight = wasScrolled ? host.scrollHeight : 0;
  listEl.prepend(card);
  if (wasScrolled) {
    const delta = host.scrollHeight - prevHeight;
    if (delta > 0) host.scrollTop = prevTop + delta;
  }
  let evicted = 0;
  while (listEl.children.length > maxItems) {
    listEl.lastChild.remove();
    evicted++;
  }
  return evicted;
}

function stripSpeakerTags(txt) {
  return (txt || "").replace(/\[(ATC|ACFT|S\d+)\]\s*/g, "").trim();
}
function isNoise(txt) {
  const s = stripSpeakerTags(txt);
  if (s.length < 2 || /^[.\s,!?。，！？\-_]+$/.test(s)) return true;
  return /^(thank you\.?|thanks\.?|the end|you|bye\.?)$/i.test(s);
}

function setRouteCached(code, val) {
  state.routes[code] = val;
  const keys = Object.keys(state.routes);
  while (keys.length > 500) {
    delete state.routes[keys.shift()];
  }
}

function fetchRouteOnce(code) {
  if (code in state.routes || state.routePending.has(code)) return;
  if (state.routePending.size >= 3) return; // Never saturate HTTP/1.1 connection pool!
  state.routePending.add(code);
  fetch(`/api/route/${encodeURIComponent(code)}`)
    .then((r) => r.json())
    .then((info) => {
      setRouteCached(code, info || null);
      if (info) renderFlightBoard();
    })
    .catch(() => { setRouteCached(code, null); })
    .finally(() => state.routePending.delete(code));
}

const ICAO_TO_IATA = {
  CXA: "MF", CES: "MU", CCA: "CA", CSN: "CZ", CHH: "HU", CSZ: "ZH", CSC: "3U", CDG: "SC",
  CSH: "FM", CQH: "9C", DKH: "HO", CSS: "O3", CYZ: "CF", CUA: "KN", CKK: "CK", YZR: "Y8",
  CBJ: "JD", GCR: "GS", LKE: "8L", CHB: "PN", TBA: "TV", HBH: "NS", QDA: "QW", UEA: "EU",
  CDC: "GJ", OKA: "BK", RLH: "DR", JYH: "AQ", EPA: "DZ", FZA: "FU", CJX: "RY", KNA: "KY",
  CUH: "UQ", HXA: "G5", SNG: "LT", GYZ: "GY", CGH: "GT", CBG: "GX", CGN: "9H", OTC: "A6",
  CPA: "CX", CRK: "HX", HKE: "UO", AMU: "NX", CAL: "CI", EVA: "BR", MDA: "AE", UIA: "B7",
  DAC: "DA", SJX: "JX", TTW: "IT", ANA: "NH", JAL: "JL", KAL: "KE", AAR: "OZ", SIA: "SQ",
  TGW: "TR", THA: "TG", MAS: "MH", MXD: "OD", AXM: "AK", HVN: "VN", PAL: "PR", UAL: "UA",
  DAL: "DL", AAL: "AA", BAW: "BA", DLH: "LH", AFR: "AF", KLM: "KL", UAE: "EK", QTR: "QR",
  FDX: "FX", UPS: "5X",
};

function fmtFlightCode(icao) {
  if (!icao) return "";
  const s = String(icao).trim().toUpperCase();
  if (state.codeMode !== "iata" || s.length < 4) return s;
  const iata = ICAO_TO_IATA[s.slice(0, 3)];
  return iata ? iata + s.slice(3) : s;
}

function splitFlights(flightStr) {
  if (!flightStr) return [];
  return String(flightStr)
    .split(/[,;\s]+/)
    .map((s) => s.trim().toUpperCase())
    .filter((s) => s.length >= 3);
}

function updateFlightTracker(tr, skipRender = false) {
  const codes = splitFlights(tr.flight);
  if (codes.length === 0) return;
  for (const code of codes) {
    let rec = state.flights.get(code);
    if (!rec) {
      rec = { flight: code, items: [], lastTs: tr.timestamp, lastChannel: tr.channel_name, lastFreqHz: tr.freq_hz };
      state.flights.set(code, rec);
    }
    if (!rec.items.some((x) => x.id === tr.id)) {
      rec.items.push(tr);
      rec.items.sort((a, b) => new Date(a.timestamp) - new Date(b.timestamp));
      if (rec.items.length > 30) rec.items.splice(0, rec.items.length - 30);
    }
    if (new Date(tr.timestamp) >= new Date(rec.lastTs)) {
      rec.lastTs = tr.timestamp;
      rec.lastChannel = tr.channel_name;
      rec.lastFreqHz = tr.freq_hz;
    }
    if (!skipRender && document.getElementById("tab-flights")?.classList.contains("active")) {
      fetchRouteOnce(code);
    }
  }
  while (state.flights.size > 300) {
    let oldestKey = null, oldestTs = Infinity;
    for (const [k, v] of state.flights.entries()) {
      const t = new Date(v.lastTs).getTime();
      if (t < oldestTs) { oldestTs = t; oldestKey = k; }
    }
    if (oldestKey) state.flights.delete(oldestKey);
    else break;
  }
  if (!skipRender) renderFlightBoard();
}

function fmtAge(iso) {
  const diffSec = Math.max(0, Math.floor((Date.now() - new Date(iso).getTime()) / 1000));
  if (diffSec < 60) return `${diffSec}s ago`;
  const m = Math.floor(diffSec / 60);
  if (m < 60) return `${m}m ago`;
  const h = Math.floor(m / 60);
  return `${h}h ${m % 60}m ago`;
}

function renderFlightBoard(force = false) {
  if (state.fltDbMode) return;
  const list = document.getElementById("flight-list");
  const cntEl = document.getElementById("cnt-flt");
  const sumEl = document.getElementById("flt-summary");
  if (!list) return;
  const tabActive = document.getElementById("tab-flights")?.classList.contains("active");
  const fltHost = getScrollHost(list);
  if (!force && (!tabActive || (fltHost && fltHost.scrollTop > 12))) {
    if (cntEl) cntEl.textContent = state.flights.size;
    state.fltDirty = true;
    return;
  }
  state.fltDirty = false;
  const nowMs = Date.now();
  const sortMode = document.getElementById("flt-sort")?.value || "recent";
  const all = Array.from(state.flights.values()).sort((a, b) => {
    if (sortMode === "nearest") {
      const da = calcFlightDistNm(a.flight);
      const db = calcFlightDistNm(b.flight);
      if (da !== db) return da - db;
    } else if (sortMode === "alt") {
      const aa = state.adsb[a.flight]?.alt_baro ?? 999999;
      const ab = state.adsb[b.flight]?.alt_baro ?? 999999;
      if (aa !== ab) return aa - ab;
    }
    return new Date(b.lastTs) - new Date(a.lastTs);
  });
  const activeCount = all.filter((f) => state.adsb[f.flight] || (nowMs - new Date(f.lastTs).getTime()) < 20 * 60_000).length;
  if (cntEl) cntEl.textContent = all.length;
  const q = (state.fltFilter || "").trim().toUpperCase();
  const activeOnly = !!document.getElementById("btn-flt-active-only")?.classList.contains("active");
  const filtered = all.filter((f) => {
    if (q && !f.flight.includes(q) && !fmtFlightCode(f.flight).includes(q)) return false;
    if (activeOnly && !state.adsb[f.flight] && (nowMs - new Date(f.lastTs).getTime()) >= 20 * 60_000) return false;
    return true;
  });
  if (sumEl) sumEl.textContent = `${activeCount} live · ${filtered.length}/${all.length}`;
  if (filtered.length === 0) {
    list.innerHTML = `<div class="empty-hint">${escapeHtml(window.t("empty_flt"))}</div>`;
    return;
  }

  const prevFltTop = fltHost ? fltHost.scrollTop : 0;
  list.innerHTML = "";
  const flightsTabActive = document.getElementById("tab-flights")?.classList.contains("active");
  let routeFetches = 0;
  for (const f of filtered.slice(0, 100)) {
    if (flightsTabActive && routeFetches < 3 && !(f.flight in state.routes) && !state.routePending.has(f.flight)) {
      fetchRouteOnce(f.flight);
      routeFetches++;
    }
    const ageMs = Math.max(0, nowMs - new Date(f.lastTs).getTime());
    const ac = state.adsb[f.flight];
    const isActive = !!ac || ageMs < 20 * 60_000;
    const isEmergency = (ac && ["7700", "7600", "7500"].includes(String(ac.squawk || "")))
      || f.items.some((it) => /MAYDAY|PAN-PAN|GO AROUND|ABORT|复飞|紧急|备降/i.test(it.text || ""));
    const card = document.createElement("div");
    card.className = "msg-card flt-card" + (isActive ? "" : " stale") + (isEmergency ? " emergency" : "");
    const head = document.createElement("div");
    head.className = "msg-head";
    const meta = document.createElement("div");
    meta.className = "msg-meta";
    const fltEnc = encodeURIComponent(f.flight);
    const rt = state.routes[f.flight];
    const routeHtml = rt && (rt.origin_iata || rt.dest_iata)
      ? `<span class="flt-route" title="${escapeHtml((rt.airline || "") + " · " + (rt.origin_city || "") + " → " + (rt.dest_city || ""))}">${escapeHtml(rt.origin_iata || "?")} → ${escapeHtml(rt.dest_iata || "?")}</span>`
      : "";
    const adsbHtml = ac
      ? `<span class="flt-adsb">ADS-B ${ac.alt_baro != null ? ac.alt_baro + "ft" : ""} ${ac.gs != null ? Math.round(ac.gs) + "kt" : ""} ${ac.track != null ? Math.round(ac.track) + "°" : ""}${ac.squawk ? " SQ" + escapeHtml(ac.squawk) : ""}</span>`
      : "";
    const ageHtml = `<span class="flt-age ${isActive ? "live" : ""}" title="Last heard at ${escapeHtml(fmtTime(f.lastTs))}">${isActive ? "● " : ""}${escapeHtml(fmtAge(f.lastTs))}</span>`;
    meta.innerHTML = `<span class="flt-badge" title="ICAO: ${escapeHtml(f.flight)}">✈ ${escapeHtml(fmtFlightCode(f.flight))}</span>
      ${routeHtml}
      ${adsbHtml}
      <a class="flt-ext" href="https://www.flightaware.com/live/flight/${fltEnc}" target="_blank" rel="noopener noreferrer">FlightAware ↗</a>
      <a class="flt-ext" href="https://www.flightradar24.com/${fltEnc}" target="_blank" rel="noopener noreferrer">FR24 ↗</a>
      <button class="btn-clip flt-tune-btn" title="Tune SDR to frequency">${escapeHtml(f.lastChannel)} · ${(f.lastFreqHz / 1e6).toFixed(3)} MHz</button>
      <span>${escapeHtml(fmtTime(f.lastTs))}</span>
      ${ageHtml}
      <span class="cnt-pill">${f.items.length}</span>`;
    const tuneBtn = meta.querySelector(".flt-tune-btn");
    if (tuneBtn) tuneBtn.addEventListener("click", () => tuneTo(state.activeDeviceId, f.lastFreqHz, "am"));
    head.appendChild(meta);
    card.appendChild(head);

    const log = document.createElement("div");
    log.className = "flt-log";
    for (const item of f.items.slice(-8)) {
      const line = document.createElement("div");
      line.className = "flt-line";
      const t = fmtTime(item.timestamp);
      const info = document.createElement("span");
      info.className = "mono-dim";
      info.textContent = `[${t} ${item.channel_name}] `;
      const txt = document.createElement("span");
      txt.innerHTML = renderDialogueHtml(item.text);
      line.append(info, txt);
      if (item.audio_url) {
        const b = document.createElement("button");
        b.className = "btn-clip";
        b.style.marginLeft = "8px";
        b.textContent = `▶ ${(Number(item.duration_secs) || 0).toFixed(1)}s`;
        b.addEventListener("click", () => window.playRecording(item.audio_url, `${f.flight} · ${item.channel_name}`));
        line.appendChild(b);
      }
      const trObj = state.transcripts.find((x) => x.id === item.id);
      if (trObj) {
        const eb = document.createElement("button");
        eb.className = "btn-clip";
        eb.style.marginLeft = "4px";
        eb.title = "Edit transcript & flight (Admin)";
        eb.textContent = "✎";
        eb.addEventListener("click", () => openEditTranscriptModal(trObj));
        line.appendChild(eb);
      }
      log.appendChild(line);
    }
    card.appendChild(log);
    list.appendChild(card);
  }
  if (fltHost && prevFltTop > 0) fltHost.scrollTop = prevFltTop;
}

function buildHistoricalFlightCard(item) {
  const card = document.createElement("div");
  card.className = "msg-card flt-card";
  const disp = fmtFlightCode(item.flight);
  const head = document.createElement("div");
  head.className = "msg-head";
  head.innerHTML = `
    <div class="msg-meta" style="flex:1;flex-wrap:wrap">
      <span class="flt-badge" data-icao="${escapeHtml(item.flight)}">✈ ${escapeHtml(disp)}</span>
      <span class="mono-dim">${Number(item.tr_count || 0)} ATC · ${Number(item.av_count || 0)} ACARS/VDL2</span>
      <span class="mono-dim">${escapeHtml(item.last_channel || "")}</span>
    </div>
    <div style="display:flex;align-items:center;gap:8px;flex-shrink:0">
      <span class="ts-cell mono-dim" data-ts="${escapeHtml(item.last_ts || "")}">${escapeHtml(fmtTime(item.last_ts))}</span>
      <button class="btn-clip flt-expand-btn" type="button">Load History</button>
    </div>
  `;
  const preview = document.createElement("div");
  preview.className = "mono-dim";
  preview.style.cssText = "font-size:12px;margin-top:4px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis";
  preview.textContent = (item.last_text || "").slice(0, 140);
  const detail = document.createElement("div");
  detail.className = "flt-log hidden";
  const btn = head.querySelector(".flt-expand-btn");
  btn.onclick = async () => {
    if (!detail.classList.contains("hidden")) {
      detail.classList.add("hidden");
      btn.textContent = "Load History";
      return;
    }
    btn.textContent = "Loading...";
    try {
      const [trs, avs] = await Promise.all([
        fetch(`/api/transcripts?flight=${encodeURIComponent(item.flight)}&limit=100`).then((r) => (r.ok ? r.json() : [])),
        fetch(`/api/aviation?flight=${encodeURIComponent(item.flight)}&limit=60`).then((r) => (r.ok ? r.json() : [])),
      ]);
      const combined = [
        ...trs.map((t) => ({ ts: t.timestamp, ch: t.channel_name, text: t.text, audio: t.audio_url, dur: t.duration_secs })),
        ...avs.map((a) => ({ ts: a.timestamp, ch: `${a.protocol}${a.label ? " " + a.label : ""}`, text: a.text, audio: null, dur: 0 })),
      ].sort((a, b) => (b.ts || "").localeCompare(a.ts || ""));
      detail.innerHTML = "";
      if (combined.length === 0) {
        detail.innerHTML = `<div class="mono-dim">No records found.</div>`;
      } else {
        for (const row of combined) {
          const line = document.createElement("div");
          line.className = "flt-line";
          line.innerHTML = `<span class="mono-dim">[${escapeHtml(fmtTime(row.ts))} ${escapeHtml(row.ch)}]</span> ${renderDialogueHtml(row.text)}`;
          if (row.audio) {
            const pb = document.createElement("button");
            pb.className = "btn-clip";
            pb.style.marginLeft = "8px";
            pb.textContent = `▶ ${(Number(row.dur) || 0).toFixed(1)}s`;
            pb.onclick = () => window.playRecording(row.audio, `${item.flight} · ${row.ch}`);
            line.appendChild(pb);
          }
          detail.appendChild(line);
        }
      }
      detail.classList.remove("hidden");
      btn.textContent = `Hide (${combined.length})`;
    } catch (_) {
      btn.textContent = "Load History";
    }
  };
  card.append(head, preview, detail);
  return card;
}

async function loadFlightDbHistory(reset = false) {
  if (!state.fltDbMode) return;
  if (!reset && (state.fltDbLoading || state.fltDbReachedEnd)) return;
  const seq = reset ? ++state.fltDbReqSeq : state.fltDbReqSeq;
  state.fltDbLoading = true;
  if (reset) {
    state.fltDbOffset = 0;
    state.fltDbReachedEnd = false;
  }
  try {
    const params = new URLSearchParams({ limit: "80", offset: String(state.fltDbOffset) });
    const q = (state.fltFilter || "").trim();
    if (q) params.set("q", q);
    const res = await fetch(`/api/flights/history?${params.toString()}`);
    if (seq !== state.fltDbReqSeq || !res.ok) return;
    const total = parseInt(res.headers.get("X-Total-Count") || "0", 10) || 0;
    const rows = await res.json();
    if (seq !== state.fltDbReqSeq) return;
    state.fltDbTotal = total;
    const list = document.getElementById("flight-list");
    if (reset) list.innerHTML = "";
    if (Array.isArray(rows) && rows.length > 0) {
      for (const item of rows) list.appendChild(buildHistoricalFlightCard(item));
      state.fltDbOffset += rows.length;
      if (rows.length < 80 || state.fltDbOffset >= total) state.fltDbReachedEnd = true;
    } else {
      state.fltDbReachedEnd = true;
      if (reset) list.innerHTML = `<div class="empty-hint">No flights found in database.</div>`;
    }
    const sum = document.getElementById("flt-summary");
    if (sum) sum.textContent = `${state.fltDbOffset.toLocaleString()} / ${total.toLocaleString()} flights in DB`;
  } catch (_) {}
  finally {
    if (seq === state.fltDbReqSeq) state.fltDbLoading = false;
  }
}

let _fltDbTimer = 0;
const fltSearch = document.getElementById("flt-search");
if (fltSearch) {
  fltSearch.addEventListener("input", (e) => {
    state.fltFilter = e.target.value;
    if (state.fltDbMode) {
      clearTimeout(_fltDbTimer);
      _fltDbTimer = setTimeout(() => loadFlightDbHistory(true), 250);
    } else {
      renderFlightBoard(true);
    }
  });
}
document.getElementById("btn-flt-active-only")?.addEventListener("click", (e) => {
  e.currentTarget.classList.toggle("active");
  if (state.fltDbMode) {
    state.fltDbMode = false;
    document.getElementById("btn-flt-db-mode")?.classList.remove("active");
    const sortEl = document.getElementById("flt-sort");
    if (sortEl) sortEl.disabled = false;
  }
  renderFlightBoard(true);
});
document.getElementById("btn-flt-db-mode")?.addEventListener("click", (e) => {
  state.fltDbMode = !state.fltDbMode;
  e.currentTarget.classList.toggle("active", state.fltDbMode);
  const sortEl = document.getElementById("flt-sort");
  if (sortEl) sortEl.disabled = state.fltDbMode;
  if (state.fltDbMode) {
    document.getElementById("btn-flt-active-only")?.classList.remove("active");
    loadFlightDbHistory(true);
  } else {
    renderFlightBoard(true);
  }
});
document.getElementById("tab-flights")?.addEventListener("scroll", (e) => {
  const el = e.currentTarget;
  if (state.fltDbMode) {
    if (el.scrollTop + el.clientHeight >= el.scrollHeight - 240) loadFlightDbHistory(false);
    return;
  }
  if (el.scrollTop <= 12 && state.fltDirty) {
    renderFlightBoard(true);
  }
}, { passive: true });
setInterval(() => {
  if (state.flights.size > 0) renderFlightBoard();
}, 15000);

function renderDialogueHtml(text) {
  const s = (text || "").trim();
  if (!s) return "";
  const re = /\[(ATC|ACFT|S\d+)\]\s*/g;
  if (!re.test(s)) return escapeHtml(s);
  re.lastIndex = 0;
  const parts = [];
  let lastIdx = 0;
  let lastTag = null;
  let m;
  while ((m = re.exec(s)) !== null) {
    if (lastTag !== null) {
      parts.push({ tag: lastTag, body: s.slice(lastIdx, m.index).trim() });
    } else if (m.index > 0) {
      parts.push({ tag: null, body: s.slice(0, m.index).trim() });
    }
    lastTag = m[1];
    lastIdx = re.lastIndex;
  }
  if (lastTag !== null) {
    parts.push({ tag: lastTag, body: s.slice(lastIdx).trim() });
  }
  return parts
    .filter((p) => p.body)
    .map((p) => {
      if (!p.tag) return `<div class="dlg-line">${escapeHtml(p.body)}</div>`;
      if (p.tag === "ATC") return `<div class="dlg-line"><span class="dlg-tag atc">📡 ${escapeHtml(window.t("role_atc"))}</span><span>${escapeHtml(p.body)}</span></div>`;
      if (p.tag === "ACFT") return `<div class="dlg-line"><span class="dlg-tag acft">✈ ${escapeHtml(window.t("role_acft"))}</span><span>${escapeHtml(p.body)}</span></div>`;
      const cls = p.tag === "S01" ? "atc" : "acft";
      return `<div class="dlg-line"><span class="dlg-tag ${cls}">${escapeHtml(p.tag)}</span><span>${escapeHtml(p.body)}</span></div>`;
    })
    .join("");
}

function buildTranscriptCard(tr) {
  const card = document.createElement("div");
  card.className = "msg-card tr-card";
  card.dataset.trId = tr.id;
  card.dataset.trTs = tr.timestamp || "";
  card.dataset.trCh = tr.channel_id || "";
  card.dataset.trAuto = (tr.channel_id || "").startsWith("auto-") ? "1" : "0";
  card.dataset.trSearch = `${tr.flight || ""} ${tr.channel_name || ""} ${tr.channel_id || ""} ${tr.text || ""}`.toLowerCase();
  const ts = fmtTime(tr.timestamp);
  const isAuto = tr.channel_id.startsWith("auto-");
  const head = document.createElement("div");
  head.className = "msg-head";
  const meta = document.createElement("div");
  meta.className = "msg-meta";
  const flightBadges = splitFlights(tr.flight)
    .map((f) => `<span class="flt-badge" data-icao="${escapeHtml(f)}" title="ICAO: ${escapeHtml(f)}">✈ ${escapeHtml(fmtFlightCode(f))}</span>`)
    .join(" ");
  meta.innerHTML = `${flightBadges}
    <span class="msg-ch ${isAuto ? "auto" : ""}">${escapeHtml(tr.channel_name)}</span>
    <span>${(tr.freq_hz / 1e6).toFixed(3)} MHz</span><span class="ts-cell" data-ts="${escapeHtml(tr.timestamp || "")}">${escapeHtml(ts)}</span><span>${Number(tr.latency_ms) || 0}ms</span>`;
  head.appendChild(meta);
  const actions = document.createElement("div");
  actions.style.cssText = "display:flex;gap:5px;align-items:center";
  const starBtn = document.createElement("button");
  starBtn.className = "btn-clip";
  starBtn.textContent = state.bookmarks.has(tr.id) ? "★" : "☆";
  starBtn.addEventListener("click", () => {
    toggleBookmark(tr.id);
    starBtn.textContent = state.bookmarks.has(tr.id) ? "★" : "☆";
    applyTranscriptFilter();
  });
  actions.appendChild(starBtn);
  const editCardBtn = document.createElement("button");
  editCardBtn.className = "btn-clip";
  editCardBtn.title = "Edit transcript & flight (Admin)";
  editCardBtn.textContent = "✎";
  editCardBtn.addEventListener("click", () => openEditTranscriptModal(tr));
  actions.appendChild(editCardBtn);
  if (tr.audio_url) {
    const btn = document.createElement("button");
    btn.className = "btn-clip";
    btn.textContent = `▶ ${(Number(tr.duration_secs) || 0).toFixed(1)}s`;
    btn.addEventListener("click", () => window.playRecording(tr.audio_url, tr.channel_name));
    actions.appendChild(btn);
  }
  head.appendChild(actions);
  const body = document.createElement("div");
  body.className = "msg-body";
  body.innerHTML = renderDialogueHtml(tr.text);
  card.append(head, body);
  return card;
}

function cardMatchesTranscriptFilter(card) {
  const chVal = document.getElementById("tr-ch-filter")?.value || "all";
  const q = (document.getElementById("tr-search")?.value || "").trim().toLowerCase();
  const starOnly = !!document.getElementById("btn-tr-star-filter")?.classList.contains("active");
  const okCh =
    chVal === "all" ||
    (chVal === "auto" ? card.dataset.trAuto === "1" : card.dataset.trCh === chVal);
  const terms = q ? q.split(/\s+/).filter(Boolean) : [];
  const hay = card.dataset.trSearch || "";
  const okQ = terms.length === 0 || terms.every((t) => hay.includes(t));
  const okStar = !starOnly || state.bookmarks.has(card.dataset.trId);
  return okCh && okQ && okStar;
}

function prependTranscript(tr, bulk = false) {
  if (isOlderIso(tr.timestamp, state.trOldestTs)) {
    state.trOldestTs = tr.timestamp;
  }
  if (isNoise(tr.text)) return;
  if (!state.transcripts.some((x) => x.id === tr.id)) {
    state.transcripts.push(tr);
  }
  if (state.transcripts.length > 5000) state.transcripts.shift();
  if (tr.flight) updateFlightTracker(tr, bulk);
  if (!bulk && state.tlAutoFollow) renderTimeline();

  const list = document.getElementById("transcript-list");
  if (list.querySelector(`.tr-card[data-tr-id="${CSS.escape(tr.id)}"]`)) return;
  const card = buildTranscriptCard(tr);
  const visible = bulk || cardMatchesTranscriptFilter(card);
  if (!bulk && !visible) return;
  if (visible) list.querySelector(".empty-hint")?.remove();
  state.counts.tr++;
  if (!bulk && visible && state.trTotal !== null) state.trTotal++;
  const evicted = prependPreservingScroll(list, card, 2000);
  if (evicted > 0) state.counts.tr = Math.max(0, state.counts.tr - evicted);
  document.getElementById("cnt-tr").textContent = (state.trTotal !== null ? state.trTotal : state.counts.tr).toLocaleString();
  updateDbStatusLabel("tr-db-status", state.counts.tr, state.trTotal, state.trReachedEnd);
}

function buildTranscriptQueryParams(extra = {}) {
  const params = new URLSearchParams({ limit: "100", ...extra });
  const chVal = document.getElementById("tr-ch-filter")?.value || "all";
  const rangeSecs = parseInt(document.getElementById("tr-range-filter")?.value || "0", 10);
  const q = (document.getElementById("tr-search")?.value || "").trim();
  const starOnly = !!document.getElementById("btn-tr-star-filter")?.classList.contains("active");
  if (chVal !== "all") params.set("channel_id", chVal);
  if (rangeSecs > 0) params.set("since_secs", String(rangeSecs));
  if (q) params.set("q", q);
  if (starOnly) params.set("bookmarked", "true");
  return params;
}

function updateDbStatusLabel(elId, loaded, total, reachedEnd) {
  const el = document.getElementById(elId);
  if (!el) return;
  if (total === null || total === undefined) {
    el.textContent = loaded ? `${loaded.toLocaleString()} loaded` : "";
    return;
  }
  el.textContent = `${loaded.toLocaleString()} / ${total.toLocaleString()} in DB${reachedEnd ? " · end" : ""}`;
}

function readTotalHeader(res, fallback) {
  if (res && res.headers && res.headers.has("X-Total-Count")) {
    const v = parseInt(res.headers.get("X-Total-Count"), 10);
    if (Number.isFinite(v)) return v;
  }
  return fallback;
}

async function reloadTranscriptsByFilter() {
  const seq = ++state.trReqSeq;
  state.trLoadingMore = true;
  try {
    const params = buildTranscriptQueryParams();
    const res = await fetch(`/api/transcripts?${params.toString()}`);
    if (seq !== state.trReqSeq || !res.ok) return;
    const total = readTotalHeader(res, null);
    const rows = await res.json();
    if (seq !== state.trReqSeq) return;
    state.trTotal = total;
    state.trOldestTs = null;
    state.trReachedEnd = false;
    const list = document.getElementById("transcript-list");
    list.innerHTML = "";
    state.counts.tr = 0;
    if (Array.isArray(rows) && rows.length > 0) {
      for (const tr of rows) {
        if (isOlderIso(tr.timestamp, state.trOldestTs)) state.trOldestTs = tr.timestamp;
        if (isNoise(tr.text)) continue;
        state.counts.tr++;
        list.appendChild(buildTranscriptCard(tr));
      }
      if (rows.length < 100) state.trReachedEnd = true;
    } else {
      state.trReachedEnd = true;
      list.innerHTML = `<div class="empty-hint">${escapeHtml(window.t("empty_atc"))}</div>`;
    }
    document.getElementById("cnt-tr").textContent = (total !== null ? total : state.counts.tr).toLocaleString();
    updateDbStatusLabel("tr-db-status", state.counts.tr, total, state.trReachedEnd);
  } catch (_) {}
  finally {
    if (seq === state.trReqSeq) state.trLoadingMore = false;
  }
}

async function loadMoreTranscripts() {
  if (state.trLoadingMore || state.trReachedEnd || !state.trOldestTs) return;
  const seq = state.trReqSeq;
  state.trLoadingMore = true;
  try {
    const params = buildTranscriptQueryParams({ before_ts: state.trOldestTs });
    const res = await fetch(`/api/transcripts?${params.toString()}`);
    if (seq !== state.trReqSeq || !res.ok) return;
    const total = readTotalHeader(res, state.trTotal);
    const rows = await res.json();
    if (seq !== state.trReqSeq) return;
    state.trTotal = total;
    if (!Array.isArray(rows) || rows.length === 0) {
      state.trReachedEnd = true;
      updateDbStatusLabel("tr-db-status", state.counts.tr, state.trTotal, true);
      return;
    }
    const list = document.getElementById("transcript-list");
    const olderToPrepend = [];
    for (const tr of rows) {
      if (isOlderIso(tr.timestamp, state.trOldestTs)) {
        state.trOldestTs = tr.timestamp;
      }
      if (isNoise(tr.text)) continue;
      if (!state.transcripts.some((x) => x.id === tr.id)) olderToPrepend.push(tr);
      if (list.querySelector(`.tr-card[data-tr-id="${CSS.escape(tr.id)}"]`)) continue;
      if (state.counts.tr === 0) list.innerHTML = "";
      state.counts.tr++;
      const card = buildTranscriptCard(tr);
      list.appendChild(card);
    }
    if (olderToPrepend.length > 0) {
      olderToPrepend.reverse();
      state.transcripts.unshift(...olderToPrepend);
      if (state.transcripts.length > 5000) state.transcripts.splice(0, state.transcripts.length - 5000);
    }
    if (rows.length < 100) state.trReachedEnd = true;
    document.getElementById("cnt-tr").textContent = (state.trTotal !== null ? state.trTotal : state.counts.tr).toLocaleString();
    updateDbStatusLabel("tr-db-status", state.counts.tr, state.trTotal, state.trReachedEnd);
  } catch (_) {}
  finally {
    if (seq === state.trReqSeq) state.trLoadingMore = false;
  }
}

document.getElementById("tab-transcripts")?.addEventListener("scroll", (e) => {
  const el = e.currentTarget;
  if (el.scrollTop + el.clientHeight >= el.scrollHeight - 220) {
    loadMoreTranscripts();
  }
}, { passive: true });

function applyTranscriptFilter() {
  const q = (document.getElementById("tr-search")?.value || "").trim().toLowerCase();
  const starOnly = !!document.getElementById("btn-tr-star-filter")?.classList.contains("active");
  document.querySelectorAll("#transcript-list .tr-card").forEach((card) => {
    const okQ = !q || (card.dataset.trSearch || "").includes(q);
    const okStar = !starOnly || state.bookmarks.has(card.dataset.trId);
    card.classList.toggle("hidden", !(okQ && okStar));
  });
}

let _trSearchTimer = 0;
document.getElementById("tr-search")?.addEventListener("input", () => {
  clearTimeout(_trSearchTimer);
  _trSearchTimer = setTimeout(reloadTranscriptsByFilter, 260);
});
document.getElementById("tr-ch-filter")?.addEventListener("change", reloadTranscriptsByFilter);
document.getElementById("tr-range-filter")?.addEventListener("change", reloadTranscriptsByFilter);
document.getElementById("btn-tr-star-filter")?.addEventListener("click", (e) => {
  e.currentTarget.classList.toggle("active");
  reloadTranscriptsByFilter();
});

function buildRecordingCard(rec) {
  const url = `/api/recordings/${rec.file_name.split("/").map(encodeURIComponent).join("/")}`;
  const card = document.createElement("div");
  card.className = "msg-card rec-card";
  const mhzStr = (rec.freq_hz / 1e6).toFixed(3);
  card.dataset.recFile = rec.file_name || "";
  card.dataset.recCh = rec.channel_id;
  card.dataset.recAuto = rec.channel_id.startsWith("auto-") ? "1" : "0";
  card.dataset.recSearch = `${mhzStr} ${rec.channel_name || ""} ${rec.channel_id || ""} ${rec.file_name || ""}`.toLowerCase();
  const ts = fmtTime(rec.started_at);
  const isAuto = rec.channel_id.startsWith("auto-");
  const head = document.createElement("div");
  head.className = "msg-head";
  const meta = document.createElement("div");
  meta.className = "msg-meta";
  meta.innerHTML = `<span class="msg-ch ${isAuto ? "auto" : ""}">${escapeHtml(rec.channel_name)}</span>
    <span>${mhzStr} MHz</span><span class="ts-cell" data-ts="${escapeHtml(rec.started_at || "")}">${escapeHtml(ts)}</span>`;
  const btn = document.createElement("button");
  btn.className = "btn-clip";
  btn.textContent = `▶ ${(Number(rec.duration_secs) || 0).toFixed(1)}s`;
  btn.addEventListener("click", () => window.playRecording(url, rec.channel_name));
  head.append(meta, btn);
  const fn = document.createElement("div");
  fn.className = "mono-dim";
  fn.textContent = rec.file_name;
  card.append(head, fn);
  return card;
}

function cardMatchesRecordingFilter(card) {
  const chVal = document.getElementById("rec-ch-filter")?.value || "all";
  const q = (document.getElementById("rec-search")?.value || "").trim().toLowerCase();
  const okCh =
    chVal === "all" ||
    (chVal === "auto" ? card.dataset.recAuto === "1" : card.dataset.recCh === chVal);
  const okQ = !q || (card.dataset.recSearch || "").includes(q);
  return okCh && okQ;
}

function prependRecording(rec, bulk = false) {
  const list = document.getElementById("recording-list");
  if (rec.file_name && list.querySelector(`.rec-card[data-rec-file="${CSS.escape(rec.file_name)}"]`)) return;
  if (isOlderIso(rec.started_at, state.recOldestTs)) {
    state.recOldestTs = rec.started_at;
  }
  const card = buildRecordingCard(rec);
  const visible = bulk || cardMatchesRecordingFilter(card);
  if (!bulk && !visible) return;
  if (visible) list.querySelector(".empty-hint")?.remove();
  state.counts.rec++;
  if (!bulk && visible && state.recTotal !== null) state.recTotal++;
  const evicted = prependPreservingScroll(list, card, 2000);
  if (evicted > 0) state.counts.rec = Math.max(0, state.counts.rec - evicted);
  document.getElementById("cnt-rec").textContent = (state.recTotal !== null ? state.recTotal : state.counts.rec).toLocaleString();
  updateDbStatusLabel("rec-db-status", state.counts.rec, state.recTotal, state.recReachedEnd);
}

function applyRecordingFilter() {
  document.querySelectorAll("#recording-list .rec-card").forEach((card) => {
    card.classList.toggle("hidden", !cardMatchesRecordingFilter(card));
  });
}

function buildRecordingQueryParams(extra = {}) {
  const params = new URLSearchParams({ limit: "100", ...extra });
  const chVal = document.getElementById("rec-ch-filter")?.value || "all";
  const rangeSecs = parseInt(document.getElementById("rec-range-filter")?.value || "0", 10);
  const q = (document.getElementById("rec-search")?.value || "").trim();
  if (chVal !== "all") params.set("channel_id", chVal);
  if (rangeSecs > 0) params.set("since_secs", String(rangeSecs));
  if (q) params.set("q", q);
  return params;
}

async function reloadRecordingsByFilter() {
  const seq = ++state.recReqSeq;
  state.recLoadingMore = true;
  try {
    const params = buildRecordingQueryParams();
    const res = await fetch(`/api/recordings?${params.toString()}`);
    if (seq !== state.recReqSeq || !res.ok) return;
    const total = readTotalHeader(res, null);
    const rows = await res.json();
    if (seq !== state.recReqSeq) return;
    state.recTotal = total;
    state.recOldestTs = null;
    state.recReachedEnd = false;
    const list = document.getElementById("recording-list");
    list.innerHTML = "";
    state.counts.rec = 0;
    if (Array.isArray(rows) && rows.length > 0) {
      for (const rec of rows) {
        if (isOlderIso(rec.started_at, state.recOldestTs)) {
          state.recOldestTs = rec.started_at;
        }
        state.counts.rec++;
        list.appendChild(buildRecordingCard(rec));
      }
      if (rows.length < 100) state.recReachedEnd = true;
    } else {
      state.recReachedEnd = true;
      list.innerHTML = `<div class="empty-hint">${escapeHtml(window.t("empty_rec"))}</div>`;
    }
    document.getElementById("cnt-rec").textContent = (total !== null ? total : state.counts.rec).toLocaleString();
    updateDbStatusLabel("rec-db-status", state.counts.rec, total, state.recReachedEnd);
  } catch (_) {}
  finally {
    if (seq === state.recReqSeq) state.recLoadingMore = false;
  }
}

async function loadMoreRecordings() {
  if (state.recLoadingMore || state.recReachedEnd || !state.recOldestTs) return;
  const seq = state.recReqSeq;
  state.recLoadingMore = true;
  try {
    const params = buildRecordingQueryParams({ before_ts: state.recOldestTs });
    const res = await fetch(`/api/recordings?${params.toString()}`);
    if (seq !== state.recReqSeq || !res.ok) return;
    const total = readTotalHeader(res, state.recTotal);
    const rows = await res.json();
    if (seq !== state.recReqSeq) return;
    state.recTotal = total;
    if (!Array.isArray(rows) || rows.length === 0) {
      state.recReachedEnd = true;
      updateDbStatusLabel("rec-db-status", state.counts.rec, state.recTotal, true);
      return;
    }
    const list = document.getElementById("recording-list");
    for (const rec of rows) {
      if (isOlderIso(rec.started_at, state.recOldestTs)) {
        state.recOldestTs = rec.started_at;
      }
      if (rec.file_name && list.querySelector(`.rec-card[data-rec-file="${CSS.escape(rec.file_name)}"]`)) continue;
      if (state.counts.rec === 0) list.innerHTML = "";
      state.counts.rec++;
      list.appendChild(buildRecordingCard(rec));
    }
    if (rows.length < 100) state.recReachedEnd = true;
    document.getElementById("cnt-rec").textContent = (state.recTotal !== null ? state.recTotal : state.counts.rec).toLocaleString();
    updateDbStatusLabel("rec-db-status", state.counts.rec, state.recTotal, state.recReachedEnd);
  } catch (_) {}
  finally {
    if (seq === state.recReqSeq) state.recLoadingMore = false;
  }
}

let _recSearchTimer = 0;
document.getElementById("rec-ch-filter")?.addEventListener("change", reloadRecordingsByFilter);
document.getElementById("rec-range-filter")?.addEventListener("change", reloadRecordingsByFilter);
document.getElementById("rec-search")?.addEventListener("input", () => {
  clearTimeout(_recSearchTimer);
  _recSearchTimer = setTimeout(reloadRecordingsByFilter, 260);
});
document.getElementById("tab-recordings")?.addEventListener("scroll", (e) => {
  const el = e.currentTarget;
  if (el.scrollTop + el.clientHeight >= el.scrollHeight - 220) {
    loadMoreRecordings();
  }
}, { passive: true });

const ACARS_LABELS = {
  "_d": { name: "ACK / Heartbeat", ack: true, cat: "other" },
  "Q0": { name: "Link Test", ack: true, cat: "other" },
  "SQ": { name: "Ground Squitter", ack: true, cat: "other" },
  "SA": { name: "Media Advisory", ack: false, cat: "other" },
  ":;": { name: "Freq Autotune", ack: false, cat: "other" },
  "A3": { name: "PDC / DCL Clearance", ack: false, cat: "pdc" },
  "A4": { name: "PDC / DCL Ack (FSM)", ack: false, cat: "pdc" },
  "B3": { name: "PDC / DCL Req (RCD)", ack: false, cat: "pdc" },
  "B4": { name: "PDC / DCL Confirm", ack: false, cat: "pdc" },
  "AA": { name: "ATC Clearance", ack: false, cat: "pdc" },
  "B6": { name: "CPDLC / ATC", ack: false, cat: "pdc" },
  "BA": { name: "ATC / CPDLC", ack: false, cat: "pdc" },
  "A9": { name: "D-ATIS Broadcast", ack: false, cat: "wx" },
  "AD": { name: "D-ATIS", ack: false, cat: "wx" },
  "B9": { name: "ATIS Request", ack: false, cat: "wx" },
  "RA": { name: "METAR / Weather", ack: false, cat: "wx" },
  "5U": { name: "Weather Request", ack: false, cat: "wx" },
  "H1": { name: "Aircraft Health / Maint", ack: false, cat: "maint" },
  "H2": { name: "Weather / Position", ack: false, cat: "pos" },
  "80": { name: "Position / OOOI", ack: false, cat: "oooi" },
  "81": { name: "Position Report", ack: false, cat: "pos" },
  "83": { name: "Position / Weather", ack: false, cat: "pos" },
  "15": { name: "Position / ETA", ack: false, cat: "pos" },
  "16": { name: "OOOI / Position / Fuel", ack: false, cat: "oooi" },
  "1B": { name: "Cabin Door / Fuel", ack: false, cat: "oooi" },
  "1C": { name: "Cargo Door / Fuel", ack: false, cat: "oooi" },
  "21": { name: "Position Report", ack: false, cat: "pos" },
  "22": { name: "Position Report", ack: false, cat: "pos" },
  "30": { name: "Pushback / Dispatch", ack: false, cat: "oooi" },
  "33": { name: "Gate / Spot Assign", ack: false, cat: "oooi" },
  "34": { name: "Arrival / IN Time", ack: false, cat: "oooi" },
  "37": { name: "Door Open 1", ack: false, cat: "oooi" },
  "38": { name: "Door Open 2", ack: false, cat: "oooi" },
  "QQ": { name: "OOOI / Route Times", ack: false, cat: "oooi" },
  "44": { name: "In-Flight Progress", ack: false, cat: "pos" },
  "10": { name: "Departure / ETA", ack: false, cat: "oooi" },
  "12": { name: "Position Report", ack: false, cat: "pos" },
  "20": { name: "Crew / Dispatch", ack: false, cat: "oooi" },
  "4M": { name: "Cargo / Loadsheet", ack: false, cat: "oooi" },
  "54": { name: "Voice Contact Req", ack: false, cat: "other" },
  "C1": { name: "Uplink Dispatch", ack: false, cat: "other" },
};

function extractCallsignFromAcarsText(text) {
  if (!text) return null;
  const up = text.toUpperCase();
  const bad = /^(RWY|QNH|UTC|FOB|PDC|FL\d|BTEM|BTMAX|OPEN|ATIS)/;
  const check = (tok) => tok && /^[A-Z]{2,3}[0-9][A-Z0-9]{0,4}$/.test(tok) && !bad.test(tok);
  let m = up.match(/\bFLT\s+([A-Z0-9]{4,8})\b/);
  if (m && check(m[1])) return m[1];
  m = up.match(/\b([A-Z0-9]{4,8})\s+(?:CLRD\s+TO|CDA\s+RECEIVED|RCD\s+RECEIVED|CLEARANCE)\b/);
  if (m && check(m[1])) return m[1];
  m = up.match(/(?:^|\n)\s*([A-Z0-9]{4,8})-[A-Z]{4}-(?:GATE|SPOT|[A-Z]{4})/);
  if (m && check(m[1])) return m[1];
  return null;
}

function parseAcarsStructured(msg, payloadText) {
  const lbl = msg.label || "";
  const lblMeta = ACARS_LABELS[lbl] || null;
  let cat = lblMeta?.cat || "other";
  const chips = [];
  const summaryParts = [];
  const up = (payloadText || "").toUpperCase();
  const extractedFlight = msg.flight || extractCallsignFromAcarsText(payloadText);

  if (!up) return { cat, chips, summary: "", extractedFlight };

  const add = (key, val, tone, extra = {}) => {
    chips.push({ key, val, tone, ...extra });
    summaryParts.push(`${key} ${val}`);
  };

  // 1. Frequency Autotune (:;)
  if (lbl === ":;" && /^\d{6}$/.test(up.trim())) {
    const khz = parseInt(up.trim(), 10);
    if (khz >= 118000 && khz <= 137000) {
      add("📻 Tune", `${(khz / 1000).toFixed(3)} MHz`, "pos", { tuneHz: khz * 1000 });
      return { cat: "other", chips, summary: `Autotune ${(khz / 1000).toFixed(3)} MHz`, extractedFlight };
    }
  }

  // 2. PDC / DCL Digital Clearance (A3/A4/B3/B4)
  if (cat === "pdc" || /\b(CLRD TO|PDC \d|CDA RECEIVED|RCD RECEIVED|CLEARANCE CONFIRMED)\b/.test(up)) {
    cat = "pdc";
    const dest = up.match(/\bCLRD\s+TO\s+([A-Z]{4})\b/);
    const rwy = up.match(/\bOFF\s+([0-9]{2}[LRC]?)\b/);
    const sid = up.match(/\bVIA\s+([A-Z0-9]{3,8})\b/);
    const sq = up.match(/\bSQUAWK\s+([0-7]{4})\b/);
    const nextF = up.match(/\bNEXT\s+FREQ\s+([0-9]{3}\.[0-9]{2,3})\b/);
    const airF = up.match(/\bAIRBORNE\s+([0-9]{3}\.[0-9]{2,3})\b/);
    const initAlt = up.match(/\bINITIAL\s+ALT(?:ITUDE)?\s+([0-9]+\s*(?:M|FT|METERS)?)\b/);
    const fl = up.match(/\bFL\s*([0-9]{2,5}M?)\b/);
    const gate = up.match(/\bGATE\s+([A-Z0-9]{1,6})\b/);
    const typ = up.match(/\bTYP\/([A-Z0-9]{3,5})\b/);
    const atis = up.match(/\bATIS\s+([A-Z])\b/);
    if (dest) add("DEST", dest[1], "pdc");
    if (rwy) add("RWY", rwy[1], "pdc");
    if (sid) add("SID", sid[1], "pdc");
    if (sq) add("SQ", sq[1], "pdc");
    if (gate) add("GATE", gate[1], "oooi");
    if (typ) add("TYPE", typ[1], "oooi");
    if (initAlt) add("INIT", initAlt[1].replace(/\s+/g, ""), "pdc");
    if (fl) add("FL", fl[1], "pdc");
    if (nextF) add("NEXT", `${nextF[1]} MHz`, "wx", { tuneHz: Math.round(parseFloat(nextF[1]) * 1e6) });
    if (airF) add("DEP", `${airF[1]} MHz`, "wx", { tuneHz: Math.round(parseFloat(airF[1]) * 1e6) });
    if (atis) add("ATIS", atis[1], "wx");
    if (/CLEARANCE\s+CONFIRMED/.test(up)) add("STATUS", "CONFIRMED", "pdc");
    else if (/CDA\s+RECEIVED/.test(up)) add("STATUS", "CDA ACK", "pdc");
    else if (/RCD\s+RECEIVED/.test(up)) add("STATUS", "RCD PENDING", "pdc");
  }

  // 3. D-ATIS & METAR Weather (A9/RA/AD)
  if (cat === "wx" || /\b(ARR ATIS|DEP ATIS|METAR [A-Z]{4})\b/.test(up)) {
    cat = "wx";
    const atisHdr = up.match(/\b([A-Z]{4})\s+(ARR|DEP)?\s*ATIS\s+([A-Z])\b/);
    const metarHdr = up.match(/\bMETAR\s+([A-Z]{4})\s+([0-9]{6}Z)\b/);
    const rwy = up.match(/\b(?:LDG|DEP|EXP\s+ILS\s+APCH[\s\S]{0,20})?RWY\s+([0-9]{2}[LRC]?)\b/);
    const wind = up.match(/\b([0-9]{3}\/[0-9]{1,2}(?:MPS|KT)|[0-9]{5}(?:G[0-9]{2})?(?:MPS|KT))\b/);
    const qnh = up.match(/\b(?:QNH\s*|Q)([0-9]{4})(?:\s*HPA)?\b/);
    if (atisHdr) add("ATIS", `${atisHdr[1]} ${atisHdr[2] || ""} ${atisHdr[3]}`.replace(/\s+/g, " "), "wx");
    else if (metarHdr) add("METAR", `${metarHdr[1]} ${metarHdr[2]}`, "wx");
    if (rwy) add("RWY", rwy[1], "wx");
    if (wind) add("WIND", wind[1], "wx");
    if (qnh) add("QNH", `${qnh[1]} hPa`, "wx");
    if (/\bCAVOK\b/.test(up)) add("VIS", "CAVOK", "wx");
  }

  // 4. OOOI / Gate / Door / Fuel (16/1B/1C/30/33/34/37/38/QQ)
  if (cat === "oooi" || /\b(SPOT NO|FOB\s+[0-9]|CBDO|CGDO|OPEN1|OPEN2)\b/.test(up)) {
    if (cat === "other") cat = "oooi";
    const evMap = [
      [/^PUSH\b/m, "PUSHBACK"],
      [/^OUT\b/m, "OUT (GATE)"],
      [/^OFF\b/m, "OFF (TAKEOFF)"],
      [/^ON\b/m, "ON (LANDED)"],
      [/^IN\b/m, "IN (ARRIVED)"],
      [/\bCBDO\b/, "CABIN DOOR"],
      [/\bCGDO\b/, "CARGO DOOR"],
      [/\bOPEN1\b/, "DOOR 1 OPEN"],
      [/\bOPEN2\b/, "DOOR 2 OPEN"],
    ];
    for (const [re, name] of evMap) {
      if (re.test(up)) { add("EVENT", name, "oooi"); break; }
    }
    const spot = up.match(/\bSPOT\s*NO\s*[: ]+([A-Z0-9]{1,6})\b/);
    if (spot) add("SPOT", spot[1], "oooi");
    const des = up.match(/\bDES\s+([A-Z]{4})\b/);
    if (des) add("DEST", des[1], "oooi");
    const pair = up.match(/\b([A-Z]{4})([0-9]{4})([A-Z]{4})\b/);
    if (pair && pair[1] !== pair[3]) add("ROUTE", `${pair[1]}→${pair[3]}`, "oooi");
    const fob = up.match(/\bFOB\s+([0-9]{3,6})\b/);
    if (fob) add("FOB", `${fob[1]} kg`, "oooi");
  }

  // 5. Position & Route Reports (H2 / 16 / LAT-LON / ARINC N40384W073467)
  const latLon = up.match(/LAT\s*([NS])\s*([0-9]{1,2}\.[0-9]+)\s*,?\s*LON\s*([EW])\s*([0-9]{1,3}\.[0-9]+)/);
  if (latLon) {
    add("POS", `${latLon[2]}°${latLon[1]}, ${latLon[4]}°${latLon[3]}`, "pos");
  } else {
    const arincPos = up.match(/([NS])([0-9]{2})([0-9]{3})([EW])([0-9]{3})([0-9]{3})/);
    if (arincPos) {
      const lat = (parseInt(arincPos[2], 10) + parseInt(arincPos[3], 10) / 600).toFixed(2);
      const lon = (parseInt(arincPos[5], 10) + parseInt(arincPos[6], 10) / 600).toFixed(2);
      add("POS", `${lat}°${arincPos[1]}, ${lon}°${arincPos[4]}`, "pos");
      if (cat === "other") cat = "pos";
    }
  }
  const h2Route = up.match(/[0-9]{2}[A-Z][0-9]{2}([A-Z]{4})([A-Z]{4})[NS]/);
  if (h2Route) {
    add("ROUTE", `${h2Route[1]}→${h2Route[2]}`, "pos");
    if (cat === "other") cat = "pos";
  }

  // 6. Aircraft Health / Maintenance (H1)
  if (cat === "maint" || /\b(AHMBRK|BTEM1|BTMAX1)\b/.test(up)) {
    cat = "maint";
    if (/\bAHMBRK\b/.test(up)) add("SYS", "BRAKE TEMP", "maint");
    const bmax = up.match(/BTMAX1[^\n]*\n\s*([0-9.\s]+)/);
    if (bmax) {
      const vals = bmax[1].trim().split(/\s+/).slice(0, 4).join("/");
      if (vals) add("BTMAX", vals, "maint");
    }
  }

  return { cat, chips, summary: summaryParts.join(" · "), extractedFlight };
}

function parseAviationPayload(msg) {
  const raw = (msg.text || "").trim();
  const info = { isAck: false, labelDesc: "", route: null, cmd: "", payload: "", cat: "other", chips: [], summary: "", extractedFlight: msg.flight || null };
  const lblMeta = msg.label ? ACARS_LABELS[msg.label] : null;
  if (lblMeta) {
    info.labelDesc = lblMeta.name;
    info.isAck = lblMeta.ack;
    if (lblMeta.cat) info.cat = lblMeta.cat;
  }

  if (!raw) {
    info.isAck = true;
    return info;
  }

  if (raw.startsWith("{")) {
    let parsed = null;
    try { parsed = JSON.parse(raw); } catch (_) {}

    // Extract fields from parsed JSON or regex fallback (handles backend 220-char truncated JSON)
    const getStr = (re) => { const m = raw.match(re); return m ? m[1] : null; };
    const cmd = parsed?.cmd || getStr(/"cmd"\s*:\s*"([^"]+)"/) || "";
    const cr = parsed?.cr || getStr(/"cr"\s*:\s*"([^"]+)"/) || "";
    const frameType = parsed?.frame_type || getStr(/"frame_type"\s*:\s*"([^"]+)"/) || "";
    const srcAddr = parsed?.src?.addr || getStr(/"src"\s*:\s*\{[^}]*"addr"\s*:\s*"([^"]+)"/) || "";
    const srcType = parsed?.src?.type || getStr(/"src"\s*:\s*\{[^}]*"type"\s*:\s*"([^"]+)"/) || "";
    const srcStatus = parsed?.src?.status || getStr(/"src"\s*:\s*\{[^}]*"status"\s*:\s*"([^"]+)"/) || "";
    const dstAddr = parsed?.dst?.addr || getStr(/"dst"\s*:\s*\{[^}]*"addr"\s*:\s*"([^"]+)"/) || "";
    const dstType = parsed?.dst?.type || getStr(/"dst"\s*:\s*\{[^}]*"type"\s*:\s*"([^"]+)"/) || "";
    const acarsText = parsed?.acars?.msg_text ?? getStr(/"msg_text"\s*:\s*"([^"]*)"/);
    const acarsAck = parsed?.acars?.ack || getStr(/"ack"\s*:\s*"([^"]+)"/);

    if (srcAddr || dstAddr) {
      info.route = { srcAddr, srcType, srcStatus, dstAddr, dstType };
    }
    const parts = [];
    if (cmd) parts.push(cmd);
    if (frameType) parts.push(`${frameType}-Frame`);
    if (cr) parts.push(cr);
    if (acarsAck && !cmd) parts.push(`ACK ${acarsAck}`);
    info.cmd = parts.join(" · ");

    const isLinkCtrl = /^(Receive Ready|XID|RNR|SREJ|DM|UA|DISC|FRMR)$/i.test(cmd);
    if (acarsText && acarsText.trim()) {
      info.payload = acarsText.trim();
      info.isAck = false;
      Object.assign(info, parseAcarsStructured(msg, info.payload));
    } else if (isLinkCtrl || (parsed?.acars && !acarsText && (parsed.acars.label === "_d" || parsed.acars.label === "Q0"))) {
      info.isAck = true;
    } else if (parsed && !isLinkCtrl) {
      // Non-ACARS operational frame (CPDLC / X.25 / ADS-C): keep compact readable summary and do NOT hide as ACK
      info.isAck = false;
      info.payload = JSON.stringify(parsed.x25 || parsed.cpdlc || parsed.acars || parsed, null, 0).slice(0, 320);
    } else if (!isLinkCtrl && raw) {
      info.isAck = false;
      info.payload = raw.slice(0, 320);
    }
    return info;
  }

  info.payload = raw;
  Object.assign(info, parseAcarsStructured(msg, raw));
  return info;
}

function buildAviationCard(msg, preParsed = null) {
  const card = document.createElement("div");
  const protoLow = (msg.protocol || "ACARS").toLowerCase();
  const parsed = preParsed || parseAviationPayload(msg);
  const effFlight = msg.flight || parsed.extractedFlight || "";
  card.className = `msg-card av-card proto-${protoLow}` + (parsed.isAck ? " av-ack-card" : "");
  card.dataset.avId = msg.id || "";
  card.dataset.proto = msg.protocol || "ACARS";
  card.dataset.cat = parsed.cat || "other";
  card.dataset.ack = parsed.isAck ? "1" : "0";
  card.dataset.search = `${effFlight} ${msg.tail || ""} ${msg.label || ""} ${(msg.freq_hz / 1e6).toFixed(3)} ${msg.channel_id || ""} ${parsed.labelDesc} ${parsed.cmd} ${parsed.summary} ${parsed.payload} ${msg.text || ""}`.toLowerCase();

  const ts = fmtTime(msg.timestamp);
  const fltDisplay = effFlight ? fmtFlightCode(effFlight) : "";
  const sigStr = typeof msg.signal_db === "number" ? `${msg.signal_db.toFixed(1)} dB` : "";
  const lblHtml = msg.label
    ? `<span class="av-lbl-badge ${parsed.isAck ? "ack" : ""}">${escapeHtml(msg.label)}${parsed.labelDesc ? " · " + escapeHtml(parsed.labelDesc) : ""}</span>`
    : (parsed.cmd ? `<span class="av-lbl-badge ack">${escapeHtml(parsed.cmd.split(" · ")[0])}</span>` : "");

  let routeHtml = "";
  if (parsed.route) {
    const r = parsed.route;
    const srcIcon = r.srcType.toLowerCase().includes("ground") ? "📡" : "✈";
    const dstIcon = r.dstType.toLowerCase().includes("ground") ? "📡" : "✈";
    const stCls = r.srcStatus.toLowerCase().includes("ground") ? "gnd" : "air";
    const stHtml = r.srcStatus ? `<span class="av-status ${stCls}">${escapeHtml(r.srcStatus)}</span>` : "";
    routeHtml = `<div class="av-route">
      <span class="av-node">${srcIcon} ${escapeHtml(r.srcAddr || "?")} ${stHtml}</span>
      <span class="av-arrow">→</span>
      <span class="av-node">${dstIcon} ${escapeHtml(r.dstAddr || "?")}</span>
      ${parsed.cmd ? `<span class="av-cmd-pill">${escapeHtml(parsed.cmd)}</span>` : ""}
    </div>`;
  }

  let decodedHtml = "";
  if (parsed.chips && parsed.chips.length > 0) {
    decodedHtml = `<div class="av-decoded">${parsed.chips.map((c) => {
      const tuneAttr = c.tuneHz ? ` data-tune-hz="${c.tuneHz}" title="Click to tune ${(c.tuneHz / 1e6).toFixed(3)} MHz"` : "";
      const clickCls = c.tuneHz ? " clickable" : "";
      return `<span class="av-chip tone-${c.tone || "other"}${clickCls}"${tuneAttr}><span class="av-k">${escapeHtml(c.key)}</span><span class="av-v">${escapeHtml(c.val)}</span></span>`;
    }).join("")}</div>`;
  }

  const payloadHtml = parsed.payload
    ? `<div class="av-payload">${escapeHtml(parsed.payload)}</div>`
    : (!routeHtml ? `<div class="mono-dim" style="font-size:11.5px;margin-top:5px">${escapeHtml(parsed.labelDesc || "No text payload (link control / ACK)")}</div>` : "");

  card.innerHTML = `
    <div class="msg-head">
      <div class="msg-meta" style="flex:1;flex-wrap:wrap">
        <span class="av-proto ${protoLow}">${escapeHtml(msg.protocol)}</span>
        ${fltDisplay ? `<span class="av-flight-badge clickable" data-flt="${escapeHtml(effFlight)}" title="Open in Flights">${escapeHtml(fltDisplay)}</span>` : ""}
        ${msg.tail ? `<span class="av-tail-badge">${escapeHtml(msg.tail)}</span>` : ""}
        ${lblHtml}
        <span>${(msg.freq_hz / 1e6).toFixed(3)} MHz</span>
        <span class="ts-cell" data-ts="${escapeHtml(msg.timestamp || "")}">${escapeHtml(ts)}</span>
        ${sigStr ? `<span class="av-sig">${sigStr}</span>` : ""}
      </div>
    </div>
    ${routeHtml}
    ${decodedHtml}
    ${payloadHtml}
  `;
  const fltBadge = card.querySelector(".av-flight-badge[data-flt]");
  if (fltBadge) {
    fltBadge.onclick = () => {
      const f = fltBadge.dataset.flt;
      const inp = document.getElementById("flt-search");
      if (inp) {
        inp.value = f;
        state.fltFilter = f.toLowerCase();
        if (state.fltDbMode) loadFlightDbHistory(true);
        else renderFlightBoard(true);
      }
      document.querySelector('.feed-tab[data-tab="flights"]')?.click();
    };
  }
  card.querySelectorAll(".av-chip[data-tune-hz]").forEach((ch) => {
    ch.onclick = () => {
      const hz = parseInt(ch.dataset.tuneHz, 10);
      if (Number.isFinite(hz) && state.activeDeviceId) tuneTo(state.activeDeviceId, hz, "am");
    };
  });
  return card;
}

function cardMatchesAviationFilter(el) {
  const proto = document.querySelector(".av-proto-btn.active")?.dataset.proto || "all";
  const cat = document.querySelector(".av-cat-btn.active")?.dataset.cat || "all";
  const hideAck = !!document.getElementById("av-hide-ack")?.checked;
  const q = (document.getElementById("av-search")?.value || "").trim().toLowerCase();
  const okProto = proto === "all" || el.dataset.proto === proto;
  const okCat = cat === "all" || el.dataset.cat === cat;
  // When user is actively searching full text, don't hide matched ACK/link frames
  const okAck = !hideAck || !!q || el.dataset.ack !== "1";
  const terms = q ? q.split(/\s+/).filter(Boolean) : [];
  const hay = el.dataset.search || "";
  const okQ = terms.length === 0 || terms.every((t) => hay.includes(t));
  return okProto && okCat && okAck && okQ;
}

function applyAviationFilter() {
  const list = document.getElementById("aviation-list");
  if (!list) return;
  for (const el of list.children) {
    if (!el.classList.contains("av-card")) continue;
    el.style.display = cardMatchesAviationFilter(el) ? "" : "none";
  }
}

function buildAviationQueryParams(extra = {}) {
  const params = new URLSearchParams({ limit: "150", ...extra });
  const proto = document.querySelector(".av-proto-btn.active")?.dataset.proto || "all";
  const rangeSecs = parseInt(document.getElementById("av-range-filter")?.value || "0", 10);
  const q = (document.getElementById("av-search")?.value || "").trim();
  if (proto !== "all") params.set("protocol", proto);
  if (rangeSecs > 0) params.set("since_secs", String(rangeSecs));
  if (q) params.set("q", q);
  return params;
}

async function reloadAviationByFilter() {
  const seq = ++state.avReqSeq;
  state.avLoadingMore = true;
  try {
    const params = buildAviationQueryParams();
    const res = await fetch(`/api/aviation?${params.toString()}`);
    if (seq !== state.avReqSeq || !res.ok) return;
    const total = readTotalHeader(res, null);
    const rows = await res.json();
    if (seq !== state.avReqSeq) return;
    state.avTotal = total;
    state.avOldestTs = null;
    state.avReachedEnd = false;
    const list = document.getElementById("aviation-list");
    list.innerHTML = "";
    state.counts.av = 0;
    if (Array.isArray(rows) && rows.length > 0) {
      for (const msg of rows) {
        if (isOlderIso(msg.timestamp, state.avOldestTs)) state.avOldestTs = msg.timestamp;
        if (msg.id && list.querySelector(`.av-card[data-av-id="${CSS.escape(msg.id)}"]`)) continue;
        state.counts.av++;
        const card = buildAviationCard(msg);
        if (!cardMatchesAviationFilter(card)) card.style.display = "none";
        list.appendChild(card);
      }
      if (rows.length < 150) state.avReachedEnd = true;
    } else {
      state.avReachedEnd = true;
      list.innerHTML = `<div class="empty-hint">${escapeHtml(window.t("empty_av"))}</div>`;
    }
    document.getElementById("cnt-av").textContent = (total !== null ? total : state.counts.av).toLocaleString();
    updateDbStatusLabel("av-db-status", state.counts.av, total, state.avReachedEnd);
  } catch (_) {}
  finally {
    if (seq === state.avReqSeq) state.avLoadingMore = false;
  }
}

async function loadMoreAviation() {
  if (state.avLoadingMore || state.avReachedEnd || !state.avOldestTs) return;
  const seq = state.avReqSeq;
  state.avLoadingMore = true;
  try {
    const params = buildAviationQueryParams({ before_ts: state.avOldestTs });
    const res = await fetch(`/api/aviation?${params.toString()}`);
    if (seq !== state.avReqSeq || !res.ok) return;
    const total = readTotalHeader(res, state.avTotal);
    const rows = await res.json();
    if (seq !== state.avReqSeq) return;
    state.avTotal = total;
    if (!Array.isArray(rows) || rows.length === 0) {
      state.avReachedEnd = true;
      updateDbStatusLabel("av-db-status", state.counts.av, state.avTotal, true);
      return;
    }
    const list = document.getElementById("aviation-list");
    for (const msg of rows) {
      if (isOlderIso(msg.timestamp, state.avOldestTs)) state.avOldestTs = msg.timestamp;
      if (msg.id && list.querySelector(`.av-card[data-av-id="${CSS.escape(msg.id)}"]`)) continue;
      state.counts.av++;
      const card = buildAviationCard(msg);
      if (!cardMatchesAviationFilter(card)) card.style.display = "none";
      list.appendChild(card);
    }
    if (rows.length < 150) state.avReachedEnd = true;
    document.getElementById("cnt-av").textContent = (state.avTotal !== null ? state.avTotal : state.counts.av).toLocaleString();
    updateDbStatusLabel("av-db-status", state.counts.av, state.avTotal, state.avReachedEnd);
  } catch (_) {}
  finally {
    if (seq === state.avReqSeq) state.avLoadingMore = false;
  }
}

document.getElementById("tab-aviation")?.addEventListener("scroll", (e) => {
  const el = e.currentTarget;
  if (el.scrollTop + el.clientHeight >= el.scrollHeight - 220) {
    loadMoreAviation();
  }
}, { passive: true });

document.querySelectorAll(".av-proto-btn").forEach((b) => {
  b.onclick = () => {
    document.querySelectorAll(".av-proto-btn").forEach((x) => x.classList.remove("active"));
    b.classList.add("active");
    reloadAviationByFilter();
  };
});
document.querySelectorAll(".av-cat-btn").forEach((b) => {
  b.onclick = () => {
    document.querySelectorAll(".av-cat-btn").forEach((x) => x.classList.remove("active"));
    b.classList.add("active");
    applyAviationFilter();
  };
});
(() => {
  const cb = document.getElementById("av-hide-ack");
  if (cb) {
    const saved = localStorage.getItem("oaw_av_hide_ack");
    cb.checked = saved === null ? true : saved === "1";
    cb.addEventListener("change", () => {
      localStorage.setItem("oaw_av_hide_ack", cb.checked ? "1" : "0");
      applyAviationFilter();
    });
  }
})();
let _avSearchTimer = 0;
document.getElementById("av-range-filter")?.addEventListener("change", reloadAviationByFilter);
document.getElementById("av-search")?.addEventListener("input", () => {
  clearTimeout(_avSearchTimer);
  _avSearchTimer = setTimeout(reloadAviationByFilter, 260);
});

let _vdl2StatsFetchTimer = 0;
function renderVdl2Stats(s) {
  const bar = document.getElementById("vdl2-stats-bar");
  if (!bar) return;
  const total = Number(s?.total_frames || 0);
  if (total <= 0) {
    bar.classList.add("hidden");
    return;
  }
  const tracked = Number(s.seq_tracked_frames || 0);
  const missed = Number(s.seq_missed_frames || 0);
  const denom = tracked + missed;
  const lossPct = denom > 0 ? (missed / denom) * 100 : 0;
  const lossCls = lossPct < 2 ? "v-ok" : lossPct < 8 ? "v-warn" : "v-bad";
  const fecFrames = Number(s.fec_corrected_frames || 0);
  const fecPct = (fecFrames / total) * 100;
  const fecCls = fecPct < 15 ? "v-ok" : fecPct < 40 ? "v-warn" : "v-bad";
  const snrStr = typeof s.avg_snr_db === "number" ? `${s.avg_snr_db >= 0 ? "+" : ""}${s.avg_snr_db.toFixed(1)} dB` : "--";
  const skewStr = typeof s.avg_freq_skew_hz === "number" ? `${s.avg_freq_skew_hz >= 0 ? "+" : ""}${Math.round(s.avg_freq_skew_hz)} Hz` : "--";
  bar.innerHTML = `
    <span class="av-proto vdl2">VDL2</span>
    <span class="v-stat"><span class="v-k">Frames</span><span>${total}</span></span>
    <span class="v-stat" title="AVLC I-Frame 0..7 sequence-gap packet loss"><span class="v-k">Seq Loss</span><span class="${lossCls}">${denom > 0 ? lossPct.toFixed(1) + "%" : "0.0%"}</span><span class="v-k">(${missed}/${denom})</span></span>
    <span class="v-stat" title="Frames repaired by Reed-Solomon FEC / header bit fix"><span class="v-k">FEC Fix</span><span class="${fecCls}">${fecPct.toFixed(1)}%</span><span class="v-k">(${fecFrames} · ${s.total_fec_octets || 0}B)</span></span>
    <span class="v-stat"><span class="v-k">SNR</span><span>${snrStr}</span></span>
    <span class="v-stat"><span class="v-k">Skew</span><span>${skewStr}</span></span>
  `;
  bar.classList.remove("hidden");
}

function scheduleVdl2StatsRefresh() {
  if (_vdl2StatsFetchTimer) return;
  _vdl2StatsFetchTimer = setTimeout(async () => {
    _vdl2StatsFetchTimer = 0;
    try {
      const r = await fetch("/api/vdl2/stats");
      if (r.ok) renderVdl2Stats(await r.json());
    } catch (_) {}
  }, 1500);
}

function prependAviation(msg, bulk = false) {
  const list = document.getElementById("aviation-list");
  if (msg.id && list.querySelector(`.av-card[data-av-id="${CSS.escape(msg.id)}"]`)) return;
  if (isOlderIso(msg.timestamp, state.avOldestTs)) state.avOldestTs = msg.timestamp;
  const parsed = parseAviationPayload(msg);
  const card = buildAviationCard(msg, parsed);
  const visible = bulk || cardMatchesAviationFilter(card);
  if (!bulk && !visible) {
    // Still update flight tracker below, but do not pollute filtered DOM or inflate counts
  } else {
    if (visible) list.querySelector(".empty-hint")?.remove();
    if (!bulk && msg.protocol === "VDL2") scheduleVdl2StatsRefresh();
    state.counts.av++;
    if (!bulk && visible && state.avTotal !== null) state.avTotal++;
    const evicted = prependPreservingScroll(list, card, 2000);
    if (evicted > 0) state.counts.av = Math.max(0, state.counts.av - evicted);
    document.getElementById("cnt-av").textContent = (state.avTotal !== null ? state.avTotal : state.counts.av).toLocaleString();
    updateDbStatusLabel("av-db-status", state.counts.av, state.avTotal, state.avReachedEnd);
  }
  const effFlight = msg.flight || parsed.extractedFlight;
  if (effFlight && !parsed.isAck) {
    const summaryText = parsed.summary
      ? `[${msg.protocol}${msg.label ? " " + msg.label : ""}] ${parsed.summary}`
      : `[${msg.protocol}] ${msg.text}`;
    const avEntry = {
      id: msg.id,
      flight: effFlight,
      channel_name: msg.protocol || "ACARS",
      freq_hz: msg.freq_hz,
      timestamp: msg.timestamp,
      duration_secs: 0,
      text: summaryText,
      audio_url: null,
    };
    if (!state.aviationMsgs.some((x) => x.id === avEntry.id)) {
      state.aviationMsgs.push(avEntry);
      if (state.aviationMsgs.length > 300) state.aviationMsgs.shift();
    }
    updateFlightTracker(avEntry, bulk);
  }
}

const recAudioEl = document.getElementById("rec-audio");
if (recAudioEl) {
  recAudioEl.addEventListener("play", () => {
    state.replayPending = false;
    state.livePausedByReplay = true;
    syncAudioBtnUi();
  });
  const resumeLive = () => {
    if (state.replayPending) return;
    state.livePausedByReplay = false;
    syncAudioBtnUi();
  };
  recAudioEl.addEventListener("pause", resumeLive);
  recAudioEl.addEventListener("ended", resumeLive);
  recAudioEl.addEventListener("error", () => {
    state.replayPending = false;
    state.livePausedByReplay = false;
    syncAudioBtnUi();
  });
}

window.playRecording = (url, label, seekSecs = 0) => {
  const ctx = ensureAudioGraph();
  if (ctx.state === "suspended") ctx.resume();
  const bar = document.getElementById("mini-player");
  bar.classList.remove("hidden");
  document.getElementById("rec-now-playing").textContent = "▶ " + label;
  const audio = document.getElementById("rec-audio");
  const seq = ++state.replaySeq;
  audio.onloadedmetadata = null;
  state.replayPending = true;
  state.livePausedByReplay = true;
  syncAudioBtnUi();
  audio.pause();
  const onFail = (err) => {
    if (seq !== state.replaySeq || err?.name === "AbortError") return;
    state.replayPending = false;
    state.livePausedByReplay = false;
    syncAudioBtnUi();
  };
  if (seekSecs > 0.2) {
    audio.onloadedmetadata = () => {
      if (seq !== state.replaySeq) return;
      audio.onloadedmetadata = null;
      const dur = Number.isFinite(audio.duration) ? audio.duration : seekSecs + 1;
      audio.currentTime = Math.min(seekSecs, Math.max(0, dur - 0.3));
      audio.play().catch(onFail);
    };
  }
  audio.src = url;
  if (seekSecs <= 0.2) {
    audio.play().catch(onFail);
  }
};
document.getElementById("btn-close-player").onclick = () => {
  stopRecAudio();
  document.getElementById("mini-player").classList.add("hidden");
};

// ===== Multi-Track NLE / DAW Timeline Renderer =====
const TRACK_COLORS = ["#f59e0b", "#10b981", "#38bdf8", "#a78bfa", "#fb7185", "#fb923c", "#2dd4bf", "#facc15"];

async function loadTimelineHistory(secs) {
  try {
    const trs = await fetch(`/api/transcripts?since_secs=${secs}&limit=4000`).then((r) => r.json());
    const seen = new Set(state.transcripts.map((x) => x.id));
    for (const tr of trs) {
      if (!isNoise(tr.text) && !seen.has(tr.id)) {
        state.transcripts.push(tr);
        seen.add(tr.id);
        if (tr.flight) updateFlightTracker(tr, true);
      }
    }
    state.transcripts.sort((a, b) => new Date(a.timestamp) - new Date(b.timestamp));
    renderTimeline();
    renderFlightBoard();
  } catch {}
}

async function loadOlderTimelineChunk() {
  const now = Date.now();
  if (state.tlLoadingMore || now - state.tlLastLoadMs < 500) return;

  const canExpand = state.tlWindowSecs + state.tlExtraPastSecs < 21600;
  const canFetch = !state.tlReachedStart;
  if (!canExpand && !canFetch) return;

  state.tlLastLoadMs = now;
  const scroller = document.querySelector(".tl-scroll-x");
  const prevScrollW = scroller ? scroller.scrollWidth : 0;
  const prevScrollL = scroller ? scroller.scrollLeft : 0;

  // Expand visible past canvas smoothly (up to 6 hours) with cooldown so rapid trackpad swipes never thrash DOM
  const stepBack = Math.max(state.tlWindowSecs, 300);
  if (canExpand) {
    const prevExtra = state.tlExtraPastSecs;
    state.tlExtraPastSecs = Math.min(21600 - state.tlWindowSecs, state.tlExtraPastSecs + stepBack);
    renderTimeline();
    if (scroller) {
      const deltaW = scroller.scrollWidth - prevScrollW;
      if (deltaW > 0) {
        state.tlProgrammaticScroll = true;
        scroller.scrollLeft = prevScrollL + deltaW;
        state.tlLastRenderScrollL = scroller.scrollLeft;
        requestAnimationFrame(() => { state.tlProgrammaticScroll = false; });
      } else {
        // Visual width cap reached; revert unnecessary compression
        state.tlExtraPastSecs = prevExtra;
      }
    }
  }

  if (!canFetch) return;
  let oldestTs = null, oldestMs = Infinity;
  for (const tr of state.transcripts) {
    const ms = Date.parse(tr.timestamp);
    if (!Number.isNaN(ms) && ms < oldestMs) { oldestMs = ms; oldestTs = tr.timestamp; }
  }
  if (!oldestTs) return;

  state.tlLoadingMore = true;
  try {
    const older = await fetch(`/api/transcripts?before_ts=${encodeURIComponent(oldestTs)}&limit=400`).then((r) => r.json());
    if (!older || older.length === 0) {
      state.tlReachedStart = true;
      return;
    }
    const seen = new Set(state.transcripts.map((x) => x.id));
    let added = 0;
    for (const tr of older) {
      if (!isNoise(tr.text) && !seen.has(tr.id)) {
        state.transcripts.push(tr);
        seen.add(tr.id);
        if (tr.flight) updateFlightTracker(tr, true);
        added++;
      }
    }
    if (added > 0) {
      state.transcripts.sort((a, b) => new Date(a.timestamp) - new Date(b.timestamp));
      // Keep the oldest 4000 around the user's backward scroll cursor so `before_ts` always advances!
      if (state.transcripts.length > 4000) {
        state.transcripts.length = 4000;
      }
      renderFlightBoard();
      renderTimeline();
    } else if (older.length < 400) {
      state.tlReachedStart = true;
    }
  } catch {
  } finally {
    state.tlLoadingMore = false;
  }
}

document.querySelectorAll(".tl-win-btn").forEach((b) => {
  b.onclick = () => {
    document.querySelectorAll(".tl-win-btn").forEach((x) => x.classList.remove("active"));
    b.classList.add("active");
    state.tlWindowSecs = parseInt(b.dataset.secs, 10) || 300;
    state.tlExtraPastSecs = 0;
    state.tlReachedStart = false;
    state.tlAutoFollow = true;
    state.tlPausedAtMs = null;
    const followBtn = document.getElementById("btn-tl-follow");
    if (followBtn) { followBtn.textContent = "● " + window.t("tl_auto"); followBtn.classList.remove("rewound"); }
    renderTimeline();
    loadTimelineHistory(state.tlWindowSecs);
  };
});

// DAW-style drag-to-pan + automatic dynamic history loading when scrolling/dragging left
(() => {
  const scroller = document.querySelector(".tl-scroll-x");
  if (!scroller) return;
  let dragging = false, startX = 0, startL = 0;
  scroller.addEventListener("mousedown", (e) => {
    if (e.target.closest(".tl-clip") || e.target.closest(".tl-track-head")) return;
    dragging = true; startX = e.clientX; startL = scroller.scrollLeft;
    scroller.style.cursor = "grabbing";
  });
  const scheduleScrollSync = () => {
    if (state.tlScrollRaf) return;
    state.tlScrollRaf = requestAnimationFrame(() => {
      state.tlScrollRaf = 0;
      if (state.tlProgrammaticScroll) return;
      if (scroller.scrollLeft < 180 && !state.tlAutoFollow) {
        loadOlderTimelineChunk();
      } else if (state.tlLastRenderScrollL >= 0 && Math.abs(scroller.scrollLeft - state.tlLastRenderScrollL) > 500) {
        renderTimeline();
      }
    });
  };
  window.addEventListener("mousemove", (e) => {
    if (!dragging) return;
    const dx = e.clientX - startX;
    if (dx > 8 && state.tlAutoFollow) {
      state.tlAutoFollow = false;
      state.tlPausedAtMs = Date.now();
      const btn = document.getElementById("btn-tl-follow");
      if (btn) { btn.textContent = "⏸ " + window.t("tl_paused"); btn.classList.add("rewound"); }
    }
    scroller.scrollLeft = startL - dx;
    scheduleScrollSync();
  });
  window.addEventListener("mouseup", () => {
    if (!dragging) return;
    dragging = false;
    scroller.style.cursor = "";
  });
  scroller.addEventListener("wheel", (e) => {
    const horiz = Math.abs(e.deltaX) > Math.abs(e.deltaY) ? e.deltaX : (e.shiftKey ? e.deltaY : 0);
    if (horiz === 0) return;
    e.preventDefault();
    if (horiz < 0 && state.tlAutoFollow) {
      state.tlAutoFollow = false;
      state.tlPausedAtMs = Date.now();
      const btn = document.getElementById("btn-tl-follow");
      if (btn) { btn.textContent = "⏸ " + window.t("tl_paused"); btn.classList.add("rewound"); }
    }
    scroller.scrollLeft += horiz;
    scheduleScrollSync();
  }, { passive: false });
  scroller.addEventListener("scroll", () => {
    if (state.tlProgrammaticScroll) return;
    scheduleScrollSync();
  });
})();

document.getElementById("btn-tl-follow").onclick = () => {
  state.tlAutoFollow = !state.tlAutoFollow;
  state.tlPausedAtMs = state.tlAutoFollow ? null : Date.now();
  if (state.tlAutoFollow) {
    state.tlExtraPastSecs = 0;
    state.tlReachedStart = false;
    // Free historical timeline RAM and re-sync latest clips when snapping back to live AUTO mode
    if (state.transcripts.length > 600) {
      state.transcripts = state.transcripts.slice(-600);
    }
    loadTimelineHistory(state.tlWindowSecs);
  }
  const btn = document.getElementById("btn-tl-follow");
  btn.textContent = state.tlAutoFollow ? "● " + window.t("tl_auto") : "⏸ " + window.t("tl_paused");
  btn.classList.toggle("rewound", !state.tlAutoFollow);
  if (state.tlAutoFollow) renderTimeline();
};

function toggleBookmark(id) {
  const nowBm = !state.bookmarks.has(id);
  if (nowBm) state.bookmarks.add(id);
  else state.bookmarks.delete(id);
  localStorage.setItem("oaw_bookmarks", JSON.stringify(Array.from(state.bookmarks)));
  fetch(`/api/transcripts/${encodeURIComponent(id)}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ bookmarked: nowBm }),
  }).catch(() => {});
}

function showInspector(tr, autoPlay) {
  state.tlSelectedId = tr.id;
  const metaEl = document.getElementById("tl-insp-meta");
  const textEl = document.getElementById("tl-insp-text");
  const playBtn = document.getElementById("tl-insp-play");
  const starBtn = document.getElementById("tl-insp-star");
  const editBtn = document.getElementById("tl-insp-edit");
  const copyBtn = document.getElementById("tl-insp-copy");
  const dlBtn = document.getElementById("tl-insp-dl");
  if (!metaEl || !textEl || !playBtn) return;
  const ts = fmtTime(tr.timestamp);
  const flts = splitFlights(tr.flight).map(fmtFlightCode);
  const fltTag = flts.length ? `✈ ${flts.join(" · ")} · ` : "";
  metaEl.textContent = `${fltTag}${tr.channel_name} · ${(tr.freq_hz / 1e6).toFixed(3)} MHz · ${ts} · ${(Number(tr.duration_secs) || 0).toFixed(1)}s`;
  textEl.innerHTML = renderDialogueHtml(tr.text);
  if (editBtn) {
    editBtn.classList.remove("hidden");
    editBtn.onclick = () => openEditTranscriptModal(tr);
  }
  if (starBtn) {
    starBtn.classList.remove("hidden");
    const syncStar = () => { starBtn.textContent = state.bookmarks.has(tr.id) ? "★" : "☆"; };
    syncStar();
    starBtn.onclick = () => { toggleBookmark(tr.id); syncStar(); };
  }
  if (copyBtn) {
    copyBtn.classList.remove("hidden");
    copyBtn.onclick = () => {
      const line = `[${ts} ${tr.channel_name}${tr.flight ? " " + tr.flight : ""}] ${tr.text}`;
      navigator.clipboard?.writeText(line).catch(() => {});
      copyBtn.textContent = "✓";
      setTimeout(() => { copyBtn.textContent = "📋"; }, 1200);
    };
  }
  if (tr.audio_url) {
    playBtn.classList.remove("hidden");
    playBtn.onclick = () => window.playRecording(tr.audio_url, tr.channel_name);
    if (dlBtn) {
      dlBtn.classList.remove("hidden");
      dlBtn.href = tr.audio_url;
    }
    if (autoPlay) window.playRecording(tr.audio_url, tr.channel_name);
  } else {
    playBtn.classList.add("hidden");
    if (dlBtn) dlBtn.classList.add("hidden");
  }
}

function renderTimeline() {
  const tabEl = document.getElementById("tab-timeline");
  if (tabEl && !tabEl.classList.contains("active")) return;
  const tracksEl = document.getElementById("tl-tracks");
  const rulerEl = document.getElementById("tl-ruler");
  if (!tracksEl || !rulerEl) return;

  // Clock-skew-proof timeline anchor: if client/server clocks differ or no clip arrived in the last few seconds,
  // anchor relative to server time so clips never disappear off-screen.
  let maxTrMs = 0;
  for (const tr of state.transcripts) {
    const t = new Date(tr.timestamp).getTime();
    if (t > maxTrMs) maxTrMs = t;
  }
  const clientNow = state.tlAutoFollow || !state.tlPausedAtMs ? Date.now() : state.tlPausedAtMs;
  const nowMs = maxTrMs > 0 && Math.abs(clientNow - maxTrMs) > 15_000 ? maxTrMs + 2000 : clientNow;
  const totalSpanSecs = state.tlWindowSecs + state.tlExtraPastSecs;
  const winMs = totalSpanSecs * 1000;
  const startMs = nowMs - winMs;
  const scroller = document.querySelector(".tl-scroll-x");
  const headW = window.innerWidth <= 640 ? 86 : 140;
  const visibleScrollerW = Math.min(scroller ? scroller.clientWidth : 800, window.innerWidth);
  const baseW = Math.max(260, visibleScrollerW - headW);
  // Expand scrollable DAW canvas smoothly for multi-hour views + dynamically loaded past chunks (bounded, zero feedback loop!)
  const zoomFactor = state.tlWindowSecs >= 21600 ? 6 : state.tlWindowSecs >= 7200 ? 3.5 : state.tlWindowSecs >= 1800 ? 2 : 1;
  const extraRatio = Math.min(8, totalSpanSecs / Math.max(1, state.tlWindowSecs));
  const laneWidthPx = Math.min(16000, Math.round(baseW * zoomFactor * extraRatio));
  const containerEl = document.querySelector(".tl-container");
  if (containerEl) {
    containerEl.style.width = (laneWidthPx + headW) + "px";
    containerEl.style.minWidth = "";
  }

  // Render time ruler ticks
  rulerEl.innerHTML = "";
  const numTicks = Math.min(60, Math.max(6, Math.round(6 * zoomFactor * extraRatio)));
  for (let i = 0; i < numTicks; i++) {
    const frac = i / numTicks;
    const tMs = startMs + frac * winMs;
    const tick = document.createElement("div");
    tick.className = "tl-tick";
    tick.style.left = (frac * 100) + "%";
    tick.textContent = fmtTime(tMs);
    rulerEl.appendChild(tick);
  }

  // Keep stable track ordering (pinned channels in config order, no jarring row jumping!)
  const trackMap = new Map();
  for (const ch of state.channels) {
    if (ch.stt_enabled) {
      trackMap.set(ch.id, { id: ch.id, name: ch.name, freq_hz: ch.freq_hz, device_id: ch.device_id });
    }
  }
  for (const tr of state.transcripts) {
    if (!trackMap.has(tr.channel_id)) {
      trackMap.set(tr.channel_id, {
        id: tr.channel_id,
        name: tr.channel_name,
        freq_hz: tr.freq_hz,
        device_id: state.activeDeviceId,
      });
    }
  }

  // Horizontal viewport virtualization bounds (render only visible clips +/- 1400px overscan -> <2ms even at 4000 clips!)
  const curScrollL = state.tlAutoFollow
    ? Math.max(0, laneWidthPx + headW - visibleScrollerW)
    : (scroller ? scroller.scrollLeft : 0);
  state.tlLastRenderScrollL = curScrollL;
  const viewMinPx = curScrollL - headW - 1400;
  const viewMaxPx = curScrollL + visibleScrollerW + 1400;

  const frag = document.createDocumentFragment();
  let colorIdx = 0;
  for (const trk of trackMap.values()) {
    const color = TRACK_COLORS[colorIdx % TRACK_COLORS.length];
    colorIdx++;

    // Gather visible clips sorted chronologically
    const visible = [];
    for (const tr of state.transcripts) {
      if (tr.channel_id !== trk.id) continue;
      const endMs = new Date(tr.timestamp).getTime();
      const durMs = Math.max(2000, (tr.duration_secs || 2) * 1000);
      const clipStartMs = endMs - durMs;
      if (endMs < startMs || clipStartMs > nowMs + 5000) continue;

      const leftPx = Math.max(0, ((clipStartMs - startMs) / winMs) * laneWidthPx);
      const rawW = (durMs / winMs) * laneWidthPx;
      const desiredW = Math.min(300, Math.max(120, rawW));
      visible.push({ tr, endMs, leftPx, widthPx: desiredW });
    }
    visible.sort((a, b) => a.leftPx - b.leftPx);

    // Strictly non-overlapping single-row layout: never allow clip i to overlap clip i+1!
    for (let i = 0; i < visible.length; i++) {
      const cur = visible[i];
      if (i > 0) {
        const prev = visible[i - 1];
        const minLeft = prev.leftPx + prev.widthPx + 4;
        if (cur.leftPx < minLeft) cur.leftPx = minLeft;
      }
      const nextLeft = i + 1 < visible.length ? visible[i + 1].leftPx : laneWidthPx - 8;
      const avail = nextLeft - cur.leftPx - 4;
      if (avail >= 28) {
        cur.widthPx = Math.min(cur.widthPx, avail);
      } else if (i + 1 < visible.length) {
        cur.widthPx = 28;
      } else {
        cur.widthPx = Math.max(28, Math.min(cur.widthPx, laneWidthPx - cur.leftPx - 8));
      }
    }

    const row = document.createElement("div");
    row.className = "tl-row";
    row.style.setProperty("--track-color", color);

    const head = document.createElement("div");
    head.className = "tl-track-head";
    head.onclick = () => tuneTo(trk.device_id, trk.freq_hz, "am");
    const nm = document.createElement("div");
    nm.className = "tl-track-name";
    nm.textContent = trk.name;
    const fr = document.createElement("div");
    fr.className = "tl-track-freq";
    fr.textContent = `${(trk.freq_hz / 1e6).toFixed(3)} MHz`;
    head.append(nm, fr);

    const lane = document.createElement("div");
    lane.className = "tl-lane";
    const playhead = document.createElement("div");
    playhead.className = "tl-playhead";
    lane.appendChild(playhead);

    for (const item of visible) {
      const { tr, endMs, leftPx, widthPx } = item;
      if (leftPx + widthPx < viewMinPx || leftPx > viewMaxPx) continue;
      const clip = document.createElement("div");
      clip.className = "tl-clip" + (state.tlSelectedId === tr.id ? " selected" : "");
      clip.style.left = leftPx + "px";
      clip.style.width = widthPx + "px";
      clip.addEventListener("mouseenter", () => showInspector(tr, false));
      clip.addEventListener("click", () => {
        showInspector(tr, true);
        renderTimeline();
      });

      const meta = document.createElement("div");
      meta.className = "tl-clip-meta";
      const tSpan = document.createElement("span");
      const flts = splitFlights(tr.flight).map(fmtFlightCode);
      tSpan.textContent = flts.length ? `✈ ${flts.join(" / ")}` : fmtTime(endMs);
      if (flts.length) tSpan.style.color = "#fbbf24";
      const dSpan = document.createElement("span");
      dSpan.textContent = `${(Number(tr.duration_secs) || 0).toFixed(1)}s`;
      meta.append(tSpan, dSpan);

      const txt = document.createElement("div");
      txt.className = "tl-clip-text";
      txt.textContent = tr.text;

      clip.append(meta, txt);
      lane.appendChild(clip);
    }

    row.append(head, lane);
    frag.appendChild(row);
  }
  tracksEl.innerHTML = "";
  tracksEl.appendChild(frag);
  // In AUTO mode, keep the horizontal scroll pinned to the newest right edge without tripping the scroll handler
  if (state.tlAutoFollow) {
    const scroller = document.querySelector(".tl-scroll-x");
    if (scroller && scroller.scrollWidth > scroller.clientWidth) {
      state.tlProgrammaticScroll = true;
      scroller.scrollLeft = scroller.scrollWidth;
      requestAnimationFrame(() => { state.tlProgrammaticScroll = false; });
    }
  }
}

setInterval(() => {
  if (state.tlAutoFollow) renderTimeline();
}, 1000);

// ===== Settings Modal & Admin Console =====
const modal = document.getElementById("settings-modal");
document.getElementById("btn-open-settings").onclick = async () => {
  modal.classList.remove("hidden");
  await refreshMeta();
  await loadAdminForm();
};
document.getElementById("btn-close-settings").onclick = () => modal.classList.add("hidden");
modal.addEventListener("click", (e) => { if (e.target === modal) modal.classList.add("hidden"); });

document.querySelectorAll(".nav-item").forEach((btn) => {
  btn.onclick = () => {
    document.querySelectorAll(".nav-item").forEach((x) => x.classList.remove("active"));
    document.querySelectorAll(".cfg-sec").forEach((s) => s.classList.remove("active"));
    btn.classList.add("active");
    document.getElementById(btn.dataset.sec).classList.add("active");
  };
});

let cachedAdminCfg = null;
async function loadAdminForm() {
  if (!state.isAdmin) return;
  const resp = await fetch("/api/admin/config");
  if (!resp.ok) return;
  const cfg = await resp.json();
  cachedAdminCfg = cfg;

  document.getElementById("adm-srv-adminpw").value = cfg.server.admin_password || "";
  document.getElementById("adm-srv-listpw").value = cfg.server.listener_password || "";
  document.getElementById("adm-srv-maxdyn").value = cfg.server.max_dynamic_listeners ?? 8;
  document.getElementById("adm-srv-maxdisk").value = cfg.server.max_recordings_mb ?? 2048;
  if (document.getElementById("adm-srv-recdir")) document.getElementById("adm-srv-recdir").value = cfg.server.recordings_dir || "./data/recordings";
  if (document.getElementById("adm-srv-dbpath")) document.getElementById("adm-srv-dbpath").value = cfg.server.db_path || "./data/openairwave.db";
  if (document.getElementById("adm-srv-maxdays")) document.getElementById("adm-srv-maxdays").value = cfg.server.max_history_days ?? 30;
  if (document.getElementById("adm-srv-cmp-mode")) {
    const mode = !cfg.server.auto_compress_enabled
      ? "off"
      : (cfg.server.auto_compress_min_age_hours ?? 6) === 0
        ? "realtime"
        : "night";
    document.getElementById("adm-srv-cmp-mode").value = mode;
    document.getElementById("adm-srv-cmp-codec").value = cfg.server.auto_compress_codec || "opus";
    document.getElementById("adm-srv-cmp-age").value = Math.max(1, cfg.server.auto_compress_min_age_hours || 6);
    const savedStart = cfg.server.auto_compress_start_hour ?? 2;
    const savedEnd = cfg.server.auto_compress_end_hour ?? 6;
    document.getElementById("adm-srv-cmp-start").value = (mode !== "night" && savedStart === 0 && savedEnd === 0) ? 2 : savedStart;
    document.getElementById("adm-srv-cmp-end").value = (mode !== "night" && savedStart === 0 && savedEnd === 0) ? 6 : savedEnd;
    document.getElementById("adm-srv-cmp-night-opts")?.classList.toggle("hidden", mode !== "night");
  }
  document.getElementById("adm-srv-reqlogin").checked = !!cfg.server.require_login_for_audio;
  document.getElementById("adm-dsp-backend").value = cfg.dsp.backend || "auto";
  document.getElementById("adm-dsp-fps").value = cfg.dsp.waterfall_fps || 20;
  document.getElementById("adm-dsp-sr").value = cfg.dsp.audio_sample_rate || 24000;

  const defDevSel = document.getElementById("adm-srv-defdev");
  defDevSel.innerHTML = "";
  const optAutoDev = document.createElement("option");
  optAutoDev.value = ""; optAutoDev.textContent = window.t("opt_auto_first");
  defDevSel.appendChild(optAutoDev);
  for (const d of cfg.devices) {
    const o = document.createElement("option");
    o.value = d.id; o.textContent = `${d.name} (${d.id})`;
    defDevSel.appendChild(o);
  }
  defDevSel.value = cfg.server.default_device_id || "";

  const defChSel = document.getElementById("adm-srv-defch");
  defChSel.innerHTML = "";
  const optAutoCh = document.createElement("option");
  optAutoCh.value = ""; optAutoCh.textContent = window.t("opt_center_freq");
  defChSel.appendChild(optAutoCh);
  for (const c of cfg.channels) {
    const o = document.createElement("option");
    o.value = c.id; o.textContent = `${c.name} · ${(c.freq_hz / 1e6).toFixed(3)} MHz`;
    defChSel.appendChild(o);
  }
  defChSel.value = cfg.server.default_channel_id || "";
  document.getElementById("adm-srv-defcmap").value = cfg.server.default_colormap || "openwebrx";
  document.getElementById("adm-srv-deftab").value = cfg.server.default_tab || "timeline";

  document.getElementById("adm-stt-enabled").checked = !!cfg.stt.enabled;
  document.getElementById("adm-stt-endpoint").value = cfg.stt.endpoint || "";
  document.getElementById("adm-stt-model").value = cfg.stt.model || "";
  document.getElementById("adm-stt-key").value = cfg.stt.api_key || "";
  document.getElementById("adm-stt-prompt").value = cfg.stt.default_prompt || "";

  if (cfg.llm && document.getElementById("adm-llm-enabled")) {
    document.getElementById("adm-llm-enabled").checked = !!cfg.llm.enabled;
    document.getElementById("adm-llm-endpoint").value = cfg.llm.endpoint || "";
    document.getElementById("adm-llm-model").value = cfg.llm.model || "";
    document.getElementById("adm-llm-key").value = cfg.llm.api_key || "";
    document.getElementById("adm-llm-timeout").value = cfg.llm.timeout_secs ?? 15;
    const llmPromptEl = document.getElementById("adm-llm-prompt");
    const llmPromptBadge = document.getElementById("adm-llm-prompt-badge");
    if (llmPromptEl) {
      const hasCustom = !!(cfg.llm.system_prompt && cfg.llm.system_prompt.trim());
      llmPromptEl.value = hasCustom ? cfg.llm.system_prompt : (cfg.default_llm_system_prompt || "");
      if (llmPromptBadge) llmPromptBadge.textContent = hasCustom ? "(Custom)" : "(Default)";
    }
  }
  if (cfg.adsb && document.getElementById("adm-adsb-enabled")) {
    document.getElementById("adm-adsb-enabled").checked = !!cfg.adsb.enabled;
    document.getElementById("adm-adsb-url").value = cfg.adsb.aircraft_json_url || "";
    document.getElementById("adm-adsb-poll").value = cfg.adsb.poll_secs ?? 2;
    document.getElementById("adm-adsb-lat").value = cfg.adsb.station_lat != null ? String(cfg.adsb.station_lat) : "";
    document.getElementById("adm-adsb-lon").value = cfg.adsb.station_lon != null ? String(cfg.adsb.station_lon) : "";
    if (document.getElementById("adm-adsb-log-enabled")) {
      document.getElementById("adm-adsb-log-enabled").checked = !!cfg.adsb.log_enabled;
      document.getElementById("adm-adsb-log-interval").value = cfg.adsb.log_interval_secs ?? 5;
      document.getElementById("adm-adsb-log-maxmb").value = cfg.adsb.log_max_daily_mb ?? 512;
    }
    if (document.getElementById("adm-adsb-route-provider")) {
      const rp = (cfg.adsb.route_provider || "").trim().toLowerCase() || (cfg.adsb.route_lookup_enabled ? "adsbdb" : "off");
      document.getElementById("adm-adsb-route-provider").value = rp;
      document.getElementById("adm-adsb-route-key").value = cfg.adsb.route_api_key || "";
      document.getElementById("adm-adsb-route-url").value = cfg.adsb.route_custom_url || "";
    }
  }

  const devList = document.getElementById("adm-dev-list");
  devList.innerHTML = "";
  const sel = document.getElementById("adm-ch-dev");
  sel.innerHTML = "";

  const syncDivParentSelect = (editingId, selectedParent) => {
    const divSel = document.getElementById("adm-dev-div-parent");
    if (!divSel) return;
    divSel.innerHTML = "";
    const noneOpt = document.createElement("option");
    noneOpt.value = "";
    noneOpt.textContent = window.t("dev_div_none");
    divSel.appendChild(noneOpt);
    const hasDependents = editingId
      ? cfg.devices.some((x) => x.id !== editingId && x.diversity_parent_id === editingId)
      : false;
    if (!hasDependents) {
      for (const cand of cfg.devices) {
        if (cand.id === editingId || cand.diversity_parent_id) continue;
        const o = document.createElement("option");
        o.value = cand.id;
        o.textContent = `⇄ ${cand.name} (${cand.id})`;
        divSel.appendChild(o);
      }
    }
    divSel.value = selectedParent || "";
  };
  window._oawSyncDivParentSelect = syncDivParentSelect;
  syncDivParentSelect(document.getElementById("adm-dev-id")?.value.trim() || "", "");

  for (const d of cfg.devices) {
    const opt = document.createElement("option");
    opt.value = d.id; opt.textContent = `${d.name} (${d.id})`;
    sel.appendChild(opt);
    const row = document.createElement("div");
    row.className = "item-row";
    const delayTag = d.diversity_delay_ms
      ? ` ${d.diversity_delay_ms > 0 ? "+" : ""}${d.diversity_delay_ms}ms`
      : "";
    const divTag = d.diversity_parent_id
      ? ` <span class="ch-div-badge" title="Diversity Companion → ${escapeHtml(d.diversity_parent_id)}${delayTag}">⇄ ${escapeHtml(d.diversity_parent_id)}${delayTag}</span>`
      : (d.diversity_delay_ms ? ` <span class="ch-div-badge">${delayTag.trim()}</span>` : "");
    row.innerHTML = `<span style="cursor:pointer">${escapeHtml(d.id)} · ${(d.center_freq_hz/1e6).toFixed(1)}M @ ${(d.sample_rate_hz/1e6).toFixed(1)}M ${d.enabled ? "●" : "○"}${divTag}</span><button class="item-del">${escapeHtml(window.t("del"))}</button>`;
    row.querySelector("span").onclick = () => {
      document.getElementById("adm-dev-id").value = d.id;
      document.getElementById("adm-dev-name").value = d.name;
      document.getElementById("adm-dev-driver").value = d.driver;
      document.getElementById("adm-dev-args").value = d.soapy_args;
      document.getElementById("adm-dev-freq").value = (d.center_freq_hz / 1e6).toFixed(3);
      document.getElementById("adm-dev-sr").value = (d.sample_rate_hz / 1e6).toFixed(2);
      document.getElementById("adm-dev-offset").value = (d.freq_offset_hz / 1e6).toFixed(3);
      devList.querySelectorAll(".item-row").forEach((el) => el.classList.remove("selected"));
      row.classList.add("selected");
      document.getElementById("adm-dev-gain").value = d.gain_db ?? "";
      if (document.getElementById("adm-dev-ant")) document.getElementById("adm-dev-ant").value = d.antenna || "";
      if (document.getElementById("adm-dev-ppm")) document.getElementById("adm-dev-ppm").value = d.ppm_correction ?? 0;
      if (document.getElementById("adm-dev-agc")) document.getElementById("adm-dev-agc").checked = !!d.agc;
      document.getElementById("adm-dev-enabled").checked = !!d.enabled;
      document.getElementById("adm-dev-invert").checked = !!d.invert_spectrum;
      document.getElementById("adm-dev-autoscan").checked = !!d.auto_scan;
      syncDivParentSelect(d.id, d.diversity_parent_id || "");
      if (document.getElementById("adm-dev-div-delay")) {
        document.getElementById("adm-dev-div-delay").value = d.diversity_delay_ms ?? 0;
      }
    };
    row.querySelector("button").onclick = async () => {
      await fetch(`/api/admin/devices/${encodeURIComponent(d.id)}`, { method: "DELETE" });
      await loadAdminForm();
    };
    devList.appendChild(row);
  }

  let editingChannelId = null;
  let dragChId = null;
  let admChReorderBusy = false;
  const chList = document.getElementById("adm-ch-list");

  async function persistAdminChannelOrder(ids) {
    if (admChReorderBusy || !cachedAdminCfg) return;
    admChReorderBusy = true;
    const bFreq = document.getElementById("btn-adm-ch-sort-freq");
    const bName = document.getElementById("btn-adm-ch-sort-name");
    if (bFreq) bFreq.disabled = true;
    if (bName) bName.disabled = true;
    const msg = document.getElementById("adm-ch-msg");
    try {
      const r = await fetch("/api/admin/channels/reorder", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ ids }),
      });
      if (msg) msg.textContent = r.ok ? "✅ " + window.t("saved_ok") : "❌ " + window.t("failed");
      if (r.ok) {
        const byId = new Map(cachedAdminCfg.channels.map((c) => [c.id, c]));
        const next = [];
        for (const id of ids) {
          if (byId.has(id)) { next.push(byId.get(id)); byId.delete(id); }
        }
        for (const rest of byId.values()) next.push(rest);
        cachedAdminCfg.channels = next;
        renderAdminChannelList();
        await refreshMeta();
      }
    } catch (_) {
      if (msg) msg.textContent = "❌ " + window.t("failed");
    } finally {
      admChReorderBusy = false;
      if (bFreq) bFreq.disabled = false;
      if (bName) bName.disabled = false;
    }
  }
  window._oawPersistAdminChannelOrder = persistAdminChannelOrder;

  function renderAdminChannelList() {
    const prevTop = chList.scrollTop;
    chList.innerHTML = "";
    const list = cachedAdminCfg?.channels || [];
    for (let idx = 0; idx < list.length; idx++) {
      const c = list[idx];
      const row = document.createElement("div");
      row.className = "item-row" + (editingChannelId === c.id ? " selected" : "");
      row.draggable = true;
      row.dataset.chId = c.id;
      row.innerHTML = `<div style="display:flex;align-items:center;gap:4px;min-width:0;flex:1"><span class="drag-handle" title="Drag to reorder">⠿</span><span class="ch-item-lbl" style="cursor:pointer;overflow:hidden;text-overflow:ellipsis;white-space:nowrap">${escapeHtml(c.name)} · ${(c.freq_hz/1e6).toFixed(3)}M (${c.mode.toUpperCase()})</span></div><div style="display:flex;align-items:center;gap:4px;flex-shrink:0"><button class="item-move" data-dir="-1" type="button" title="Move Up"${idx === 0 ? " disabled" : ""}>↑</button><button class="item-move" data-dir="1" type="button" title="Move Down"${idx === list.length - 1 ? " disabled" : ""}>↓</button><button class="item-del" type="button">${escapeHtml(window.t("del"))}</button></div>`;
      row.addEventListener("dragstart", (e) => {
        dragChId = c.id;
        row.classList.add("dragging");
        e.dataTransfer.effectAllowed = "move";
        e.dataTransfer.setData("text/plain", c.id);
      });
      row.addEventListener("dragend", () => {
        dragChId = null;
        chList.querySelectorAll(".item-row").forEach((el) => el.classList.remove("dragging", "drag-over-top", "drag-over-bottom"));
      });
      row.addEventListener("dragover", (e) => {
        if (!dragChId || dragChId === c.id) return;
        e.preventDefault();
        e.dataTransfer.dropEffect = "move";
        const rect = row.getBoundingClientRect();
        const after = e.clientY >= rect.top + rect.height / 2;
        chList.querySelectorAll(".item-row").forEach((el) => {
          if (el !== row) el.classList.remove("drag-over-top", "drag-over-bottom");
        });
        row.classList.toggle("drag-over-top", !after);
        row.classList.toggle("drag-over-bottom", after);
      });
      row.addEventListener("dragleave", (e) => {
        if (!row.contains(e.relatedTarget)) {
          row.classList.remove("drag-over-top", "drag-over-bottom");
        }
      });
      row.addEventListener("drop", async (e) => {
        if (!dragChId || dragChId === c.id) return;
        e.preventDefault();
        const rect = row.getBoundingClientRect();
        const after = e.clientY >= rect.top + rect.height / 2;
        row.classList.remove("drag-over-top", "drag-over-bottom");
        const srcId = dragChId;
        const ids = list.map((x) => x.id);
        const fromIdx = ids.indexOf(srcId);
        let toIdx = ids.indexOf(c.id);
        if (fromIdx < 0 || toIdx < 0) return;
        ids.splice(fromIdx, 1);
        if (fromIdx < toIdx) toIdx--;
        if (after) toIdx++;
        if (toIdx === fromIdx) return;
        ids.splice(toIdx, 0, srcId);
        await persistAdminChannelOrder(ids);
      });
      row.querySelectorAll(".item-move").forEach((mb) => {
        mb.onclick = async () => {
          const dir = parseInt(mb.dataset.dir, 10);
          const ids = list.map((x) => x.id);
          const nextIdx = idx + dir;
          if (nextIdx < 0 || nextIdx >= ids.length) return;
          [ids[idx], ids[nextIdx]] = [ids[nextIdx], ids[idx]];
          await persistAdminChannelOrder(ids);
        };
      });
      row.querySelector(".ch-item-lbl").onclick = () => {
        editingChannelId = c.id;
        chList.querySelectorAll(".item-row").forEach((el) => el.classList.remove("selected"));
        row.classList.add("selected");
        document.getElementById("adm-ch-dev").value = c.device_id;
        document.getElementById("adm-ch-name").value = c.name;
        document.getElementById("adm-ch-freq").value = (c.freq_hz / 1e6).toFixed(3);
        document.getElementById("adm-ch-mode").value = c.mode;
        if (document.getElementById("adm-ch-bw")) document.getElementById("adm-ch-bw").value = c.bandwidth_hz ?? "";
        if (document.getElementById("adm-ch-sql")) document.getElementById("adm-ch-sql").value = c.squelch_db ?? 6.0;
        document.getElementById("adm-ch-rtmp").value = c.rtmp_url || "";
        document.getElementById("adm-ch-tcp").value = c.tcp_bind || "";
        if (document.getElementById("adm-ch-prompt")) document.getElementById("adm-ch-prompt").value = c.stt_prompt || "";
        document.getElementById("adm-ch-rec").checked = !!c.record;
        document.getElementById("adm-ch-stt").checked = !!c.stt_enabled;
      };
      row.querySelector(".item-del").onclick = async () => {
        await fetch(`/api/admin/channels/${encodeURIComponent(c.id)}`, { method: "DELETE" });
        if (editingChannelId === c.id) editingChannelId = null;
        await loadAdminForm(); refreshMeta();
      };
      chList.appendChild(row);
    }
    chList.scrollTop = prevTop;
  }
  renderAdminChannelList();
  window._oawGetEditingChId = () => editingChannelId;
  window._oawClearEditingChId = () => { editingChannelId = null; };
  const icaoEl = document.getElementById("adm-srv-icao");
  if (icaoEl) icaoEl.value = cfg.server.airport_icao || "";
}

document.getElementById("btn-login-inline").onclick = async () => {
  const pw = document.getElementById("login-pw-inline").value;
  const r = await fetch("/api/auth/login", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ password: pw }),
  });
  if (r.ok) {
    document.getElementById("login-msg-inline").textContent = "";
    document.getElementById("login-pw-inline").value = "";
    const banner = document.getElementById("notice-banner");
    if (banner) banner.classList.add("hidden");
    await refreshMeta();
    await loadAdminForm();
    // Re-fetch history endpoints that returned 401 when require_login_for_audio was enabled
    reloadTranscriptsByFilter();
    loadTimelineHistory(state.tlWindowSecs);
    reloadRecordingsByFilter();
    reloadAviationByFilter();
    if (state.fltDbMode) loadFlightDbHistory(true);
    else renderFlightBoard(true);
    if (state.wsRadio) state.wsRadio.close();
    if (state.wsEvents) state.wsEvents.close();
    if (state.isAdmin && pendingEditTr) {
      const targetTr = pendingEditTr;
      pendingEditTr = null;
      document.getElementById("settings-modal")?.classList.add("hidden");
      openEditTranscriptModal(targetTr);
    }
  } else {
    document.getElementById("login-msg-inline").textContent = window.t("wrong_pw");
  }
};
document.getElementById("login-pw-inline")?.addEventListener("keydown", (e) => {
  if (e.key === "Enter") document.getElementById("btn-login-inline")?.click();
});
const doLogout = async () => {
  await fetch("/api/auth/logout", { method: "POST" });
  await refreshMeta();
  if (state.wsRadio) state.wsRadio.close();
  if (state.wsEvents) state.wsEvents.close();
};
document.getElementById("btn-logout").onclick = doLogout;
document.getElementById("btn-logout-listener")?.addEventListener("click", doLogout);
document.getElementById("adm-srv-cmp-mode")?.addEventListener("change", (e) => {
  document.getElementById("adm-srv-cmp-night-opts")?.classList.toggle("hidden", e.target.value !== "night");
});
document.getElementById("btn-save-srv").onclick = async () => {
  if (!cachedAdminCfg) return;
  const cmpMode = document.getElementById("adm-srv-cmp-mode")?.value || "off";
  const body = {
    server: {
      ...cachedAdminCfg.server,
      admin_password: document.getElementById("adm-srv-adminpw").value,
      listener_password: document.getElementById("adm-srv-listpw").value,
      max_dynamic_listeners: (() => { const v = parseInt(document.getElementById("adm-srv-maxdyn").value, 10); return Number.isFinite(v) ? Math.max(0, v) : 8; })(),
      max_recordings_mb: (() => { const v = parseInt(document.getElementById("adm-srv-maxdisk").value, 10); return Number.isFinite(v) ? Math.max(0, v) : 0; })(),
      recordings_dir: (document.getElementById("adm-srv-recdir")?.value || "./data/recordings").trim(),
      db_path: (document.getElementById("adm-srv-dbpath")?.value || "./data/openairwave.db").trim(),
      max_history_days: (() => { const v = parseInt(document.getElementById("adm-srv-maxdays")?.value, 10); return Number.isFinite(v) ? Math.max(0, v) : 0; })(),
      auto_compress_enabled: cmpMode !== "off",
      auto_compress_codec: document.getElementById("adm-srv-cmp-codec")?.value || "opus",
      auto_compress_min_age_hours: cmpMode === "realtime" ? 0 : (() => { const v = parseInt(document.getElementById("adm-srv-cmp-age")?.value, 10); return Number.isFinite(v) ? Math.max(1, v) : 6; })(),
      auto_compress_start_hour: cmpMode === "realtime"
        ? (cachedAdminCfg.server.auto_compress_start_hour ?? 2)
        : (() => { const v = parseInt(document.getElementById("adm-srv-cmp-start")?.value, 10); return Number.isFinite(v) ? Math.min(23, Math.max(0, v)) : 2; })(),
      auto_compress_end_hour: cmpMode === "realtime"
        ? (cachedAdminCfg.server.auto_compress_end_hour ?? 6)
        : (() => { const v = parseInt(document.getElementById("adm-srv-cmp-end")?.value, 10); return Number.isFinite(v) ? Math.min(23, Math.max(0, v)) : 6; })(),
      require_login_for_audio: document.getElementById("adm-srv-reqlogin").checked,
      default_device_id: document.getElementById("adm-srv-defdev").value || null,
      default_channel_id: document.getElementById("adm-srv-defch").value || null,
      default_colormap: document.getElementById("adm-srv-defcmap").value || "openwebrx",
      default_tab: document.getElementById("adm-srv-deftab").value || "timeline",
      airport_icao: (document.getElementById("adm-srv-icao")?.value || "").trim().toUpperCase(),
    },
    dsp: {
      ...cachedAdminCfg.dsp,
      backend: document.getElementById("adm-dsp-backend").value,
      waterfall_fps: parseInt(document.getElementById("adm-dsp-fps").value, 10) || 20,
      audio_sample_rate: parseInt(document.getElementById("adm-dsp-sr").value, 10) || 24000,
    },
  };
  const r = await fetch("/api/admin/server-dsp", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  });
  document.getElementById("adm-srv-msg").textContent = r.ok ? "✅ " + window.t("saved_ok") : "❌ " + window.t("failed");
  if (r.ok) await loadAdminForm();
  refreshMeta();
};
document.getElementById("btn-probe-sdr").onclick = async () => {
  const box = document.getElementById("probe-output");
  box.classList.remove("hidden"); box.textContent = window.t("scanning");
  const d = await fetch("/api/admin/probe-sdr").then((r) => r.json());
  box.textContent = d.output || window.t("no_dev_found");
};
document.getElementById("btn-save-dev").onclick = async () => {
  const id = document.getElementById("adm-dev-id").value.trim();
  const name = document.getElementById("adm-dev-name").value.trim();
  const freqMhz = parseFloat(document.getElementById("adm-dev-freq").value);
  const srMsps = parseFloat(document.getElementById("adm-dev-sr").value);
  if (!id || !name || isNaN(freqMhz) || isNaN(srMsps)) {
    document.getElementById("adm-dev-msg").textContent = window.t("fill_required"); return;
  }
  const rawGain = document.getElementById("adm-dev-gain").value.trim();
  const parsedGain = rawGain === "" ? null : parseFloat(rawGain);
  const existingDev = (cachedAdminCfg?.devices || []).find((d) => d.id === id) || {};
  const body = {
    ring_buffer_secs: 15.0, max_ring_buffer_mb: 1024,
    auto_scan_threshold_db: 12.0, auto_scan_max_channels: 8, auto_scan_grid_hz: 25000, auto_scan_stt: true,
    ...existingDev,
    id, name,
    driver: document.getElementById("adm-dev-driver").value,
    soapy_args: document.getElementById("adm-dev-args").value.trim(),
    antenna: (document.getElementById("adm-dev-ant")?.value || "").trim() || null,
    center_freq_hz: Math.round(freqMhz * 1e6),
    sample_rate_hz: Math.round(srMsps * 1e6),
    gain_db: Number.isFinite(parsedGain) ? parsedGain : null,
    agc: !!document.getElementById("adm-dev-agc")?.checked,
    freq_offset_hz: Math.round((parseFloat(document.getElementById("adm-dev-offset").value) || 0) * 1e6),
    ppm_correction: parseFloat(document.getElementById("adm-dev-ppm")?.value) || 0.0,
    invert_spectrum: document.getElementById("adm-dev-invert").checked,
    enabled: document.getElementById("adm-dev-enabled").checked,
    auto_scan: document.getElementById("adm-dev-autoscan").checked,
    diversity_parent_id: (document.getElementById("adm-dev-div-parent")?.value || "").trim() || null,
    diversity_delay_ms: parseFloat(document.getElementById("adm-dev-div-delay")?.value) || 0.0,
  };
  const r = await fetch("/api/admin/devices", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  });
  if (!r.ok) {
    const errTxt = await r.text().catch(() => "");
    document.getElementById("adm-dev-msg").textContent = "❌ " + (errTxt || window.t("failed"));
    return;
  }
  document.getElementById("adm-dev-msg").textContent = "✅ " + window.t("saved_cfg");
  await loadAdminForm();
};
document.getElementById("preset-local-stt").onclick = () => {
  document.getElementById("adm-stt-endpoint").value = "http://127.0.0.1:8090/v1/audio/transcriptions";
  document.getElementById("adm-stt-model").value = "whisper-large-v3-turbo";
};
document.getElementById("preset-openai-stt").onclick = () => {
  document.getElementById("adm-stt-endpoint").value = "https://api.openai.com/v1/audio/transcriptions";
  document.getElementById("adm-stt-model").value = "whisper-1";
};
document.getElementById("btn-save-stt").onclick = async () => {
  const key = document.getElementById("adm-stt-key").value.trim();
  const body = {
    language: "auto",
    timeout_secs: 20,
    ...(cachedAdminCfg?.stt || {}),
    enabled: document.getElementById("adm-stt-enabled").checked,
    endpoint: document.getElementById("adm-stt-endpoint").value.trim(),
    api_key: key || null,
    model: document.getElementById("adm-stt-model").value.trim(),
    default_prompt: document.getElementById("adm-stt-prompt").value.trim(),
  };
  const r = await fetch("/api/admin/stt", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  });
  document.getElementById("adm-stt-msg").textContent = r.ok ? "✅ " + window.t("saved_live") : "❌ " + window.t("failed");
  if (r.ok) await loadAdminForm();
  refreshMeta();
};
document.getElementById("btn-add-ch").onclick = async () => {
  const name = document.getElementById("adm-ch-name").value.trim();
  const mhz = parseFloat(document.getElementById("adm-ch-freq").value);
  if (!name || isNaN(mhz)) { document.getElementById("adm-ch-msg").textContent = window.t("fill_name_freq"); return; }
  const editId = window._oawGetEditingChId ? window._oawGetEditingChId() : null;
  const existingCh = editId ? (cachedAdminCfg?.channels || []).find((c) => c.id === editId) : null;
  const rawBw = (document.getElementById("adm-ch-bw")?.value || "").trim();
  const parsedBw = rawBw === "" ? null : parseInt(rawBw, 10);
  const rawSql = (document.getElementById("adm-ch-sql")?.value || "").trim();
  const parsedSql = rawSql === "" ? 6.0 : parseFloat(rawSql);
  const rawChPrompt = (document.getElementById("adm-ch-prompt")?.value || "").trim();
  const body = {
    ...(existingCh || {}),
    stt_prompt: rawChPrompt || null,
    id: editId || ("ch-" + Date.now()), name,
    device_id: document.getElementById("adm-ch-dev").value,
    freq_hz: Math.round(mhz * 1e6),
    mode: document.getElementById("adm-ch-mode").value,
    bandwidth_hz: Number.isFinite(parsedBw) ? parsedBw : null,
    squelch_db: Number.isFinite(parsedSql) ? parsedSql : 6.0,
    record: document.getElementById("adm-ch-rec").checked,
    stt_enabled: document.getElementById("adm-ch-stt").checked,
    rtmp_url: document.getElementById("adm-ch-rtmp").value.trim() || null,
    tcp_bind: document.getElementById("adm-ch-tcp").value.trim() || null,
  };
  const r = await fetch("/api/admin/channels", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  });
  if (r.ok && window._oawClearEditingChId) window._oawClearEditingChId();
  document.getElementById("adm-ch-msg").textContent = r.ok ? "✅ " + window.t("saved_ok") : "❌ " + window.t("failed");
  await loadAdminForm(); refreshMeta();
};
document.getElementById("btn-new-dev")?.addEventListener("click", () => {
  document.querySelectorAll("#adm-dev-list .item-row").forEach((el) => el.classList.remove("selected"));
  ["adm-dev-id", "adm-dev-name", "adm-dev-args", "adm-dev-freq", "adm-dev-sr", "adm-dev-ant"].forEach((k) => {
    const el = document.getElementById(k); if (el) el.value = "";
  });
  if (document.getElementById("adm-dev-offset")) document.getElementById("adm-dev-offset").value = "0";
  if (document.getElementById("adm-dev-gain")) document.getElementById("adm-dev-gain").value = "45";
  if (document.getElementById("adm-dev-ppm")) document.getElementById("adm-dev-ppm").value = "0";
  if (document.getElementById("adm-dev-agc")) document.getElementById("adm-dev-agc").checked = false;
  if (document.getElementById("adm-dev-div-delay")) document.getElementById("adm-dev-div-delay").value = "0";
  if (window._oawSyncDivParentSelect) window._oawSyncDivParentSelect("", "");
});
document.getElementById("adm-dev-id")?.addEventListener("input", (e) => {
  const curSel = document.getElementById("adm-dev-div-parent")?.value || "";
  if (window._oawSyncDivParentSelect) window._oawSyncDivParentSelect(e.target.value.trim(), curSel);
});
document.getElementById("btn-adm-ch-sort-freq")?.addEventListener("click", async () => {
  if (!cachedAdminCfg?.channels || cachedAdminCfg.channels.length < 2 || !window._oawPersistAdminChannelOrder) return;
  const ids = [...cachedAdminCfg.channels]
    .sort((a, b) => a.freq_hz - b.freq_hz || a.name.localeCompare(b.name, undefined, { numeric: true, sensitivity: "base" }))
    .map((c) => c.id);
  await window._oawPersistAdminChannelOrder(ids);
});
document.getElementById("btn-adm-ch-sort-name")?.addEventListener("click", async () => {
  if (!cachedAdminCfg?.channels || cachedAdminCfg.channels.length < 2 || !window._oawPersistAdminChannelOrder) return;
  const ids = [...cachedAdminCfg.channels]
    .sort((a, b) => a.name.localeCompare(b.name, undefined, { numeric: true, sensitivity: "base" }) || a.freq_hz - b.freq_hz)
    .map((c) => c.id);
  await window._oawPersistAdminChannelOrder(ids);
});
document.getElementById("btn-new-ch")?.addEventListener("click", () => {
  if (window._oawClearEditingChId) window._oawClearEditingChId();
  document.querySelectorAll("#adm-ch-list .item-row").forEach((el) => el.classList.remove("selected"));
  ["adm-ch-name", "adm-ch-freq", "adm-ch-bw", "adm-ch-rtmp", "adm-ch-tcp", "adm-ch-prompt"].forEach((k) => {
    const el = document.getElementById(k); if (el) el.value = "";
  });
  if (document.getElementById("adm-ch-sql")) document.getElementById("adm-ch-sql").value = "6.0";
});

document.getElementById("btn-llm-prompt-reset")?.addEventListener("click", () => {
  if (!cachedAdminCfg) return;
  const el = document.getElementById("adm-llm-prompt");
  const badge = document.getElementById("adm-llm-prompt-badge");
  if (el) el.value = cachedAdminCfg.default_llm_system_prompt || "";
  if (badge) badge.textContent = "(Default — click Save to apply)";
});

document.getElementById("btn-save-llm")?.addEventListener("click", async () => {
  if (!cachedAdminCfg) return;
  const promptVal = (document.getElementById("adm-llm-prompt")?.value || "").trim();
  const defPrompt = (cachedAdminCfg.default_llm_system_prompt || "").trim();
  const body = {
    ...(cachedAdminCfg.llm || {}),
    enabled: !!document.getElementById("adm-llm-enabled").checked,
    endpoint: document.getElementById("adm-llm-endpoint").value.trim(),
    model: document.getElementById("adm-llm-model").value.trim(),
    api_key: document.getElementById("adm-llm-key").value.trim() || null,
    timeout_secs: Math.max(4, parseInt(document.getElementById("adm-llm-timeout").value, 10) || 15),
    system_prompt: (!promptVal || promptVal === defPrompt) ? null : promptVal,
  };
  const r = await fetch("/api/admin/llm", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  });
  document.getElementById("adm-llm-msg").textContent = r.ok ? "✅ " + window.t("saved_live") : "❌ " + window.t("failed");
  if (r.ok) await loadAdminForm();
});

document.getElementById("btn-save-adsb")?.addEventListener("click", async () => {
  if (!cachedAdminCfg) return;
  const rawLat = document.getElementById("adm-adsb-lat").value.trim();
  const rawLon = document.getElementById("adm-adsb-lon").value.trim();
  const lat = rawLat === "" ? null : parseFloat(rawLat);
  const lon = rawLon === "" ? null : parseFloat(rawLon);
  const body = {
    ...(cachedAdminCfg.adsb || {}),
    enabled: !!document.getElementById("adm-adsb-enabled").checked,
    aircraft_json_url: document.getElementById("adm-adsb-url").value.trim(),
    poll_secs: Math.max(1, parseInt(document.getElementById("adm-adsb-poll").value, 10) || 2),
    station_lat: Number.isFinite(lat) ? lat : null,
    station_lon: Number.isFinite(lon) ? lon : null,
    log_enabled: !!document.getElementById("adm-adsb-log-enabled")?.checked,
    log_interval_secs: Math.max(1, parseInt(document.getElementById("adm-adsb-log-interval")?.value, 10) || 5),
    log_max_daily_mb: Math.min(1024, Math.max(10, parseInt(document.getElementById("adm-adsb-log-maxmb")?.value, 10) || 512)),
    route_provider: document.getElementById("adm-adsb-route-provider")?.value || "off",
    route_lookup_enabled: (document.getElementById("adm-adsb-route-provider")?.value || "off") !== "off",
    route_api_key: (document.getElementById("adm-adsb-route-key")?.value || "").trim() || null,
    route_custom_url: (document.getElementById("adm-adsb-route-url")?.value || "").trim() || null,
  };
  const r = await fetch("/api/admin/adsb", {
    method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body),
  });
  document.getElementById("adm-adsb-msg").textContent = r.ok ? "✅ " + window.t("saved_live") : "❌ " + window.t("failed");
  if (r.ok) {
    state.routes = {};
    state.routePending.clear();
    await loadAdminForm();
    await refreshMeta();
    drawRadarMapRings();
    fitRadarMapToRange(radarRangeNm);
    renderRadarMap();
    renderRadarScope();
    renderFlightBoard(true);
  }
});

// ===== WebSockets & Meta Sync =====
function escapeHtml(s) {
  return String(s || "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
}

function connectWs() {
  const proto = location.protocol === "https:" ? "wss" : "ws";
  function connectRadioWs() {
      const ws = new WebSocket(`${proto}://${location.host}/ws/radio`);
      ws.binaryType = "arraybuffer";
      ws.onopen = () => sendTune();
      ws.onmessage = (ev) => {
        if (typeof ev.data === "string") {
          try {
            const msg = JSON.parse(ev.data);
            if (msg.type === "notice" && msg.message) {
              const b = document.getElementById("notice-banner");
              b.textContent = msg.message;
              b.classList.remove("hidden");
            } else if (msg.type === "meter") {
              const sm = document.getElementById("smeter-readout");
              const sp = document.getElementById("sql-state-pill");
              if (sm) sm.textContent = `RF ${Math.round(msg.signal_db)}dB · SNR +${Math.max(0, Math.round(msg.snr_db))}dB`;
              if (sp) {
                const tag = msg.shared_pinned ? "PIN · " : "";
                sp.textContent = tag + (msg.squelch_open ? "● OPEN" : "MUTED");
                sp.style.color = msg.squelch_open ? "#10b981" : "";
              }
            }
          } catch {}
          return;
        }
        const buf = new Uint8Array(ev.data);
        if (buf[0] === 0x01 && buf.length > 13) {
          const view = new DataView(ev.data);
          const pktCenterHz = Number(view.getBigInt64(1, true));
          const pktSrHz = view.getUint32(9, true);
          const expectedDev = getActiveWaterfallDevice();
          if (expectedDev) {
            const allowedDevs = (state.wfSource === "merged")
              ? [expectedDev, ...getRunningCompanions(state.activeDeviceId)]
              : [expectedDev];
            if (!allowedDevs.some((d) => d.center_freq_hz === pktCenterHz && d.sample_rate_hz === pktSrHz)) {
              return;
            }
          }
          if (pktCenterHz !== state.centerFreqHz || pktSrHz !== state.sampleRateHz) {
            state.centerFreqHz = pktCenterHz;
            state.sampleRateHz = pktSrHz;
            clampViewCenter();
            drawRuler();
            updateCursor();
          }
          drawWaterfallRow(buf.subarray(13));
        } else if (buf[0] === 0x02 && buf.length > 5) {
          const view = new DataView(ev.data);
          const sr = view.getUint32(1, true);
          const nSamples = Math.floor((ev.data.byteLength - 5) / 2);
          const pcm = new Int16Array(nSamples);
          for (let i = 0; i < nSamples; i++) {
            pcm[i] = view.getInt16(5 + i * 2, true);
          }
          playPcmChunk(sr, pcm);
        }
      };
      ws.onclose = () => setTimeout(connectRadioWs, 2000);
      state.wsRadio = ws;
    }
    connectRadioWs();

  const connectEvents = () => {
    const evWs = new WebSocket(`${proto}://${location.host}/ws/events`);
    evWs.onmessage = (ev) => {
      const msg = JSON.parse(ev.data);
      if (msg.event === "transcript") prependTranscript(msg.data);
      else if (msg.event === "recording") prependRecording(msg.data);
      else if (msg.event === "aviation") prependAviation(msg.data);
      else if (msg.event === "discovered") {
        const idx = state.discovered.findIndex((x) => x.id === msg.data.id);
        if (idx >= 0) state.discovered[idx] = msg.data;
        else state.discovered.push(msg.data);
        renderPins();
        renderChannelList();
      }
    };
    evWs.onclose = () => setTimeout(connectEvents, 3000);
    state.wsEvents = evWs;
  };
  connectEvents();
}

async function refreshMeta() {
  const [devs, chs, stt, disc, quota, auth, profile, adsb, vdl2Stats] = await Promise.all([
    fetch("/api/devices").then((r) => r.json()),
    fetch("/api/channels").then((r) => r.json()),
    fetch("/api/stt/config").then((r) => r.json()),
    fetch("/api/discovered").then((r) => r.json()),
    fetch("/api/quota").then((r) => r.json()),
    fetch("/api/auth/me").then((r) => r.json()),
    fetch("/api/profile").then((r) => r.json()).catch(() => ({})),
    fetch("/api/adsb").then((r) => r.json()).catch(() => ({})),
    fetch("/api/vdl2/stats").then((r) => (r.ok ? r.json() : null)).catch(() => null),
  ]);
  if (vdl2Stats) renderVdl2Stats(vdl2Stats);
  state.devices = devs;
  state.channels = chs;
  state.discovered = disc;
  state.adsb = adsb || {};
  state.isAdmin = !!auth.is_admin;
  const adsbCntEl = document.getElementById("cnt-adsb");
  if (adsbCntEl) {
    adsbCntEl.textContent = Object.values(state.adsb).filter((a) => a && a.lat != null && a.lon != null).length;
  }
  if (Object.keys(state.adsb).length > 0) {
    renderFlightBoard();
  }
  if (radarViewMode === "map") renderRadarMap();
  document.getElementById("stat-vfo").textContent = `VFO ${quota.dynamic_used}/${quota.dynamic_max}`;
  const diskBadge = document.getElementById("tl-disk-badge");
  if (diskBadge && typeof quota.disk_used_mb === "number") {
    const fmtSize = (mb) => (mb >= 1024 ? `${(mb / 1024).toFixed(1)} GB` : `${mb} MB`);
    const maxStr = quota.disk_max_mb > 0 ? fmtSize(quota.disk_max_mb) : "∞";
    diskBadge.textContent = `WAV ${fmtSize(quota.disk_used_mb)} / ${maxStr} (${quota.disk_files})`;
  }
  document.getElementById("modal-role-badge").textContent = auth.is_admin
    ? "● " + window.t("admin")
    : auth.role === "listener"
      ? "● " + window.t("listener")
      : window.t("guest");
  document.getElementById("admin-locked").classList.toggle("hidden", auth.is_admin);
  document.getElementById("admin-console").classList.toggle("hidden", !auth.is_admin);
  document.getElementById("btn-logout-listener")?.classList.toggle("hidden", auth.is_admin || auth.role !== "listener");
  let sttHost = stt.endpoint || "Active";
  if (stt.endpoint) {
    try { sttHost = new URL(stt.endpoint).host; } catch {}
  }
  document.getElementById("stt-status").textContent = stt.enabled ? `STT ● ${sttHost}` : window.t("stt_off");

  state.stationLat = profile.station_lat ?? null;
  state.stationLon = profile.station_lon ?? null;
  if (profile.airport_icao && profile.airport_icao !== state.lastAirportIcao) {
    state.lastAirportIcao = profile.airport_icao;
    refreshWeather();
  }
  if (!state.activeDeviceId && devs.length > 0) {
    // Apply server default startup profile on initial load
    if (profile.default_colormap && !localStorage.getItem("oaw_colormap") && PALETTES[profile.default_colormap]) {
      state.colormap = profile.default_colormap;
      const cs = document.getElementById("colormap-select");
      if (cs) cs.value = state.colormap;
      activeLut = buildColormap(state.colormap);
    }
    if (profile.default_tab) {
      const tabBtn = document.querySelector(`.feed-tab[data-tab="${profile.default_tab}"]`);
      if (tabBtn) tabBtn.click();
    }
    const defCh = profile.default_channel_id ? chs.find((c) => c.id === profile.default_channel_id) : null;
    if (defCh && devs.some((d) => d.id === defCh.device_id)) {
      selectDevice(defCh.device_id);
      tuneTo(defCh.device_id, defCh.freq_hz, defCh.mode);
    } else if (profile.default_device_id && devs.some((d) => d.id === profile.default_device_id)) {
      selectDevice(profile.default_device_id);
    } else {
      const firstPrimary = devs.find((d) => !isCompanionDevice(d)) || devs[0];
      selectDevice(firstPrimary.id);
    }
  } else {
    if (isCompanionDevice(state.devices.find((d) => d.id === state.activeDeviceId))) {
      selectDevice(state.activeDeviceId);
      return;
    }
    renderDeviceSwitcher(); renderPins(); renderChannelList();
  }
}

function refreshDynamicI18n() {
  syncAudioBtnUi();
  syncWfReplayUi();
  syncWaterfallSourceUi();
  syncAudioSourceUi();
  const liveBtn = document.getElementById("btn-live");
  if (liveBtn && state.timeOffsetSecs <= 0.2) liveBtn.textContent = "● " + window.t("live");
  const followBtn = document.getElementById("btn-tl-follow");
  if (followBtn) followBtn.textContent = state.tlAutoFollow ? "● " + window.t("tl_auto") : "⏸ " + window.t("tl_paused");
  if (state.tlSelectedId) {
    const sel = state.transcripts.find((x) => x.id === state.tlSelectedId);
    if (sel) showInspector(sel, false);
  }
  refreshMeta();
  if (!modal.classList.contains("hidden")) loadAdminForm();
}

async function boot() {
  const langSel = document.getElementById("lang-select");
  if (langSel) {
    langSel.value = window.oawLang;
    langSel.onchange = (e) => {
      window.applyI18n(e.target.value);
      refreshDynamicI18n();
    };
  }
  window.applyI18n(window.oawLang);
  resizeCanvases();
  await refreshMeta();
  // Connect live waterfall & event WebSockets immediately so RF display starts in <50ms!
  connectWs();
  const bootTrSeq = state.trReqSeq;
  const bootRecSeq = state.recReqSeq;
  const bootAvSeq = state.avReqSeq;
  const [trRes, recRes, avRes] = await Promise.all([
    fetch("/api/transcripts?limit=150").catch(() => null),
    fetch("/api/recordings?limit=120").catch(() => null),
    fetch("/api/aviation?limit=150").catch(() => null),
  ]);
  const trs = trRes && trRes.ok ? await trRes.json() : [];
  const recs = recRes && recRes.ok ? await recRes.json() : [];
  const avs = avRes && avRes.ok ? await avRes.json() : [];
  if (bootTrSeq === state.trReqSeq) {
    state.trTotal = readTotalHeader(trRes, trs.length);
    trs.reverse().forEach((tr) => prependTranscript(tr, true));
    if (Array.isArray(trs) && trs.length < 150) state.trReachedEnd = true;
    document.getElementById("cnt-tr").textContent = (state.trTotal !== null ? state.trTotal : state.counts.tr).toLocaleString();
    updateDbStatusLabel("tr-db-status", state.counts.tr, state.trTotal, state.trReachedEnd);
  }
  if (bootRecSeq === state.recReqSeq) {
    state.recTotal = readTotalHeader(recRes, recs.length);
    recs.reverse().forEach((r) => prependRecording(r, true));
    if (Array.isArray(recs) && recs.length < 120) state.recReachedEnd = true;
    document.getElementById("cnt-rec").textContent = (state.recTotal !== null ? state.recTotal : state.counts.rec).toLocaleString();
    updateDbStatusLabel("rec-db-status", state.counts.rec, state.recTotal, state.recReachedEnd);
  }
  if (bootAvSeq === state.avReqSeq) {
    state.avTotal = readTotalHeader(avRes, avs.length);
    avs.reverse().forEach((av) => prependAviation(av, true));
    if (Array.isArray(avs) && avs.length < 150) state.avReachedEnd = true;
    document.getElementById("cnt-av").textContent = (state.avTotal !== null ? state.avTotal : state.counts.av).toLocaleString();
    updateDbStatusLabel("av-db-status", state.counts.av, state.avTotal, state.avReachedEnd);
  }
  renderTimeline();
  renderFlightBoard();
  applyTranscriptFilter();
  setInterval(refreshMeta, 2500);
}

boot();

// ===== Aviation Pro Features: METAR Weather, Priority Scanner, Polar ADS-B Radar & Ruler Pan =====
function calcFlightDistNm(callsign) {
  const ac = state.adsb[callsign];
  if (!ac || ac.lat == null || ac.lon == null || state.stationLat == null || state.stationLon == null) return 99999;
  const toRad = (d) => (d * Math.PI) / 180;
  const R = 3440.065; // Earth radius in nautical miles
  const dLat = toRad(ac.lat - state.stationLat);
  const dLon = toRad(ac.lon - state.stationLon);
  const a = Math.sin(dLat / 2) ** 2 + Math.cos(toRad(state.stationLat)) * Math.cos(toRad(ac.lat)) * Math.sin(dLon / 2) ** 2;
  return 2 * R * Math.atan2(Math.sqrt(a), Math.sqrt(1 - a));
}

async function refreshWeather() {
  const ribbon = document.getElementById("metar-ribbon");
  if (!ribbon) return;
  try {
    const data = await fetch("/api/weather").then((r) => r.json());
    const aps = data.airports || [];
    if (!aps.length) { ribbon.classList.add("hidden"); return; }
    const chips = aps.map((m) => {
      const id = m.icaoId || m.stationId || "";
      const wdir = m.wdir != null ? String(m.wdir).padStart(3, "0") : "VRB";
      const wspd = m.wspd != null ? `${m.wspd}KT` : "";
      const temp = m.temp != null ? `${Math.round(m.temp)}°C` : "";
      const qnh = m.altim != null ? `Q${Math.round(m.altim)}` : "";
      return `${id} ${wdir}${wspd} ${qnh} ${temp}`.trim();
    });
    ribbon.textContent = "METAR " + chips.join(" · ");
    ribbon.title = aps.map((m) => m.rawOb || "").filter(Boolean).join("\n");
    ribbon.classList.remove("hidden");
  } catch {}
}
setInterval(refreshWeather, 600_000);

// Multi-channel Priority Scanner Mode
let scannerHoldUntil = 0;
document.getElementById("btn-scanner")?.addEventListener("click", (e) => {
  state.scannerActive = !state.scannerActive;
  e.currentTarget.classList.toggle("scan-active", state.scannerActive);
});
setInterval(() => {
  if (!state.scannerActive || Date.now() < scannerHoldUntil) return;
  const activeCh = state.channels.find((c) => c.squelch_open && !String(c.mode || "").match(/acars|vdl2/i));
  if (activeCh && activeCh.freq_hz !== state.tunedFreqHz) {
    tuneTo(activeCh.device_id, activeCh.freq_hz, activeCh.mode || "am");
    scannerHoldUntil = Date.now() + 2500;
  }
}, 500);

// HiDPI ATC Radar: Interactive Dark Leaflet Map + Classic Polar STARS/TRACON Scope
let radarRangeNm = 60;
let radarViewMode = localStorage.getItem("oaw_radar_mode") || "map";
let radarSweepDeg = 0;
let radarHitTargets = [];
let radarAnimTimer = null;
let radarMap = null;
let radarTileLayer = null;
let radarTileSource = localStorage.getItem("oaw_radar_tile") || "osm";
let radarMapMarkers = new Map();
let radarMapRings = [];
let radarStationMarker = null;

const RADAR_TILES = {
  osm: {
    url: "https://tile.openstreetmap.org/{z}/{x}/{y}.png",
    opts: { maxZoom: 18, attribution: "&copy; <a href=\"https://www.openstreetmap.org/copyright\">OpenStreetMap</a> contributors" },
    invert: true,
  },
  arcgis: {
    url: "https://server.arcgisonline.com/ArcGIS/rest/services/Canvas/World_Dark_Gray_Base/MapServer/tile/{z}/{y}/{x}",
    opts: { maxZoom: 16, attribution: "&copy; Esri" },
    invert: false,
  },
  carto: {
    url: "https://{s}.basemaps.cartocdn.com/dark_all/{z}/{x}/{y}{r}.png",
    opts: { subdomains: "abcd", maxZoom: 18, attribution: "&copy; <a href=\"https://www.openstreetmap.org/copyright\">OpenStreetMap</a> contributors &copy; CARTO" },
    invert: false,
  },
};

function applyRadarTileLayer() {
  if (!radarMap) return;
  if (radarTileLayer) { radarTileLayer.remove(); radarTileLayer = null; }
  const pane = radarMap.getPane("tilePane");
  const cfg = RADAR_TILES[radarTileSource];
  if (pane) pane.classList.toggle("map-invert-dark", !!cfg?.invert);
  if (cfg) {
    radarTileLayer = L.tileLayer(cfg.url, cfg.opts).addTo(radarMap);
  }
}

function ensureRadarMap() {
  if (radarMap || typeof L === "undefined") return radarMap;
  const el = document.getElementById("radar-map");
  if (!el) return null;
  const hasStation = state.stationLat != null && state.stationLon != null;
  const lat0 = hasStation ? state.stationLat : 0;
  const lon0 = hasStation ? state.stationLon : 0;
  radarMap = L.map(el, {
    center: [lat0, lon0],
    zoom: hasStation ? 8 : 2,
    zoomControl: true,
    attributionControl: true,
  });
  applyRadarTileLayer();
  drawRadarMapRings();
  return radarMap;
}

function drawRadarMapRings() {
  if (!radarMap || state.stationLat == null || state.stationLon == null) return;
  for (const r of radarMapRings) r.remove();
  radarMapRings = [];
  if (radarStationMarker) { radarStationMarker.remove(); radarStationMarker = null; }
  const lat0 = state.stationLat, lon0 = state.stationLon;
  radarStationMarker = L.circleMarker([lat0, lon0], {
    radius: 5, color: "#34d399", fillColor: "#10b981", fillOpacity: 0.9, weight: 2,
  }).bindTooltip("Station").addTo(radarMap);
  for (const km of [50, 100, 200, 300]) {
    const c = L.circle([lat0, lon0], {
      radius: km * 1000,
      color: "rgba(52, 211, 153, 0.25)",
      weight: 1,
      dashArray: "4 6",
      fill: false,
      interactive: false,
    }).addTo(radarMap);
    radarMapRings.push(c);
  }
}

function fitRadarMapToRange(nm) {
  if (!radarMap || state.stationLat == null || state.stationLon == null) return;
  const km = nm * 1.852;
  const dLat = km / 111.0;
  const dLon = km / (111.0 * Math.max(0.2, Math.cos((state.stationLat * Math.PI) / 180)));
  radarMap.fitBounds([
    [state.stationLat - dLat, state.stationLon - dLon],
    [state.stationLat + dLat, state.stationLon + dLon],
  ], { animate: false, padding: [10, 10] });
}

function renderRadarMap() {
  const tab = document.getElementById("tab-radar");
  if (!tab || !tab.classList.contains("active") || radarViewMode !== "map") return;
  const map = ensureRadarMap();
  if (!map) return;
  if (radarMapRings.length === 0 && state.stationLat != null && state.stationLon != null) {
    drawRadarMapRings();
    fitRadarMapToRange(radarRangeNm);
  }
  const seen = new Set();
  let count = 0;
  let maxKm = 0;
  for (const [cs, ac] of Object.entries(state.adsb || {})) {
    if (ac.lat == null || ac.lon == null) continue;
    seen.add(cs);
    count++;
    const distNm = calcFlightDistNm(cs);
    const distKm = distNm < 90000 ? distNm * 1.852 : 0;
    if (distKm > maxKm) maxKm = distKm;
    const hasVhf = state.flights.has(cs);
    const isEmerg = ["7700", "7600", "7500"].includes(String(ac.squawk || ""));
    const color = isEmerg ? "#f43f5e" : hasVhf ? "#fbbf24" : "#34d399";
    const trk = Number.isFinite(ac.track) ? Math.round(ac.track) : 0;
    const altStr = ac.alt_baro != null ? `FL${Math.round(ac.alt_baro / 100)}` : "";
    const gsStr = ac.gs != null ? `${Math.round(ac.gs)}kt` : "";
    const disp = fmtFlightCode(cs);
    const html = `<div class="ac-marker"><svg viewBox="0 0 24 24" style="transform:rotate(${trk}deg);fill:${color}"><path d="M12 2l2.2 7.2L21 12l-6.8 1.8L12 22l-2.2-8.2L3 12l6.8-2.8z"/></svg><span class="ac-marker-lbl" style="border-color:${color}66"><b style="color:${color}">${escapeHtml(disp)}</b> ${escapeHtml(altStr)}</span></div>`;
    const icon = L.divIcon({ className: "ac-marker-wrap", html, iconSize: [18, 18], iconAnchor: [9, 9] });
    const tipText = `${disp} (${cs}) · ${ac.alt_baro != null ? ac.alt_baro + " ft" : "?"} · ${gsStr} · ${trk}°${distKm > 0 ? " · " + distKm.toFixed(0) + " km" : ""}`;
    const existing = radarMapMarkers.get(cs);
    if (existing) {
      existing.setLatLng([ac.lat, ac.lon]);
      existing.setIcon(icon);
      existing.setTooltipContent(tipText);
    } else {
      const m = L.marker([ac.lat, ac.lon], { icon }).addTo(map);
      m.bindTooltip(tipText, { direction: "top" });
      m.on("click", () => {
        const inp = document.getElementById("flt-search");
        if (inp) {
          inp.value = cs;
          state.fltFilter = cs;
        }
        document.querySelector('.feed-tab[data-tab="flights"]')?.click();
        renderFlightBoard(true);
      });
      radarMapMarkers.set(cs, m);
    }
  }
  for (const [cs, m] of radarMapMarkers.entries()) {
    if (!seen.has(cs)) {
      m.remove();
      radarMapMarkers.delete(cs);
    }
  }
  const stEl = document.getElementById("radar-stats");
  if (stEl) stEl.textContent = `${radarRangeNm} NM · ${count} targets${maxKm > 0 ? " · max " + maxKm.toFixed(0) + " km" : ""}`;
}

function syncRadarViewMode() {
  const tab = document.getElementById("tab-radar");
  const mapEl = document.getElementById("radar-map");
  const scopeEl = document.getElementById("radar-scope-box");
  const btnMap = document.getElementById("btn-radar-map");
  const btnScope = document.getElementById("btn-radar-scope");
  const isMap = radarViewMode === "map";
  mapEl?.classList.toggle("hidden", !isMap);
  scopeEl?.classList.toggle("hidden", isMap);
  btnMap?.classList.toggle("active", isMap);
  btnScope?.classList.toggle("active", !isMap);
  if (!tab || !tab.classList.contains("active")) return;
  if (isMap) {
    ensureRadarMap();
    setTimeout(() => { radarMap?.invalidateSize(); renderRadarMap(); }, 60);
  } else {
    renderRadarScope();
    startRadarAnim();
  }
}

const radarTileSel = document.getElementById("radar-tile-select");
if (radarTileSel) {
  radarTileSel.value = radarTileSource;
  radarTileSel.onchange = (e) => {
    radarTileSource = e.target.value;
    localStorage.setItem("oaw_radar_tile", radarTileSource);
    applyRadarTileLayer();
  };
}

document.getElementById("btn-radar-map")?.addEventListener("click", () => {
  radarViewMode = "map";
  localStorage.setItem("oaw_radar_mode", "map");
  syncRadarViewMode();
});
document.getElementById("btn-radar-scope")?.addEventListener("click", () => {
  radarViewMode = "scope";
  localStorage.setItem("oaw_radar_mode", "scope");
  syncRadarViewMode();
});

document.getElementById("flt-sort")?.addEventListener("change", () => renderFlightBoard(true));
document.querySelectorAll(".radar-rng-btn").forEach((btn) => {
  btn.addEventListener("click", () => {
    radarRangeNm = parseInt(btn.dataset.nm, 10) || 60;
    document.querySelectorAll(".radar-rng-btn").forEach((b) => b.classList.toggle("active", b === btn));
    if (radarViewMode === "map") {
      fitRadarMapToRange(radarRangeNm);
      renderRadarMap();
    } else {
      renderRadarScope();
    }
  });
});

document.getElementById("radar-canvas")?.addEventListener("click", (e) => {
  const canvas = e.currentTarget;
  const rect = canvas.getBoundingClientRect();
  const scaleX = 340 / Math.max(1, rect.width);
  const scaleY = 340 / Math.max(1, rect.height);
  const mx = (e.clientX - rect.left) * scaleX;
  const my = (e.clientY - rect.top) * scaleY;
  let best = null, bestD = 18;
  for (const t of radarHitTargets) {
    const d = Math.hypot(mx - t.x, my - t.y);
    if (d < bestD) { bestD = d; best = t; }
  }
  if (best) {
    const inp = document.getElementById("flt-search");
    if (inp) {
      inp.value = inp.value.trim().toUpperCase() === best.cs ? "" : best.cs;
      state.fltFilter = inp.value;
      renderFlightBoard(true);
    }
  }
});

function startRadarAnim() {
  if (radarAnimTimer) return;
  radarAnimTimer = setInterval(() => {
    const tab = document.getElementById("tab-radar");
    if (!tab || !tab.classList.contains("active") || radarViewMode !== "scope") {
      clearInterval(radarAnimTimer);
      radarAnimTimer = null;
      return;
    }
    radarSweepDeg = (radarSweepDeg + 3) % 360;
    renderRadarScope();
  }, 120);
}

document.getElementById("btn-toggle-radar")?.addEventListener("click", () => {
  document.querySelector('.feed-tab[data-tab="radar"]')?.click();
});

function renderRadarScope() {
  const tab = document.getElementById("tab-radar");
  const canvas = document.getElementById("radar-canvas");
  if (!tab || !tab.classList.contains("active") || radarViewMode !== "scope" || !canvas) return;

  const dpr = Math.min(window.devicePixelRatio || 1, 2);
  const cssSize = 340;
  if (canvas.width !== cssSize * dpr || canvas.height !== cssSize * dpr) {
    canvas.width = cssSize * dpr;
    canvas.height = cssSize * dpr;
  }
  const ctx = canvas.getContext("2d");
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  const W = cssSize, H = cssSize, cx = W / 2, cy = H / 2, R = W / 2 - 22;
  ctx.clearRect(0, 0, W, H);

  // Subtle rotating phosphor radar sweep cone
  const sweepRad = ((radarSweepDeg - 90) * Math.PI) / 180;
  const trailSpan = 0.55;
  ctx.save();
  ctx.beginPath();
  ctx.moveTo(cx, cy);
  ctx.arc(cx, cy, R, sweepRad - trailSpan, sweepRad);
  ctx.closePath();
  const sweepGrad = ctx.createRadialGradient(cx, cy, 4, cx, cy, R);
  sweepGrad.addColorStop(0, "rgba(16, 185, 129, 0.02)");
  sweepGrad.addColorStop(1, "rgba(16, 185, 129, 0.14)");
  ctx.fillStyle = sweepGrad;
  ctx.fill();
  ctx.strokeStyle = "rgba(52, 211, 153, 0.38)";
  ctx.lineWidth = 1;
  ctx.beginPath();
  ctx.moveTo(cx, cy);
  ctx.lineTo(cx + Math.cos(sweepRad) * R, cy + Math.sin(sweepRad) * R);
  ctx.stroke();
  ctx.restore();

  // Concentric dashed range rings (1/3, 2/3, 3/3) + inline NM labels
  ctx.save();
  ctx.setLineDash([3, 4]);
  ctx.strokeStyle = "rgba(16, 185, 129, 0.24)";
  ctx.lineWidth = 1;
  const ringFracs = [1 / 3, 2 / 3, 1.0];
  ctx.font = "9px ui-monospace, SFMono-Regular, Menlo, monospace";
  ctx.fillStyle = "rgba(110, 231, 183, 0.55)";
  ctx.textAlign = "left";
  for (const frac of ringFracs) {
    const rr = R * frac;
    ctx.beginPath();
    ctx.arc(cx, cy, rr, 0, Math.PI * 2);
    ctx.stroke();
    const nm = Math.round(radarRangeNm * frac);
    ctx.fillText(`${nm}`, cx + 3, cy - rr + 10);
  }
  ctx.setLineDash([]);

  // Crosshair radials (0/90/180/270) + diagonal 45 deg faint radials
  ctx.strokeStyle = "rgba(16, 185, 129, 0.14)";
  for (let deg = 0; deg < 180; deg += 45) {
    const rad = (deg * Math.PI) / 180;
    ctx.beginPath();
    ctx.moveTo(cx - Math.cos(rad) * R, cy - Math.sin(rad) * R);
    ctx.lineTo(cx + Math.cos(rad) * R, cy + Math.sin(rad) * R);
    ctx.stroke();
  }

  // Outer compass degree ticks & cardinal/30-deg labels
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";
  for (let deg = 0; deg < 360; deg += 10) {
    const rad = ((deg - 90) * Math.PI) / 180;
    const major = deg % 30 === 0;
    const r0 = major ? R - 6 : R - 3;
    ctx.strokeStyle = major ? "rgba(52, 211, 153, 0.48)" : "rgba(52, 211, 153, 0.2)";
    ctx.beginPath();
    ctx.moveTo(cx + Math.cos(rad) * r0, cy + Math.sin(rad) * r0);
    ctx.lineTo(cx + Math.cos(rad) * R, cy + Math.sin(rad) * R);
    ctx.stroke();
    if (major) {
      const lbl = deg === 0 ? "N" : deg === 90 ? "E" : deg === 180 ? "S" : deg === 270 ? "W" : String(deg / 10).padStart(2, "0");
      ctx.fillStyle = deg % 90 === 0 ? "rgba(167, 243, 208, 0.85)" : "rgba(110, 231, 183, 0.45)";
      ctx.font = deg % 90 === 0 ? "bold 10px ui-monospace, monospace" : "8.5px ui-monospace, monospace";
      ctx.fillText(lbl, cx + Math.cos(rad) * (R + 12), cy + Math.sin(rad) * (R + 12));
    }
  }

  // Station center diamond
  ctx.strokeStyle = "rgba(52, 211, 153, 0.85)";
  ctx.fillStyle = "rgba(16, 185, 129, 0.35)";
  ctx.beginPath();
  ctx.moveTo(cx, cy - 4); ctx.lineTo(cx + 4, cy); ctx.lineTo(cx, cy + 4); ctx.lineTo(cx - 4, cy);
  ctx.closePath();
  ctx.fill();
  ctx.stroke();
  ctx.restore();

  const lat0 = state.stationLat, lon0 = state.stationLon;
  if (lat0 == null || lon0 == null) return;
  const cosLat = Math.cos((lat0 * Math.PI) / 180);

  // Gather & sort targets (prioritize emergency & VHF-active so they get prime label slots)
  const targets = [];
  for (const [cs, ac] of Object.entries(state.adsb || {})) {
    if (ac.lat == null || ac.lon == null) continue;
    const dyNm = (ac.lat - lat0) * 60.0;
    const dxNm = (ac.lon - lon0) * 60.0 * cosLat;
    const distNm = Math.hypot(dxNm, dyNm);
    if (distNm > radarRangeNm * 1.03) continue;
    const px = cx + (dxNm / radarRangeNm) * R;
    const py = cy - (dyNm / radarRangeNm) * R;
    const isEmerg = ["7700", "7600", "7500"].includes(String(ac.squawk || ""));
    const hasVhf = state.flights.has(cs);
    targets.push({ cs, ac, px, py, distNm, isEmerg, hasVhf, prio: isEmerg ? 0 : hasVhf ? 1 : 2 });
  }
  targets.sort((a, b) => a.prio - b.prio || a.distNm - b.distNm);

  const placedBoxes = [{ x: cx - 10, y: cy - 10, w: 20, h: 20 }];
  const overlaps = (b) => placedBoxes.some((p) => !(b.x + b.w < p.x || b.x > p.x + p.w || b.y + b.h < p.y || b.y > p.y + p.h));
  const candidateOffsets = [
    [12, -14], [12, 6], [-66, -14], [-66, 6],
    [18, -26], [18, 18], [-72, -26], [-72, 18],
    [0, -30], [0, 22], [30, -10], [-82, -10],
  ];

  radarHitTargets = [];
  for (const t of targets) {
    const { cs, ac, px, py, isEmerg, hasVhf } = t;
    const col = isEmerg ? "#f43f5e" : hasVhf ? "#fbbf24" : "#34d399";
    radarHitTargets.push({ cs, x: px, y: py });

    // Speed/heading leader vector
    if (ac.track != null) {
      const trkRad = ((ac.track - 90) * Math.PI) / 180;
      const vecLen = Math.min(22, Math.max(8, ((ac.gs || 160) / 220) * 14));
      ctx.strokeStyle = col;
      ctx.globalAlpha = 0.65;
      ctx.lineWidth = 1.1;
      ctx.beginPath();
      ctx.moveTo(px, py);
      ctx.lineTo(px + Math.cos(trkRad) * vecLen, py + Math.sin(trkRad) * vecLen);
      ctx.stroke();
      ctx.globalAlpha = 1.0;

      // Rotated aircraft chevron
      ctx.save();
      ctx.translate(px, py);
      ctx.rotate(trkRad + Math.PI / 2);
      ctx.fillStyle = col;
      ctx.beginPath();
      ctx.moveTo(0, -5);
      ctx.lineTo(3.8, 4.2);
      ctx.lineTo(0, 2.2);
      ctx.lineTo(-3.8, 4.2);
      ctx.closePath();
      ctx.fill();
      ctx.restore();
    } else {
      ctx.fillStyle = col;
      ctx.beginPath();
      ctx.arc(px, py, isEmerg ? 4 : 3, 0, Math.PI * 2);
      ctx.fill();
    }

    // 2-line STARS ATC data block with automatic collision avoidance + leader line
    const dispCs = fmtFlightCode(cs);
    const altStr = ac.alt_baro != null ? String(Math.max(0, Math.round(ac.alt_baro / 100))).padStart(3, "0") : "---";
    const gsStr = ac.gs != null ? `${Math.round(ac.gs)}k` : "";
    const line2 = `${altStr} ${gsStr}`.trim();
    const boxW = Math.max(dispCs.length, line2.length) * 6.2 + 8;
    const boxH = 22;

    let chosen = null;
    for (const [ox, oy] of candidateOffsets) {
      const bx = Math.max(8, Math.min(W - boxW - 8, px + ox));
      const by = Math.max(8, Math.min(H - boxH - 8, py + oy));
      const box = { x: bx, y: by, w: boxW, h: boxH };
      if (!overlaps(box)) { chosen = box; break; }
    }
    if (!chosen) {
      chosen = { x: Math.max(8, Math.min(W - boxW - 8, px + 14)), y: Math.max(8, Math.min(H - boxH - 8, py - 12)), w: boxW, h: boxH };
    }
    placedBoxes.push(chosen);

    // Crisp leader line from aircraft to data block
    const anchorX = chosen.x + (chosen.x > px ? 0 : chosen.w);
    const anchorY = chosen.y + chosen.h / 2;
    ctx.strokeStyle = col;
    ctx.globalAlpha = 0.45;
    ctx.lineWidth = 0.85;
    ctx.beginPath();
    ctx.moveTo(px, py);
    ctx.lineTo(anchorX, anchorY);
    ctx.stroke();
    ctx.globalAlpha = 1.0;

    // Subtle dark pill behind text so labels stay razor-sharp over rings
    ctx.fillStyle = "rgba(5, 10, 12, 0.78)";
    ctx.fillRect(chosen.x, chosen.y, chosen.w, chosen.h);

    ctx.textAlign = "left";
    ctx.textBaseline = "top";
    ctx.fillStyle = col;
    ctx.font = "bold 9.5px ui-monospace, SFMono-Regular, Menlo, monospace";
    ctx.fillText(dispCs, chosen.x + 3, chosen.y + 2);
    ctx.fillStyle = "rgba(203, 213, 225, 0.82)";
    ctx.font = "8.5px ui-monospace, SFMono-Regular, Menlo, monospace";
    ctx.fillText(line2, chosen.x + 3, chosen.y + 12);
  }

  const st = document.getElementById("radar-stats");
  if (st) st.textContent = `Range: ${radarRangeNm} NM · ${targets.length} targets`;
}

// Drag-to-pan zoomed waterfall via top frequency ruler
(() => {
  const ruler = document.getElementById("ruler-canvas");
  if (!ruler) return;
  let panDrag = false, panStartX = 0, panStartCenterHz = 0;
  ruler.style.cursor = "grab";
  ruler.addEventListener("pointerdown", (e) => {
    if (state.viewZoom <= 1) return;
    panDrag = true; panStartX = e.clientX; panStartCenterHz = state.viewCenterHz;
    ruler.setPointerCapture(e.pointerId);
    ruler.style.cursor = "grabbing";
  });
  ruler.addEventListener("pointermove", (e) => {
    if (!panDrag) return;
    const dev = state.devices.find((d) => d.id === state.activeDeviceId);
    if (!dev) return;
    const rect = ruler.getBoundingClientRect();
    const spanHz = dev.sample_rate_hz / state.viewZoom;
    const deltaHz = ((e.clientX - panStartX) / Math.max(1, rect.width)) * spanHz;
    const minC = dev.center_freq_hz - dev.sample_rate_hz / 2 + spanHz / 2;
    const maxC = dev.center_freq_hz + dev.sample_rate_hz / 2 - spanHz / 2;
    const oldB = viewBounds();
    state.viewCenterHz = Math.max(minC, Math.min(maxC, panStartCenterHz - deltaHz));
    rescaleWaterfallHistory(oldB, viewBounds());
    drawRuler(); renderPins(); updateCursor();
  });
  const endPan = () => { panDrag = false; ruler.style.cursor = "grab"; };
  ruler.addEventListener("pointerup", endPan);
  ruler.addEventListener("pointercancel", endPan);
})();

// ===== Inline Transcript & Flight Editor (Logged-in Admin on Main View) =====
let editingTr = null;
let pendingEditTr = null;

function rebuildFlightTracker() {
  state.flights.clear();
  for (const tr of state.transcripts) {
    if (tr.flight) updateFlightTracker(tr, true);
  }
  for (const av of state.aviationMsgs || []) {
    if (av.flight) updateFlightTracker(av, true);
  }
  renderFlightBoard(true);
}

function updateTranscriptCardInDom(tr) {
  const card = document.querySelector(`#transcript-list .tr-card[data-tr-id="${CSS.escape(tr.id)}"]`);
  if (!card) return;
  card.dataset.trSearch = `${tr.flight || ""} ${tr.channel_name || ""} ${tr.text || ""}`.toLowerCase();
  const body = card.querySelector(".msg-body");
  if (body) body.innerHTML = renderDialogueHtml(tr.text);
  const meta = card.querySelector(".msg-meta");
  if (meta) {
    meta.querySelectorAll(".flt-badge").forEach((el) => el.remove());
    const badges = splitFlights(tr.flight);
    for (let i = badges.length - 1; i >= 0; i--) {
      const sp = document.createElement("span");
      sp.className = "flt-badge";
      sp.dataset.icao = badges[i];
      sp.title = badges[i];
      sp.textContent = `✈ ${fmtFlightCode(badges[i])}`;
      meta.prepend(sp);
    }
  }
  const starBtn = card.querySelector(".btn-clip");
  if (starBtn && (starBtn.textContent === "★" || starBtn.textContent === "☆")) {
    starBtn.textContent = state.bookmarks.has(tr.id) ? "★" : "☆";
  }
}

function closeEditTranscriptModal() {
  editingTr = null;
  document.getElementById("edit-tr-modal")?.classList.add("hidden");
}

function openEditTranscriptModal(tr) {
  if (!tr) return;
  if (!state.isAdmin) {
    // Open Settings/Admin Login modal directly so user can sign in and edit
    pendingEditTr = tr;
    document.getElementById("settings-modal")?.classList.remove("hidden");
    const msg = document.getElementById("login-msg-inline");
    if (msg) msg.textContent = window.t("edit_login_req");
    document.getElementById("login-pw-inline")?.focus();
    return;
  }
  editingTr = tr;
  const modal = document.getElementById("edit-tr-modal");
  const metaEl = document.getElementById("edit-tr-meta");
  const fltEl = document.getElementById("edit-tr-flight");
  const txtEl = document.getElementById("edit-tr-text");
  const bmEl = document.getElementById("edit-tr-bm");
  const playEl = document.getElementById("edit-tr-play");
  const msgEl = document.getElementById("edit-tr-msg");
  if (!modal || !fltEl || !txtEl) return;

  metaEl.textContent = `${tr.channel_name} · ${(tr.freq_hz / 1e6).toFixed(3)} MHz · ${fmtTime(tr.timestamp)} · ${(Number(tr.duration_secs) || 0).toFixed(1)}s`;
  fltEl.value = tr.flight || "";
  txtEl.value = tr.text || "";
  if (bmEl) bmEl.checked = true;
  if (msgEl) msgEl.textContent = "";
  if (playEl) {
    if (tr.audio_url) {
      playEl.classList.remove("hidden");
      playEl.onclick = () => window.playRecording(tr.audio_url, tr.channel_name);
    } else {
      playEl.classList.add("hidden");
    }
  }
  modal.classList.remove("hidden");
  txtEl.focus();
}

async function saveEditTranscriptModal() {
  if (!editingTr) return;
  const tr = editingTr;
  const fltRaw = document.getElementById("edit-tr-flight")?.value || "";
  const txtRaw = (document.getElementById("edit-tr-text")?.value || "").trim();
  const bm = !!document.getElementById("edit-tr-bm")?.checked;
  const msgEl = document.getElementById("edit-tr-msg");
  if (!txtRaw) {
    if (msgEl) msgEl.textContent = window.t("edit_tr_empty");
    return;
  }
  if (msgEl) msgEl.textContent = window.t("edit_tr_saving");
  try {
    const r = await fetch(`/api/transcripts/${encodeURIComponent(tr.id)}`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        verified_text: txtRaw,
        flight: fltRaw,
        bookmarked: bm,
      }),
    });
    if (r.status === 401 || r.status === 403) {
      state.isAdmin = false;
      closeEditTranscriptModal();
      await refreshMeta();
      openEditTranscriptModal(tr);
      return;
    }
    if (!r.ok) {
      if (msgEl) msgEl.textContent = `Save failed (${r.status})`;
      return;
    }
    const res = await r.json();
    tr.text = res.text || txtRaw;
    tr.flight = res.flight || null;
    if (bm) state.bookmarks.add(tr.id);
    else state.bookmarks.delete(tr.id);
    localStorage.setItem("oaw_bookmarks", JSON.stringify(Array.from(state.bookmarks)));

    updateTranscriptCardInDom(tr);
    applyTranscriptFilter();
    rebuildFlightTracker();
    renderTimeline();
    if (state.tlSelectedId === tr.id) showInspector(tr, false);
    closeEditTranscriptModal();
  } catch (e) {
    if (msgEl) msgEl.textContent = "Network error";
  }
}

document.getElementById("edit-tr-close")?.addEventListener("click", closeEditTranscriptModal);
document.getElementById("edit-tr-cancel")?.addEventListener("click", closeEditTranscriptModal);
document.getElementById("edit-tr-backdrop")?.addEventListener("click", closeEditTranscriptModal);
document.getElementById("edit-tr-save")?.addEventListener("click", saveEditTranscriptModal);
document.getElementById("edit-tr-modal")?.addEventListener("keydown", (e) => {
  if (e.key === "Escape") closeEditTranscriptModal();
  if ((e.ctrlKey || e.metaKey) && e.key === "Enter") saveEditTranscriptModal();
});
