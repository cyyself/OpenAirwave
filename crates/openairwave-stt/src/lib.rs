use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use openairwave_core::{LlmConfig, SttConfig, TranscriptEntry};
use parking_lot::RwLock;
use reqwest::multipart;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use uuid::Uuid;

/// Async client for OpenAI-compatible Speech-to-Text APIs with built-in backpressure
/// (prevents thundering-herd queue pileups & cascade timeouts on local GPU servers).
#[derive(Clone)]
pub struct SttClient {
    config: Arc<RwLock<SttConfig>>,
    http: reqwest::Client,
    /// Limits active in-flight HTTP requests to 1 (prevents GPU queue buildup).
    in_flight: Arc<Semaphore>,
    /// Limits total waiting + in-flight requests to 16 (drops stale backlog instead of timing out).
    queue_slots: Arc<Semaphore>,
}

#[derive(Debug, Deserialize)]
struct TranscriptionResponse {
    text: String,
}

impl SttClient {
    pub fn new(config: SttConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(config.timeout_secs.max(5)))
            .build()?;
        Ok(Self {
            config: Arc::new(RwLock::new(config)),
            http,
            in_flight: Arc::new(Semaphore::new(1)),
            queue_slots: Arc::new(Semaphore::new(16)),
        })
    }

    pub fn is_enabled(&self) -> bool {
        let cfg = self.config.read();
        cfg.enabled && !cfg.endpoint.is_empty()
    }

    pub fn config(&self) -> SttConfig {
        self.config.read().clone()
    }

    pub fn update_config(&self, new_cfg: SttConfig) {
        *self.config.write() = new_cfg;
    }

    pub async fn transcribe_wav(
        &self,
        wav_bytes: Vec<u8>,
        channel_id: &str,
        channel_name: &str,
        freq_hz: i64,
        duration_secs: f32,
        recording_ended_at: DateTime<Utc>,
        recording_id: Option<String>,
        audio_url: Option<String>,
        custom_prompt: Option<&str>,
    ) -> Result<TranscriptEntry> {
        // Non-blocking backpressure: if 16 clips are already queued, drop gracefully rather than cascade-timing out
        let _q_permit = self
            .queue_slots
            .try_acquire()
            .map_err(|_| anyhow!("STT queue full (16 pending); skipping overflow clip"))?;
        let _run_permit = self
            .in_flight
            .acquire()
            .await
            .map_err(|_| anyhow!("STT semaphore closed"))?;

        let cfg = self.config.read().clone();
        let t0 = Instant::now();
        let wav_16k = resample_wav_to_16k(&wav_bytes).unwrap_or(wav_bytes);
        let file_part = multipart::Part::bytes(wav_16k)
            .file_name("atc_clip.wav")
            .mime_str("audio/wav")?;

        let mut form = multipart::Form::new()
            .part("file", file_part)
            .text("model", cfg.model.clone())
            .text("response_format", "json");

        if !cfg.language.is_empty() && cfg.language != "auto" {
            form = form.text("language", cfg.language.clone());
        }

        let prompt = custom_prompt
            .filter(|s| !s.is_empty())
            .unwrap_or(&cfg.default_prompt);
        if !prompt.is_empty() {
            form = form.text("prompt", prompt.to_string());
        }

        let mut req = self
            .http
            .post(&cfg.endpoint)
            .timeout(Duration::from_secs(cfg.timeout_secs.clamp(4, 120)))
            .multipart(form);
        if let Some(ref key) = cfg.api_key {
            if !key.is_empty() {
                req = req.bearer_auth(key);
            }
        }

        let resp = req.send().await?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(anyhow!("STT API returned {status}: {body}"));
        }

        let parsed: TranscriptionResponse = serde_json::from_str(&body)
            .unwrap_or_else(|_| TranscriptionResponse { text: body.trim().to_string() });

        Ok(TranscriptEntry {
            id: Uuid::new_v4().to_string(),
            recording_id,
            channel_id: channel_id.to_string(),
            channel_name: channel_name.to_string(),
            freq_hz,
            timestamp: recording_ended_at,
            duration_secs,
            text: parsed.text.trim().to_string(),
            flight: None,
            audio_url,
            latency_ms: t0.elapsed().as_millis() as u64,
        })
    }
}

/// Optional OpenAI-compatible LLM post-processor (e.g. DeepSeek-Flash) that extracts standard
/// ICAO/IATA flight callsigns (e.g. `UAL0179`, `BAW0197`, `ANA0719`) and cleans VHF phonetic
/// homophones while strictly preserving the original spoken language.
pub struct LlmClient {
    http: reqwest::Client,
    cfg: RwLock<LlmConfig>,
    in_flight: Arc<Semaphore>,
}

/// Strict ICAO commercial callsign validator:
/// 3 ASCII letters + 1..=4 digits + optional 0..=1 trailing letter, excluding ATC/facility/month tokens.
pub fn is_valid_icao_callsign(s: &str) -> bool {
    if !(4..=8).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    let b = s.as_bytes();
    if !(b[0].is_ascii_uppercase() && b[1].is_ascii_uppercase() && b[2].is_ascii_uppercase()) {
        return false;
    }
    let prefix = &s[..3];
    let forbidden = matches!(
        prefix,
        "RWY" | "QNH" | "ALT" | "HDG" | "SPD" | "VOR" | "ILS" | "NDB" | "DME" | "SQK"
            | "NUL" | "NON" | "APP" | "APN" | "DEP" | "TWR" | "GND" | "DEL" | "ACC"
            | "VDL" | "ATC" | "RVR" | "CAT" | "SID" | "STD" | "STA" | "ETD" | "ETA"
            | "UTC" | "SSR" | "VFR" | "IFR" | "FIR" | "TMA" | "CTR" | "TRK" | "CRS"
            | "HPA" | "VHF" | "UHF" | "COM" | "NAV" | "MAX" | "MIN"
            | "JAN" | "FEB" | "MAR" | "APR" | "JUN" | "JUL" | "AUG" | "SEP" | "OCT" | "NOV" | "DEC"
    );
    if forbidden {
        return false;
    }
    let rest = &b[3..];
    let digit_end = rest.iter().take_while(|c| c.is_ascii_digit()).count();
    (1..=4).contains(&digit_end)
        && (digit_end == rest.len()
            || (digit_end + 1 == rest.len() && rest[digit_end].is_ascii_uppercase()))
}

#[derive(Debug, Clone)]
pub struct LlmCallTrace {
    pub model: String,
    pub system_prompt: String,
    pub user_prompt: String,
    pub thinking: Option<String>,
    pub raw_output: String,
    pub parsed_flight: Option<String>,
    pub parsed_text: String,
    pub latency_ms: u64,
}

#[derive(Debug, Clone)]
pub struct LlmEnrichResult {
    pub flight: Option<String>,
    pub text: String,
    pub trace: Option<LlmCallTrace>,
}

#[derive(Deserialize)]
struct ChatResp {
    choices: Vec<ChatChoice>,
}
#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMsg,
}
#[derive(Deserialize)]
struct ChatMsg {
    content: Option<String>,
    #[serde(default, alias = "reasoning")]
    reasoning_content: Option<String>,
}
#[derive(Deserialize)]
struct AtcJson {
    #[serde(default)]
    flights: Option<Vec<String>>,
    #[serde(default)]
    flight: Option<String>,
    text: Option<String>,
}

pub const DEFAULT_ATC_SYSTEM_PROMPT: &str = "You are an expert aviation VHF ATC transcript decoder. Given a channel name, recent same-frequency dialogue context (last 60s), optional live nearby ADS-B callsigns, and the new raw ASR transcript:\n\
1. Extract ALL complete aircraft flight callsigns addressed in the transmission into standard ICAO codes (MUST contain digits; NEVER output bare airline prefixes like CSN or CHH without flight numbers!). A single transmission may address two or more aircraft back-to-back (return all of them in order). Use 'Nearby live ADS-B callsigns' ONLY as soft disambiguation when audio digits are clearly garbled — NEVER overwrite a clearly spoken callsign (e.g. a parked/ground or distant aircraft absent from ADS-B) with an adjacent airborne callsign. Inherit from Recent Context on direct readbacks.\n\
   Airline telephony -> ICAO reference (non-exhaustive):\n\
   白鹭/厦航=CXA, 东方/东航=CES, 国航=CCA, 南方/南航=CSN, 海南/海航=CHH, 深圳/深航=CSZ, 四川/川航=CSC, 山东/山航=CDG, 上海/上航=CSH, 春秋/Air Spring=CQH, 吉祥=DKH, 顺丰=CSS, 邮政/中邮=CYZ, 联航=CUA, 中货航=CKK, 扬子江/金鹏=YZR, 首都=CBJ, 渤海/天津=GCR, 祥鹏=LKE, 西部=CHB, 西藏=TBA, 河北=HBH, 青岛=QDA, 锦绣/成都=UEA, 长龙=CDC, 奥凯=OKA, 瑞丽=RLH, 九元=JYH, 东海=EPA, 涌泉/榕城/福州=FZA, 赣翔/江西=CJX, 昆明=KNA, 乌鲁木齐/楼兰=CUH, 华夏=HXA, 龙江=SNG, 多彩贵州=GYZ, 桂林=CGH, 北部湾=CBG, 长安=CGN, 湖南/红土=OTC, 国泰/Cathay=CPA, 紫荆/香港航空=CRK, 快运=HKE, 澳门=AMU, 华航/中华/Dynasty=CAL, 长荣/EVA=EVA, 华信/Mandarin=MDA, 立荣/UNI Air=UIA, 德安/Daily Air=DAC, 星宇/Starlux=SJX, 台湾虎航/Smartcat=TTW, 全日空=ANA, 日航=JAL, 大韩=KAL, 韩亚=AAR, 新航=SIA, 酷航=TGW, 泰航=THA, 马航=MAS, Malindo/Batik=MXD, 亚航=AXM, 越航=HVN, United=UAL, Delta=DAL, American=AAL, Speedbird/British=BAW, Lufthansa=DLH, Air France=AFR, KLM=KLM, Emirates=UAE, Qatar=QTR, FedEx=FDX, UPS=UPS.\n\
2. Normalize aviation phonetics & fix obvious VHF ASR homophone typos while STRICTLY preserving the original spoken language (NEVER translate English to Chinese or Chinese to English!):\n\
   - Chinese aviation digits & homophones: 洞(often misheard as 东/栋)=0, 幺(often misheard as 腰)=1, 两=2, 拐(often misheard as 管/怪/环)=7, 勾=9 (NEVER drop 拐/洞/幺/两/勾 when converting callsigns or altitudes! e.g. 白鹭洞幺拐勾 -> 白鹭0179 / CXA0179, 航向东六东 -> 航向060, 洞五号跑道 -> 05号跑道, 拐五 -> 75, 幺勾洞 -> 190); fix common Chinese VHF homophones: 汤波/同波->通波 (ATIS), 忙降/满江->盲降 (ILS), 拖离->脱离, 极品/鸡坪->机坪, 无边/午边->五边, 放心->放行.\n\
   - ICAO phonetic alphabet: Alpha/Bravo/Charlie/Delta/Echo/Foxtrot/Golf/Hotel/India/Juliett/Kilo/Lima/Mike/November/Oscar/Papa/Quebec/Romeo/Sierra/Tango/Uniform/Victor/Whiskey/X-ray/Yankee/Zulu (fix garbled VHF spellings like Nima->Lima, Lapa->Alpha, keep standard English phonetic names for taxiways/waypoints).\n\
   - ATC facility names MUST be preserved accurately and NEVER substituted for each other: keep 区调/区域/区管 (Area Control), 进近/近场 (Approach), 塔台 (Tower), 地面 (Ground), 放行/许可颁发 (Delivery), 机坪 (Apron) distinct! Even on an Approach channel, a handoff like '联系区调124.35' or '联系区域' MUST stay 区调/区域 and NEVER be rewritten as 进近.\n\
   - Frequency & handoff grounding: ONLY fix a spoken handoff frequency if it is clearly an impossible/garbled VHF slip (e.g. 122.355 -> 122.375); NEVER overwrite a valid adjacent-sector/enroute frequency that is simply outside 'Local ATC frequencies'. International English ATC (e.g. Cathay, Malindo, Philippine, AirAsia, Air Spring, UNI Air, Daily Air, cleared for takeoff/land, descend and maintain) MUST stay in clean standard English.\n\
   - Speaker role labeling (Ground/ATC vs Aircraft): when the raw ASR contains multi-speaker turns (`[S01] ... [S02] ...` or timestamp-separated turns), preserve the turn separation and label each turn `[ATC]` or `[ACFT]` strictly by ATC phraseology (NEVER mechanically map `[S01]`->`[ATC]`):
     * `[ATC]` (controller/ground): puts the aircraft callsign at the START and issues clearances/instructions/handoffs (e.g. `XX进近/塔台/地面/区调雷达看到了`, `下到/上到/保持/右转/左转/减速/直飞/联系XX`, `可以起飞/落地/进跑道`, `cleared for takeoff/land`, `contact tower`).
     * `[ACFT]` (aircraft/pilot): initiates contact/requests (e.g. `XX你好`, `申请...`, `request...`, `passing...`) OR reads back an instruction with its own callsign at the END (e.g. `Descend and maintain 3000, Speedbird 0197`, `Contact approach 121.42, United 0179`, `收到，白鹭0179`).
     * Example: `[ATC] United 0179, contact approach 121.42 [ACFT] 121.42, United 0179`. For single-speaker transmissions, you may omit the prefix or use `[ATC]`/`[ACFT]` when unmistakable.\n\
3. If the raw ASR is clearly non-aviation static hallucination (e.g. YouTube subtitles, calendar dates like 'Monday, September 16th', prices, or nonsensical repeated word loops with zero ATC content), return {\"flights\": [], \"text\": \"\"}.\n\
4. Reply ONLY with compact JSON: {\"flights\": [\"UAL0179\"], \"text\": \"cleaned original-language text\"}";

impl LlmClient {
    pub fn new(cfg: LlmConfig) -> Result<Self> {
        let timeout = Duration::from_secs(cfg.timeout_secs.max(4));
        let ep = cfg.endpoint.trim().to_ascii_lowercase();
        let is_local = ep.starts_with("http://127.")
            || ep.starts_with("http://localhost")
            || ep.starts_with("http://[::1]")
            || ep.starts_with("http://10.")
            || ep.starts_with("http://192.168.");
        let mut builder = reqwest::Client::builder().timeout(timeout);
        if is_local {
            builder = builder.no_proxy();
        }
        let http = builder.build()?;
        Ok(Self {
            http,
            cfg: RwLock::new(cfg),
            in_flight: Arc::new(Semaphore::new(6)),
        })
    }

    pub fn is_enabled(&self) -> bool {
        let c = self.cfg.read();
        c.enabled && !c.endpoint.is_empty()
    }

    pub fn update_config(&self, new_cfg: LlmConfig) {
        *self.cfg.write() = new_cfg;
    }

    pub fn config(&self) -> LlmConfig {
        self.cfg.read().clone()
    }

    pub async fn enrich_atc(
        &self,
        channel_name: &str,
        raw_text: &str,
        recent_same_freq: &str,
    ) -> Result<LlmEnrichResult> {
        let cfg = self.cfg.read().clone();
        if !cfg.enabled || cfg.endpoint.is_empty() || raw_text.trim().is_empty() {
            return Ok(LlmEnrichResult {
                flight: None,
                text: raw_text.to_string(),
                trace: None,
            });
        }
        let t0 = Instant::now();
        let _permit = self
            .in_flight
            .clone()
            .try_acquire_owned()
            .map_err(|_| anyhow!("LLM busy"))?;

        let sys_prompt = cfg
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_ATC_SYSTEM_PROMPT);

        let user_msg = if recent_same_freq.is_empty() {
            format!("Channel: {channel_name}\nNew ASR: {raw_text}")
        } else {
            format!("Channel: {channel_name}\nRecent same-frequency context:\n{recent_same_freq}\nNew ASR: {raw_text}")
        };

        let mut payload = serde_json::json!({
            "model": cfg.model,
            "temperature": 0.0,
            "max_tokens": 300,
            "response_format": { "type": "json_object" },
            "messages": [
                { "role": "system", "content": sys_prompt },
                { "role": "user", "content": user_msg }
            ]
        });
        // Vendor-gate `thinking: disabled` so standard OpenAI/vLLM endpoints never reject with HTTP 400
        if cfg.endpoint.contains("deepseek") {
            payload["thinking"] = serde_json::json!({ "type": "disabled" });
        }

        let mut req = self
            .http
            .post(&cfg.endpoint)
            .timeout(Duration::from_secs(cfg.timeout_secs.clamp(4, 120)))
            .json(&payload);
        if let Some(ref key) = cfg.api_key {
            if !key.is_empty() {
                req = req.bearer_auth(key);
            }
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("LLM HTTP {}", resp.status()));
        }
        let parsed: ChatResp = resp.json().await?;
        let first_msg = parsed.choices.first().map(|c| &c.message);
        let content = first_msg
            .and_then(|m| m.content.as_deref())
            .unwrap_or("")
            .trim();
        let api_reasoning = first_msg
            .and_then(|m| m.reasoning_content.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        // Extract & strip optional <think>...</think> blocks from reasoning models
        let (inline_think, no_think) = if let Some(end_idx) = content.rfind("</think>") {
            let think_raw = content[..end_idx]
                .trim_start_matches("<think>")
                .trim()
                .to_string();
            let rest = content[end_idx + "</think>".len()..].trim();
            (
                if think_raw.is_empty() { None } else { Some(think_raw) },
                rest,
            )
        } else {
            (None, content)
        };
        let thinking = api_reasoning.or(inline_think);
        let fenced = no_think
            .trim_start_matches("```json")
            .trim_start_matches("```")
            .trim_end_matches("```")
            .trim();
        let json_str = match (fenced.find('{'), fenced.rfind('}')) {
            (Some(s), Some(e)) if s <= e => &fenced[s..=e],
            _ => fenced,
        };
        let out: AtcJson = serde_json::from_str(json_str)?;
        let mut codes: Vec<String> = Vec::new();
        let mut push_clean = |raw: &str| {
            for part in raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
                let s: String = part
                    .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                    .to_ascii_uppercase();
                if is_valid_icao_callsign(&s) && !codes.contains(&s) {
                    codes.push(s);
                }
            }
        };
        if let Some(list) = out.flights {
            for item in list {
                push_clean(&item);
            }
        }
        if let Some(single) = out.flight {
            push_clean(&single);
        }
        let flight = if codes.is_empty() {
            None
        } else {
            Some(codes.join(","))
        };
        let text = match out.text {
            Some(s) => s.trim().to_string(),
            None => raw_text.to_string(),
        };
        let latency_ms = t0.elapsed().as_millis() as u64;
        Ok(LlmEnrichResult {
            flight: flight.clone(),
            text: text.clone(),
            trace: Some(LlmCallTrace {
                model: cfg.model,
                system_prompt: sys_prompt.to_string(),
                user_prompt: user_msg,
                thinking,
                raw_output: content.to_string(),
                parsed_flight: flight,
                parsed_text: text,
                latency_ms,
            }),
        })
    }
}

/// Fast pure-Rust linear resampler converting mono PCM16 WAV (e.g. 24 kHz) to 16 kHz WAV
/// so local `whisper-server` works directly without requiring external ffmpeg.
fn resample_wav_to_16k(wav: &[u8]) -> Option<Vec<u8>> {
    if wav.len() < 44 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return None;
    }
    let sr = u32::from_le_bytes(wav[24..28].try_into().ok()?);
    if sr == 16_000 || sr == 0 {
        return None;
    }
    // Locate "data" chunk
    let mut pos = 12usize;
    let mut data_slice: Option<&[u8]> = None;
    while pos + 8 <= wav.len() {
        let id = &wav[pos..pos + 4];
        let sz = u32::from_le_bytes(wav[pos + 4..pos + 8].try_into().ok()?) as usize;
        let start = pos + 8;
        let end = (start + sz).min(wav.len());
        if id == b"data" {
            data_slice = Some(&wav[start..end]);
            break;
        }
        pos = start + sz + (sz & 1);
    }
    let data = data_slice?;
    let n_in = data.len() / 2;
    if n_in < 2 {
        return None;
    }
    let n_out = ((n_in as f64) * 16_000.0 / (sr as f64)).round() as usize;
    let mut samples_16k = Vec::with_capacity(n_out);
    let ratio = (n_in - 1) as f64 / (n_out.max(1) - 1).max(1) as f64;
    for i in 0..n_out {
        let src_f = i as f64 * ratio;
        let idx = (src_f as usize).min(n_in - 2);
        let frac = (src_f - idx as f64) as f32;
        let s0 = i16::from_le_bytes([data[idx * 2], data[idx * 2 + 1]]) as f32;
        let s1 = i16::from_le_bytes([data[(idx + 1) * 2], data[(idx + 1) * 2 + 1]]) as f32;
        samples_16k.push((s0 + (s1 - s0) * frac).clamp(-32768.0, 32767.0) as i16);
    }

    // Trim quiet leading/trailing squelch-hang tails (keeping 160 ms padding) to prevent ASR hallucinations
    let trimmed = trim_silence_16k(&samples_16k);
    let mut pcm_out = Vec::with_capacity(trimmed.len() * 2);
    for &v in trimmed {
        pcm_out.extend_from_slice(&v.to_le_bytes());
    }
    let data_len = pcm_out.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm_out.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&16_000u32.to_le_bytes());
    out.extend_from_slice(&(16_000u32 * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits/sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&pcm_out);
    Some(out)
}

/// Trim quiet leading/trailing squelch tails from 16 kHz mono PCM16 while preserving 160 ms padding.
fn trim_silence_16k(samples: &[i16]) -> &[i16] {
    const FRAME: usize = 320; // 20 ms at 16 kHz
    const PAD_FRAMES: usize = 8; // 160 ms pad
    if samples.len() < FRAME * 60 {
        // Keep short clips (< 1.2s) untouched
        return samples;
    }
    let n_frames = samples.len() / FRAME;
    let mut frms = Vec::with_capacity(n_frames);
    let mut max_rms = 0.0f32;
    for i in 0..n_frames {
        let ch = &samples[i * FRAME..(i + 1) * FRAME];
        let sq: f32 = ch.iter().map(|&s| (s as f32) * (s as f32)).sum();
        let r = (sq / FRAME as f32).sqrt();
        if r > max_rms {
            max_rms = r;
        }
        frms.push(r);
    }
    if max_rms < 250.0 {
        return samples;
    }
    let thr = (max_rms * 0.14).clamp(220.0, 1200.0);
    let first = frms.iter().position(|&r| r >= thr).unwrap_or(0);
    let last = frms.iter().rposition(|&r| r >= thr).unwrap_or(n_frames - 1);
    let start_idx = first.saturating_sub(PAD_FRAMES) * FRAME;
    let end_idx = ((last + 1 + PAD_FRAMES).min(n_frames)) * FRAME;
    if end_idx > start_idx + FRAME * 25 {
        &samples[start_idx..end_idx]
    } else {
        samples
    }
}
