use anyhow::{Context, Result};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use openairwave_core::{AviationMessage, DemodMode, RecordingEntry, TranscriptEntry};
use parking_lot::{Mutex, RwLock};
use rusqlite::{params, Connection, TransactionBehavior};
use std::path::Path;

/// Normalize any UTC DateTime to fixed-width `YYYY-MM-DDTHH:MM:SS.ffffffZ` so SQLite lexical
/// comparisons (`<`, `>=`, `ORDER BY`) match exact microsecond UTC ordering regardless of `Z` vs `+00:00`.
fn fmt_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn escape_like(term: &str) -> String {
    let mut out = String::with_capacity(term.len() + 4);
    out.push('%');
    for ch in term.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('%');
    out
}

fn normalize_ts_cursor(raw: &str) -> Option<String> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|d| fmt_utc(d.with_timezone(&Utc)))
}

#[allow(dead_code)]
pub struct DiskUsage {
    pub used_bytes: u64,
    pub file_count: usize,
    pub pruned_files: usize,
}

/// Embedded SQLite store (WAL mode) for multi-hour Multi-Track history, recordings index,
/// aviation digital logs, and automatic FIFO disk-quota pruning.
pub struct Database {
    conn: Mutex<Connection>,
    prune_lock: Mutex<()>,
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        if let Some(parent) = p.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(p)
            .with_context(|| format!("Failed to open SQLite DB at {}", p.display()))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            PRAGMA wal_autocheckpoint = 1000;
            PRAGMA cache_size = -16000;

            CREATE TABLE IF NOT EXISTS recordings (
                id            TEXT PRIMARY KEY,
                channel_id    TEXT NOT NULL,
                channel_name  TEXT NOT NULL,
                device_id     TEXT NOT NULL,
                freq_hz       INTEGER NOT NULL,
                mode          TEXT NOT NULL,
                started_at    TEXT NOT NULL,
                duration_secs REAL NOT NULL,
                file_name     TEXT NOT NULL UNIQUE,
                size_bytes    INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_recordings_started ON recordings(started_at DESC);
            CREATE INDEX IF NOT EXISTS idx_recordings_ch_started ON recordings(channel_id, started_at DESC);
            CREATE INDEX IF NOT EXISTS idx_recordings_auto_started ON recordings(started_at DESC) WHERE channel_id GLOB 'auto-*';

            CREATE TABLE IF NOT EXISTS transcripts (
                id            TEXT PRIMARY KEY,
                recording_id  TEXT,
                channel_id    TEXT NOT NULL,
                channel_name  TEXT NOT NULL,
                freq_hz       INTEGER NOT NULL,
                timestamp     TEXT NOT NULL,
                duration_secs REAL NOT NULL,
                text          TEXT NOT NULL,
                flight        TEXT,
                audio_url     TEXT,
                latency_ms    INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_transcripts_ts ON transcripts(timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_transcripts_ch_ts ON transcripts(channel_id, timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_transcripts_rec_id ON transcripts(recording_id) WHERE recording_id IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_transcripts_audio_url ON transcripts(audio_url) WHERE audio_url IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_transcripts_flight_ts ON transcripts(timestamp DESC) WHERE flight IS NOT NULL;

            CREATE TABLE IF NOT EXISTS aviation_msgs (
                id         TEXT PRIMARY KEY,
                protocol   TEXT NOT NULL,
                channel_id TEXT NOT NULL DEFAULT '',
                freq_hz    INTEGER NOT NULL,
                timestamp  TEXT NOT NULL,
                tail       TEXT,
                flight     TEXT,
                label      TEXT,
                text       TEXT NOT NULL,
                signal_db  REAL
            );
            CREATE INDEX IF NOT EXISTS idx_aviation_ts ON aviation_msgs(timestamp DESC);

            CREATE TABLE IF NOT EXISTS llm_logs (
                id            TEXT PRIMARY KEY,
                recording_id  TEXT,
                transcript_id TEXT,
                channel_id    TEXT NOT NULL,
                channel_name  TEXT NOT NULL,
                model         TEXT NOT NULL,
                timestamp     TEXT NOT NULL,
                system_prompt TEXT NOT NULL,
                user_prompt   TEXT NOT NULL,
                thinking      TEXT,
                raw_output    TEXT NOT NULL,
                parsed_flight TEXT,
                parsed_text   TEXT NOT NULL,
                latency_ms    INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_llm_logs_ts ON llm_logs(timestamp DESC);
            CREATE INDEX IF NOT EXISTS idx_llm_logs_rec ON llm_logs(recording_id) WHERE recording_id IS NOT NULL;
            ",
        )?;
        // Seamless schema migrations for existing DBs
        let _ = conn.execute("ALTER TABLE transcripts ADD COLUMN flight TEXT", []);
        let _ = conn.execute("ALTER TABLE transcripts ADD COLUMN bookmarked INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE transcripts ADD COLUMN verified_text TEXT", []);
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_transcripts_bm_ts ON transcripts(timestamp DESC) WHERE bookmarked = 1",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_transcripts_ch_ts ON transcripts(channel_id, timestamp DESC)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_transcripts_flight ON transcripts(flight) WHERE flight IS NOT NULL AND flight != ''",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_aviation_ts ON aviation_msgs(timestamp DESC)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_aviation_proto_ts ON aviation_msgs(protocol, timestamp DESC)",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_aviation_flight ON aviation_msgs(flight) WHERE flight IS NOT NULL AND flight != ''",
            [],
        );
        Ok(Self {
            conn: Mutex::new(conn),
            prune_lock: Mutex::new(()),
        })
    }

    /// Fast O(1)-ish startup disk accounting from SQLite index (<5 ms even at 1M WAVs).
    pub fn fast_disk_summary(&self) -> (u64, usize) {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT COALESCE(SUM(size_bytes), 0), COUNT(*) FROM recordings",
            [],
            |row| Ok((row.get::<_, i64>(0)?.max(0) as u64, row.get::<_, i64>(1)?.max(0) as usize)),
        )
        .unwrap_or((0, 0))
    }

    /// Expire old `transcripts` & `aviation_msgs` rows beyond `max_days` (0 = keep forever).
    pub fn prune_old_history(&self, max_days: u32) -> usize {
        if max_days == 0 {
            return 0;
        }
        let cutoff = fmt_utc(Utc::now() - Duration::days(max_days as i64));
        let conn = self.conn.lock();
        let n1 = conn
            .execute(
                "DELETE FROM transcripts WHERE timestamp < ?1 AND COALESCE(bookmarked, 0) = 0",
                params![cutoff],
            )
            .unwrap_or(0);
        let n2 = conn
            .execute("DELETE FROM aviation_msgs WHERE timestamp < ?1", params![cutoff])
            .unwrap_or(0);
        let n3 = conn
            .execute("DELETE FROM llm_logs WHERE timestamp < ?1", params![cutoff])
            .unwrap_or(0);
        n1 + n2 + n3
    }

    /// Persist human-in-the-loop bookmark, verified transcript text, and corrected flight callsigns in SQLite.
    pub fn update_transcript_annotation(
        &self,
        id: &str,
        bookmarked: Option<bool>,
        verified_text: Option<&str>,
        flight: Option<Option<&str>>,
    ) -> Result<bool> {
        let conn = self.conn.lock();
        let mut changed = 0usize;
        if let Some(bm) = bookmarked {
            changed += conn.execute(
                "UPDATE transcripts SET bookmarked = ?1 WHERE id = ?2",
                params![if bm { 1i64 } else { 0i64 }, id],
            )?;
        }
        if let Some(vt) = verified_text {
            let trimmed = vt.trim();
            changed += conn.execute(
                "UPDATE transcripts SET verified_text = ?1, text = ?1 WHERE id = ?2",
                params![trimmed, id],
            )?;
        }
        if let Some(flt_opt) = flight {
            changed += conn.execute(
                "UPDATE transcripts SET flight = ?1 WHERE id = ?2",
                params![flt_opt, id],
            )?;
        }
        Ok(changed > 0)
    }

    /// Find recordings from the last `max_age_hours` (at least 90s old so we never race in-flight
    /// live STT/LLM tasks!) belonging to `enabled_channels` that have no transcript row yet and
    /// are not in `exclude_ids`.
    pub fn query_untranscribed_recordings(
        &self,
        enabled_channels: &[String],
        exclude_ids: &std::collections::HashSet<String>,
        max_age_hours: i64,
        limit: usize,
    ) -> Vec<RecordingEntry> {
        if enabled_channels.is_empty() {
            return Vec::new();
        }
        let conn = self.conn.lock();
        let now = Utc::now();
        let oldest_cutoff = fmt_utc(now - Duration::hours(max_age_hours.max(1)));
        let newest_cutoff = fmt_utc(now - Duration::seconds(90));
        let lim = limit.clamp(1, 50);
        let enabled_set: std::collections::HashSet<&str> =
            enabled_channels.iter().map(|s| s.as_str()).collect();
        let mut out = Vec::new();
        // Build SQL `channel_id IN (...)` so disabled channels never starve the LIMIT window.
        let placeholders = (0..enabled_channels.len())
            .map(|i| format!("?{}", i + 3))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT r.id, r.channel_id, r.channel_name, r.device_id, r.freq_hz, r.mode, r.started_at, r.duration_secs, r.file_name
             FROM recordings r
             LEFT JOIN transcripts t ON t.recording_id = r.id
             WHERE t.id IS NULL
               AND r.started_at >= ?1
               AND r.started_at <= ?2
               AND r.duration_secs >= 1.2
               AND r.channel_id IN ({placeholders})
             ORDER BY r.started_at DESC
             LIMIT 4000"
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            let mut param_vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(enabled_channels.len() + 2);
            param_vals.push(&oldest_cutoff);
            param_vals.push(&newest_cutoff);
            for ch in enabled_channels {
                param_vals.push(ch);
            }
            if let Ok(rows) = stmt.query_map(param_vals.as_slice(), |row| {
                let mode_s: String = row.get(5)?;
                let mode: DemodMode = serde_json::from_str(&mode_s).unwrap_or(DemodMode::Am);
                let ts_str: String = row.get(6)?;
                let started_at = DateTime::parse_from_rfc3339(&ts_str)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                Ok(RecordingEntry {
                    id: row.get(0)?,
                    channel_id: row.get(1)?,
                    channel_name: row.get(2)?,
                    device_id: row.get(3)?,
                    freq_hz: row.get(4)?,
                    mode,
                    started_at,
                    duration_secs: row.get::<_, f64>(7)? as f32,
                    file_name: row.get(8)?,
                    transcript: None,
                })
            }) {
                for r in rows.flatten() {
                    if enabled_set.contains(r.channel_id.as_str()) && !exclude_ids.contains(&r.id) {
                        out.push(r);
                        if out.len() >= lim {
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// Export training-ready JSONL (`wav_path`, `text`, `flight`, `channel_id`, `freq_hz`, `duration_secs`, `verified`, `bookmarked`).
    pub fn export_dataset_jsonl(&self, recordings_dir: &Path, limit: usize) -> String {
        let conn = self.conn.lock();
        let lim = limit.clamp(1, 100_000) as i64;
        let mut out = String::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, channel_id, channel_name, freq_hz, timestamp, duration_secs,
                    COALESCE(verified_text, text), flight, audio_url, COALESCE(bookmarked, 0),
                    CASE WHEN verified_text IS NOT NULL THEN 1 ELSE 0 END
             FROM transcripts
             WHERE audio_url IS NOT NULL AND duration_secs >= 1.0
             ORDER BY bookmarked DESC, timestamp DESC
             LIMIT ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![lim], |row| {
                let audio_url: String = row.get(8)?;
                let rel = audio_url.strip_prefix("/api/recordings/").unwrap_or(&audio_url);
                let wav_path = recordings_dir.join(rel).to_string_lossy().to_string();
                Ok(serde_json::json!({
                    "id": row.get::<_, String>(0)?,
                    "channel_id": row.get::<_, String>(1)?,
                    "channel_name": row.get::<_, String>(2)?,
                    "freq_hz": row.get::<_, i64>(3)?,
                    "timestamp": row.get::<_, String>(4)?,
                    "duration_secs": row.get::<_, f64>(5)?,
                    "text": row.get::<_, String>(6)?,
                    "flight": row.get::<_, Option<String>>(7)?,
                    "audio_path": wav_path,
                    "wav_path": wav_path,
                    "bookmarked": row.get::<_, i64>(9)? != 0,
                    "verified": row.get::<_, i64>(10)? != 0,
                }))
            }) {
                for r in rows.flatten() {
                    if let Ok(line) = serde_json::to_string(&r) {
                        out.push_str(&line);
                        out.push('\n');
                    }
                }
            }
        }
        out
    }

    pub fn insert_recording(&self, r: &RecordingEntry, size_bytes: u64) -> Result<()> {
        let conn = self.conn.lock();
        let mode_s = serde_json::to_string(&r.mode).unwrap_or_else(|_| "\"am\"".to_string());
        conn.execute(
            "INSERT OR REPLACE INTO recordings
             (id, channel_id, channel_name, device_id, freq_hz, mode, started_at, duration_secs, file_name, size_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                r.id,
                r.channel_id,
                r.channel_name,
                r.device_id,
                r.freq_hz,
                mode_s,
                r.started_at.to_rfc3339_opts(SecondsFormat::Micros, true),
                r.duration_secs as f64,
                r.file_name,
                size_bytes as i64,
            ],
        )?;
        Ok(())
    }

    /// Atomically validate WAV existence under `prune_lock` and insert transcript into SQLite.
    /// Returns the validated `audio_url` (`None` if WAV was already pruned) so callers broadcast identical state.
    pub fn insert_transcript(
        &self,
        t: &TranscriptEntry,
        recordings_dir: &Path,
    ) -> Result<Option<String>> {
        let _prune_guard = self.prune_lock.lock();
        let live_audio_url = t.audio_url.as_ref().and_then(|url| {
            let fname = url.strip_prefix("/api/recordings/").unwrap_or(url);
            if recordings_dir.join(fname).exists() {
                Some(url.clone())
            } else {
                None
            }
        });
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR REPLACE INTO transcripts
             (id, recording_id, channel_id, channel_name, freq_hz, timestamp, duration_secs, text, flight, audio_url, latency_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                t.id,
                t.recording_id,
                t.channel_id,
                t.channel_name,
                t.freq_hz,
                fmt_utc(t.timestamp),
                t.duration_secs as f64,
                t.text,
                t.flight,
                live_audio_url,
                t.latency_ms as i64,
            ],
        )?;
        Ok(live_audio_url)
    }

    /// Persist full LLM input/output trace (including `thinking` / reasoning_content) for future fine-tuning.
    pub fn insert_llm_log(
        &self,
        recording_id: Option<&str>,
        transcript_id: Option<&str>,
        channel_id: &str,
        channel_name: &str,
        trace: &openairwave_stt::LlmCallTrace,
    ) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO llm_logs (id, recording_id, transcript_id, channel_id, channel_name, model, timestamp, system_prompt, user_prompt, thinking, raw_output, parsed_flight, parsed_text, latency_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                uuid::Uuid::new_v4().to_string(),
                recording_id,
                transcript_id,
                channel_id,
                channel_name,
                trace.model,
                fmt_utc(Utc::now()),
                trace.system_prompt,
                trace.user_prompt,
                trace.thinking,
                trace.raw_output,
                trace.parsed_flight,
                trace.parsed_text,
                trace.latency_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn insert_aviation(&self, m: &AviationMessage) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR REPLACE INTO aviation_msgs
             (id, protocol, channel_id, freq_hz, timestamp, tail, flight, label, text, signal_db)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                m.id,
                m.protocol,
                m.channel_id,
                m.freq_hz,
                fmt_utc(m.timestamp),
                m.tail,
                m.flight,
                m.label,
                m.text,
                m.signal_db.map(|v| v as f64),
            ],
        )?;
        Ok(())
    }

    /// Query transcripts newest-first, supporting either `since_secs` window or `before_ts` cursor pagination.
    pub fn query_transcripts(
        &self,
        since_secs: Option<i64>,
        before_ts: Option<&str>,
        limit: usize,
    ) -> Vec<TranscriptEntry> {
        let conn = self.conn.lock();
        let cutoff = since_secs
            .filter(|&s| s > 0)
            .map(|s| fmt_utc(Utc::now() - Duration::seconds(s)));
        let lim = limit.clamp(1, 10_000) as i64;

        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<TranscriptEntry> {
            let ts_str: String = row.get(5)?;
            let timestamp = DateTime::parse_from_rfc3339(&ts_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            Ok(TranscriptEntry {
                id: row.get(0)?,
                recording_id: row.get(1)?,
                channel_id: row.get(2)?,
                channel_name: row.get(3)?,
                freq_hz: row.get(4)?,
                timestamp,
                duration_secs: row.get::<_, f64>(6)? as f32,
                text: row.get(7)?,
                flight: row.get(8)?,
                audio_url: row.get(9)?,
                latency_ms: row.get::<_, i64>(10)? as u64,
            })
        };

        let mut out = Vec::new();
        if let Some(raw_before) = before_ts.map(str::trim).filter(|s| !s.is_empty()) {
            let Some(before) = normalize_ts_cursor(raw_before) else {
                return out;
            };
            if let Ok(mut stmt) = conn.prepare(
                "SELECT id, recording_id, channel_id, channel_name, freq_hz, timestamp, duration_secs, text, flight, audio_url, latency_ms
                 FROM transcripts WHERE timestamp < ?1 ORDER BY timestamp DESC, id DESC LIMIT ?2",
            ) {
                if let Ok(rows) = stmt.query_map(params![before, lim], map_row) {
                    for r in rows.flatten() {
                        out.push(r);
                    }
                }
            }
        } else if let Some(c) = cutoff {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT id, recording_id, channel_id, channel_name, freq_hz, timestamp, duration_secs, text, flight, audio_url, latency_ms
                 FROM transcripts WHERE timestamp >= ?1 ORDER BY timestamp DESC, id DESC LIMIT ?2",
            ) {
                if let Ok(rows) = stmt.query_map(params![c, lim], map_row) {
                    for r in rows.flatten() {
                        out.push(r);
                    }
                }
            }
        } else if let Ok(mut stmt) = conn.prepare(
            "SELECT id, recording_id, channel_id, channel_name, freq_hz, timestamp, duration_secs, text, flight, audio_url, latency_ms
             FROM transcripts ORDER BY timestamp DESC, id DESC LIMIT ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![lim], map_row) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    /// Full-database filtered transcript search with cursor/offset pagination and exact total count.
    #[allow(clippy::too_many_arguments)]
    pub fn query_transcripts_filtered(
        &self,
        since_secs: Option<i64>,
        before_ts: Option<&str>,
        channel_id: Option<&str>,
        flight: Option<&str>,
        q: Option<&str>,
        bookmarked_only: bool,
        from_ts: Option<&str>,
        to_ts: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> (Vec<TranscriptEntry>, u64) {
        let conn = self.conn.lock();
        let mut clauses: Vec<String> = Vec::new();
        let mut pvals: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        let mut count_clauses: Vec<String> = Vec::new();
        let mut count_pvals: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

        if let Some(s) = since_secs.filter(|&s| s > 0) {
            let c = fmt_utc(Utc::now() - Duration::seconds(s));
            pvals.push(Box::new(c.clone()));
            clauses.push(format!("timestamp >= ?{}", pvals.len()));
            count_pvals.push(Box::new(c));
            count_clauses.push(format!("timestamp >= ?{}", count_pvals.len()));
        }
        if let Some(raw_from) = from_ts.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(norm) = normalize_ts_cursor(raw_from) {
                pvals.push(Box::new(norm.clone()));
                clauses.push(format!("timestamp >= ?{}", pvals.len()));
                count_pvals.push(Box::new(norm));
                count_clauses.push(format!("timestamp >= ?{}", count_pvals.len()));
            }
        }
        if let Some(raw_to) = to_ts.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(norm) = normalize_ts_cursor(raw_to) {
                pvals.push(Box::new(norm.clone()));
                clauses.push(format!("timestamp <= ?{}", pvals.len()));
                count_pvals.push(Box::new(norm));
                count_clauses.push(format!("timestamp <= ?{}", count_pvals.len()));
            }
        }
        if let Some(ch) = channel_id.map(str::trim).filter(|s| !s.is_empty() && *s != "all") {
            if ch == "auto" {
                clauses.push("channel_id GLOB 'auto-*'".to_string());
                count_clauses.push("channel_id GLOB 'auto-*'".to_string());
            } else {
                pvals.push(Box::new(ch.to_string()));
                clauses.push(format!("channel_id = ?{}", pvals.len()));
                count_pvals.push(Box::new(ch.to_string()));
                count_clauses.push(format!("channel_id = ?{}", count_pvals.len()));
            }
        }
        if let Some(flt) = flight.map(str::trim).filter(|s| !s.is_empty()) {
            let pat = escape_like(&flt.to_ascii_uppercase());
            pvals.push(Box::new(pat.clone()));
            clauses.push(format!("UPPER(COALESCE(flight, '')) LIKE ?{} ESCAPE '\\'", pvals.len()));
            count_pvals.push(Box::new(pat));
            count_clauses.push(format!("UPPER(COALESCE(flight, '')) LIKE ?{} ESCAPE '\\'", count_pvals.len()));
        }
        if bookmarked_only {
            clauses.push("COALESCE(bookmarked, 0) = 1".to_string());
            count_clauses.push("COALESCE(bookmarked, 0) = 1".to_string());
        }
        if let Some(search) = q.map(str::trim).filter(|s| !s.is_empty()) {
            for term in search.split_whitespace().take(6) {
                let pat = escape_like(term);
                pvals.push(Box::new(pat.clone()));
                let idx = pvals.len();
                clauses.push(format!(
                    "(text LIKE ?{idx} ESCAPE '\\' OR COALESCE(verified_text, '') LIKE ?{idx} ESCAPE '\\' OR COALESCE(flight, '') LIKE ?{idx} ESCAPE '\\' OR channel_name LIKE ?{idx} ESCAPE '\\' OR channel_id LIKE ?{idx} ESCAPE '\\')"
                ));
                count_pvals.push(Box::new(pat));
                let cidx = count_pvals.len();
                count_clauses.push(format!(
                    "(text LIKE ?{cidx} ESCAPE '\\' OR COALESCE(verified_text, '') LIKE ?{cidx} ESCAPE '\\' OR COALESCE(flight, '') LIKE ?{cidx} ESCAPE '\\' OR channel_name LIKE ?{cidx} ESCAPE '\\' OR channel_id LIKE ?{cidx} ESCAPE '\\')"
                ));
            }
        }
        if let Some(raw_before) = before_ts.map(str::trim).filter(|s| !s.is_empty()) {
            let Some(norm) = normalize_ts_cursor(raw_before) else {
                return (Vec::new(), 0);
            };
            pvals.push(Box::new(norm));
            clauses.push(format!("timestamp < ?{}", pvals.len()));
        }

        let count_where = if count_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", count_clauses.join(" AND "))
        };
        let count_refs: Vec<&dyn rusqlite::ToSql> = count_pvals.iter().map(|b| b.as_ref()).collect();
        let total: u64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM transcripts {count_where}"),
                count_refs.as_slice(),
                |r| Ok(r.get::<_, i64>(0)?.max(0) as u64),
            )
            .unwrap_or(0);

        let lim = limit.clamp(1, 5000) as i64;
        let off = offset.min(5_000_000) as i64;
        pvals.push(Box::new(lim));
        let lim_idx = pvals.len();
        pvals.push(Box::new(off));
        let off_idx = pvals.len();
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", clauses.join(" AND "))
        };
        let sql = format!(
            "SELECT id, recording_id, channel_id, channel_name, freq_hz, timestamp, duration_secs,
                    CASE WHEN verified_text IS NOT NULL AND verified_text != '' THEN verified_text ELSE text END,
                    flight, audio_url, latency_ms
             FROM transcripts {where_sql}ORDER BY timestamp DESC, id DESC LIMIT ?{lim_idx} OFFSET ?{off_idx}"
        );
        let refs: Vec<&dyn rusqlite::ToSql> = pvals.iter().map(|b| b.as_ref()).collect();
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(refs.as_slice(), |row| {
                let ts_str: String = row.get(5)?;
                let timestamp = DateTime::parse_from_rfc3339(&ts_str)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                Ok(TranscriptEntry {
                    id: row.get(0)?,
                    recording_id: row.get(1)?,
                    channel_id: row.get(2)?,
                    channel_name: row.get(3)?,
                    freq_hz: row.get(4)?,
                    timestamp,
                    duration_secs: row.get::<_, f64>(6)? as f32,
                    text: row.get(7)?,
                    flight: row.get(8)?,
                    audio_url: row.get(9)?,
                    latency_ms: row.get::<_, i64>(10)? as u64,
                })
            }) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        (out, total)
    }

    /// Query recordings newest-first.
    pub fn query_recordings(&self, since_secs: Option<i64>, limit: usize) -> Vec<RecordingEntry> {
        self.query_recordings_filtered(since_secs, None, None, limit)
    }

    pub fn query_recordings_filtered(
        &self,
        since_secs: Option<i64>,
        before_ts: Option<&str>,
        channel_id: Option<&str>,
        limit: usize,
    ) -> Vec<RecordingEntry> {
        let conn = self.conn.lock();
        let cutoff = since_secs
            .filter(|&s| s > 0)
            .map(|s| fmt_utc(Utc::now() - Duration::seconds(s)));
        let before_norm = match before_ts.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match normalize_ts_cursor(raw) {
                Some(norm) => Some(norm),
                None => return Vec::new(),
            },
            None => None,
        };
        let ch_filter = channel_id.map(str::trim).filter(|s| !s.is_empty() && *s != "all");
        let lim = limit.clamp(1, 5000) as i64;

        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<RecordingEntry> {
            let mode_s: String = row.get(5)?;
            let mode: DemodMode = serde_json::from_str(&mode_s).unwrap_or(DemodMode::Am);
            let ts_str: String = row.get(6)?;
            let started_at = DateTime::parse_from_rfc3339(&ts_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            Ok(RecordingEntry {
                id: row.get(0)?,
                channel_id: row.get(1)?,
                channel_name: row.get(2)?,
                device_id: row.get(3)?,
                freq_hz: row.get(4)?,
                mode,
                started_at,
                duration_secs: row.get::<_, f64>(7)? as f32,
                file_name: row.get(8)?,
                transcript: None,
            })
        };

        let mut clauses: Vec<String> = Vec::new();
        let mut pvals: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(c) = cutoff {
            pvals.push(Box::new(c));
            clauses.push(format!("started_at >= ?{}", pvals.len()));
        }
        if let Some(b) = before_norm {
            pvals.push(Box::new(b));
            clauses.push(format!("started_at < ?{}", pvals.len()));
        }
        let mut index_hint = "";
        if let Some(ch) = ch_filter {
            if ch == "auto" {
                clauses.push("channel_id GLOB 'auto-*'".to_string());
                index_hint = "INDEXED BY idx_recordings_auto_started ";
            } else {
                pvals.push(Box::new(ch.to_string()));
                clauses.push(format!("channel_id = ?{}", pvals.len()));
            }
        }
        pvals.push(Box::new(lim));
        let lim_idx = pvals.len();
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", clauses.join(" AND "))
        };
        let sql = format!(
            "SELECT id, channel_id, channel_name, device_id, freq_hz, mode, started_at, duration_secs, file_name
             FROM recordings {index_hint}{where_sql}ORDER BY started_at DESC, id DESC LIMIT ?{lim_idx}"
        );

        let mut out = Vec::new();
        let refs: Vec<&dyn rusqlite::ToSql> = pvals.iter().map(|b| b.as_ref()).collect();
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(refs.as_slice(), map_row) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    /// Full-database filtered recordings search (supports text/MHz query, date range, cursor/offset, total count).
    #[allow(clippy::too_many_arguments)]
    pub fn query_recordings_search(
        &self,
        since_secs: Option<i64>,
        before_ts: Option<&str>,
        channel_id: Option<&str>,
        q: Option<&str>,
        from_ts: Option<&str>,
        to_ts: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> (Vec<RecordingEntry>, u64) {
        let conn = self.conn.lock();
        let mut clauses: Vec<String> = Vec::new();
        let mut pvals: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        let mut count_clauses: Vec<String> = Vec::new();
        let mut count_pvals: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

        if let Some(s) = since_secs.filter(|&s| s > 0) {
            let c = fmt_utc(Utc::now() - Duration::seconds(s));
            pvals.push(Box::new(c.clone()));
            clauses.push(format!("started_at >= ?{}", pvals.len()));
            count_pvals.push(Box::new(c));
            count_clauses.push(format!("started_at >= ?{}", count_pvals.len()));
        }
        if let Some(raw_from) = from_ts.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(norm) = normalize_ts_cursor(raw_from) {
                pvals.push(Box::new(norm.clone()));
                clauses.push(format!("started_at >= ?{}", pvals.len()));
                count_pvals.push(Box::new(norm));
                count_clauses.push(format!("started_at >= ?{}", count_pvals.len()));
            }
        }
        if let Some(raw_to) = to_ts.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(norm) = normalize_ts_cursor(raw_to) {
                pvals.push(Box::new(norm.clone()));
                clauses.push(format!("started_at <= ?{}", pvals.len()));
                count_pvals.push(Box::new(norm));
                count_clauses.push(format!("started_at <= ?{}", count_pvals.len()));
            }
        }
        if let Some(ch) = channel_id.map(str::trim).filter(|s| !s.is_empty() && *s != "all") {
            if ch == "auto" {
                clauses.push("channel_id GLOB 'auto-*'".to_string());
                count_clauses.push("channel_id GLOB 'auto-*'".to_string());
            } else {
                pvals.push(Box::new(ch.to_string()));
                clauses.push(format!("channel_id = ?{}", pvals.len()));
                count_pvals.push(Box::new(ch.to_string()));
                count_clauses.push(format!("channel_id = ?{}", count_pvals.len()));
            }
        }
        if let Some(search) = q.map(str::trim).filter(|s| !s.is_empty()) {
            let pat = format!("%{search}%");
            if let Ok(mhz) = search.parse::<f64>() {
                if (10.0..=2000.0).contains(&mhz) {
                    let hz = (mhz * 1_000_000.0).round() as i64;
                    let lo = hz - 2_000;
                    let hi = hz + 2_000;
                    pvals.push(Box::new(pat.clone()));
                    let pidx = pvals.len();
                    pvals.push(Box::new(lo));
                    let lidx = pvals.len();
                    pvals.push(Box::new(hi));
                    let hidx = pvals.len();
                    clauses.push(format!(
                        "(channel_name LIKE ?{pidx} OR channel_id LIKE ?{pidx} OR file_name LIKE ?{pidx} OR (freq_hz BETWEEN ?{lidx} AND ?{hidx}))"
                    ));
                    count_pvals.push(Box::new(pat));
                    let cpidx = count_pvals.len();
                    count_pvals.push(Box::new(lo));
                    let clidx = count_pvals.len();
                    count_pvals.push(Box::new(hi));
                    let chidx = count_pvals.len();
                    count_clauses.push(format!(
                        "(channel_name LIKE ?{cpidx} OR channel_id LIKE ?{cpidx} OR file_name LIKE ?{cpidx} OR (freq_hz BETWEEN ?{clidx} AND ?{chidx}))"
                    ));
                } else {
                    pvals.push(Box::new(pat.clone()));
                    let idx = pvals.len();
                    clauses.push(format!("(channel_name LIKE ?{idx} OR channel_id LIKE ?{idx} OR file_name LIKE ?{idx})"));
                    count_pvals.push(Box::new(pat));
                    let cidx = count_pvals.len();
                    count_clauses.push(format!("(channel_name LIKE ?{cidx} OR channel_id LIKE ?{cidx} OR file_name LIKE ?{cidx})"));
                }
            } else {
                pvals.push(Box::new(pat.clone()));
                let idx = pvals.len();
                clauses.push(format!("(channel_name LIKE ?{idx} OR channel_id LIKE ?{idx} OR file_name LIKE ?{idx})"));
                count_pvals.push(Box::new(pat));
                let cidx = count_pvals.len();
                count_clauses.push(format!("(channel_name LIKE ?{cidx} OR channel_id LIKE ?{cidx} OR file_name LIKE ?{cidx})"));
            }
        }
        if let Some(raw_before) = before_ts.map(str::trim).filter(|s| !s.is_empty()) {
            let Some(norm) = normalize_ts_cursor(raw_before) else {
                return (Vec::new(), 0);
            };
            pvals.push(Box::new(norm));
            clauses.push(format!("started_at < ?{}", pvals.len()));
        }

        let count_where = if count_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", count_clauses.join(" AND "))
        };
        let count_refs: Vec<&dyn rusqlite::ToSql> = count_pvals.iter().map(|b| b.as_ref()).collect();
        let total: u64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM recordings {count_where}"),
                count_refs.as_slice(),
                |r| Ok(r.get::<_, i64>(0)?.max(0) as u64),
            )
            .unwrap_or(0);

        let lim = limit.clamp(1, 5000) as i64;
        let off = offset.min(5_000_000) as i64;
        pvals.push(Box::new(lim));
        let lim_idx = pvals.len();
        pvals.push(Box::new(off));
        let off_idx = pvals.len();
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", clauses.join(" AND "))
        };
        let sql = format!(
            "SELECT id, channel_id, channel_name, device_id, freq_hz, mode, started_at, duration_secs, file_name
             FROM recordings {where_sql}ORDER BY started_at DESC, id DESC LIMIT ?{lim_idx} OFFSET ?{off_idx}"
        );
        let refs: Vec<&dyn rusqlite::ToSql> = pvals.iter().map(|b| b.as_ref()).collect();
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(refs.as_slice(), |row| {
                let mode_s: String = row.get(5)?;
                let mode: DemodMode = serde_json::from_str(&mode_s).unwrap_or(DemodMode::Am);
                let ts_str: String = row.get(6)?;
                let started_at = DateTime::parse_from_rfc3339(&ts_str)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                Ok(RecordingEntry {
                    id: row.get(0)?,
                    channel_id: row.get(1)?,
                    channel_name: row.get(2)?,
                    device_id: row.get(3)?,
                    freq_hz: row.get(4)?,
                    mode,
                    started_at,
                    duration_secs: row.get::<_, f64>(7)? as f32,
                    file_name: row.get(8)?,
                    transcript: None,
                })
            }) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        (out, total)
    }

    /// Find the recording covering (or nearest within ±3.5s to) `(freq_hz, target_ts)`.
    pub fn query_recording_at(
        &self,
        freq_hz: i64,
        target_ts: &str,
        tol_hz: i64,
        device_id: Option<&str>,
    ) -> Option<RecordingEntry> {
        let target = DateTime::parse_from_rfc3339(target_ts.trim())
            .ok()?
            .with_timezone(&Utc);
        let win_start = fmt_utc(target.checked_sub_signed(Duration::seconds(50))?);
        let win_end = fmt_utc(target.checked_add_signed(Duration::seconds(4))?);
        let tol = tol_hz.max(1);
        let f_lo = freq_hz.saturating_sub(tol);
        let f_hi = freq_hz.saturating_add(tol);
        let dev_filter = device_id.map(str::trim).filter(|s| !s.is_empty());

        let conn = self.conn.lock();
        let sql = if dev_filter.is_some() {
            "SELECT id, channel_id, channel_name, device_id, freq_hz, mode, started_at, duration_secs, file_name
             FROM recordings
             WHERE started_at >= ?1 AND started_at <= ?2 AND freq_hz BETWEEN ?3 AND ?4 AND device_id = ?5
             ORDER BY started_at DESC, id DESC LIMIT 32"
        } else {
            "SELECT id, channel_id, channel_name, device_id, freq_hz, mode, started_at, duration_secs, file_name
             FROM recordings
             WHERE started_at >= ?1 AND started_at <= ?2 AND freq_hz BETWEEN ?3 AND ?4
             ORDER BY started_at DESC, id DESC LIMIT 32"
        };
        let mut stmt = conn.prepare(sql).ok()?;
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<RecordingEntry> {
            let mode_s: String = row.get(5)?;
            let mode: DemodMode = serde_json::from_str(&mode_s).unwrap_or(DemodMode::Am);
            let ts_str: String = row.get(6)?;
            let started_at = DateTime::parse_from_rfc3339(&ts_str)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or(target);
            Ok(RecordingEntry {
                id: row.get(0)?,
                channel_id: row.get(1)?,
                channel_name: row.get(2)?,
                device_id: row.get(3)?,
                freq_hz: row.get(4)?,
                mode,
                started_at,
                duration_secs: row.get::<_, f64>(7)? as f32,
                file_name: row.get(8)?,
                transcript: None,
            })
        };
        let rows: Vec<RecordingEntry> = if let Some(dev) = dev_filter {
            stmt.query_map(params![win_start, win_end, f_lo, f_hi, dev], map_row)
                .ok()?
                .flatten()
                .collect()
        } else {
            stmt.query_map(params![win_start, win_end, f_lo, f_hi], map_row)
                .ok()?
                .flatten()
                .collect()
        };

        let mut best: Option<(u8, i64, u64, RecordingEntry)> = None;
        let tgt_ms = target.timestamp_millis();
        for rec in rows {
            let start_ms = rec.started_at.timestamp_millis();
            let end_ms = start_ms + (rec.duration_secs.max(0.0) * 1000.0) as i64;
            let df = rec.freq_hz.abs_diff(freq_hz);
            let (tier, dist_ms) = if tgt_ms >= start_ms && tgt_ms <= end_ms {
                (0u8, 0i64)
            } else if tgt_ms >= start_ms - 1500 && tgt_ms <= end_ms + 2500 {
                let d = if tgt_ms < start_ms { start_ms - tgt_ms } else { tgt_ms - end_ms };
                (1u8, d)
            } else {
                let d = if tgt_ms < start_ms { start_ms - tgt_ms } else { tgt_ms - end_ms };
                if d > 3500 {
                    continue;
                }
                (2u8, d)
            };
            let replace = match &best {
                None => true,
                Some((b_tier, b_dist, b_df, _)) => (tier, dist_ms, df) < (*b_tier, *b_dist, *b_df),
            };
            if replace {
                best = Some((tier, dist_ms, df, rec));
            }
        }
        best.map(|(_, _, _, r)| r)
    }

    pub fn query_aviation(&self, limit: usize) -> Vec<AviationMessage> {
        let conn = self.conn.lock();
        let lim = limit.clamp(1, 2000) as i64;
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, protocol, channel_id, freq_hz, timestamp, tail, flight, label, text, signal_db
             FROM aviation_msgs ORDER BY timestamp DESC LIMIT ?1",
        ) {
            if let Ok(rows) = stmt.query_map(params![lim], |row| {
                let ts_str: String = row.get(4)?;
                let timestamp = DateTime::parse_from_rfc3339(&ts_str)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                Ok(AviationMessage {
                    id: row.get(0)?,
                    protocol: row.get(1)?,
                    channel_id: row.get(2)?,
                    freq_hz: row.get(3)?,
                    timestamp,
                    tail: row.get(5)?,
                    flight: row.get(6)?,
                    label: row.get(7)?,
                    text: row.get(8)?,
                    signal_db: row.get::<_, Option<f64>>(9)?.map(|v| v as f32),
                })
            }) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    /// Full-database filtered ACARS / VDL2 full-text search with multi-term AND matching,
    /// time-range filter, cursor/offset pagination, and exact total count.
    #[allow(clippy::too_many_arguments)]
    pub fn query_aviation_filtered(
        &self,
        since_secs: Option<i64>,
        protocol: Option<&str>,
        flight: Option<&str>,
        q: Option<&str>,
        before_ts: Option<&str>,
        from_ts: Option<&str>,
        to_ts: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> (Vec<AviationMessage>, u64) {
        let conn = self.conn.lock();
        let mut clauses: Vec<String> = Vec::new();
        let mut pvals: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        let mut count_clauses: Vec<String> = Vec::new();
        let mut count_pvals: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

        if let Some(s) = since_secs.filter(|&s| s > 0) {
            let c = fmt_utc(Utc::now() - Duration::seconds(s));
            pvals.push(Box::new(c.clone()));
            clauses.push(format!("timestamp >= ?{}", pvals.len()));
            count_pvals.push(Box::new(c));
            count_clauses.push(format!("timestamp >= ?{}", count_pvals.len()));
        }
        if let Some(proto) = protocol.map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all")) {
            let up = proto.to_ascii_uppercase();
            pvals.push(Box::new(up.clone()));
            clauses.push(format!("UPPER(protocol) = ?{}", pvals.len()));
            count_pvals.push(Box::new(up));
            count_clauses.push(format!("UPPER(protocol) = ?{}", count_pvals.len()));
        }
        if let Some(flt) = flight.map(str::trim).filter(|s| !s.is_empty()) {
            let pat = escape_like(&flt.to_ascii_uppercase());
            pvals.push(Box::new(pat.clone()));
            clauses.push(format!("UPPER(COALESCE(flight, '')) LIKE ?{} ESCAPE '\\'", pvals.len()));
            count_pvals.push(Box::new(pat));
            count_clauses.push(format!("UPPER(COALESCE(flight, '')) LIKE ?{} ESCAPE '\\'", count_pvals.len()));
        }
        if let Some(search) = q.map(str::trim).filter(|s| !s.is_empty()) {
            for term in search.split_whitespace().take(6) {
                let pat = escape_like(term);
                if let Ok(mhz) = term.parse::<f64>() {
                    if (100.0..=200.0).contains(&mhz) {
                        let hz = (mhz * 1_000_000.0).round() as i64;
                        let lo = hz - 2_000;
                        let hi = hz + 2_000;
                        pvals.push(Box::new(pat.clone()));
                        let pidx = pvals.len();
                        pvals.push(Box::new(lo));
                        let lidx = pvals.len();
                        pvals.push(Box::new(hi));
                        let hidx = pvals.len();
                        clauses.push(format!(
                            "(COALESCE(flight, '') LIKE ?{pidx} ESCAPE '\\' OR COALESCE(tail, '') LIKE ?{pidx} ESCAPE '\\' OR COALESCE(label, '') LIKE ?{pidx} ESCAPE '\\' OR text LIKE ?{pidx} ESCAPE '\\' OR channel_id LIKE ?{pidx} ESCAPE '\\' OR (freq_hz BETWEEN ?{lidx} AND ?{hidx}))"
                        ));
                        count_pvals.push(Box::new(pat));
                        let cpidx = count_pvals.len();
                        count_pvals.push(Box::new(lo));
                        let clidx = count_pvals.len();
                        count_pvals.push(Box::new(hi));
                        let chidx = count_pvals.len();
                        count_clauses.push(format!(
                            "(COALESCE(flight, '') LIKE ?{cpidx} ESCAPE '\\' OR COALESCE(tail, '') LIKE ?{cpidx} ESCAPE '\\' OR COALESCE(label, '') LIKE ?{cpidx} ESCAPE '\\' OR text LIKE ?{cpidx} ESCAPE '\\' OR channel_id LIKE ?{cpidx} ESCAPE '\\' OR (freq_hz BETWEEN ?{clidx} AND ?{chidx}))"
                        ));
                        continue;
                    }
                }
                pvals.push(Box::new(pat.clone()));
                let idx = pvals.len();
                clauses.push(format!(
                    "(COALESCE(flight, '') LIKE ?{idx} ESCAPE '\\' OR COALESCE(tail, '') LIKE ?{idx} ESCAPE '\\' OR COALESCE(label, '') LIKE ?{idx} ESCAPE '\\' OR text LIKE ?{idx} ESCAPE '\\' OR channel_id LIKE ?{idx} ESCAPE '\\')"
                ));
                count_pvals.push(Box::new(pat));
                let cidx = count_pvals.len();
                count_clauses.push(format!(
                    "(COALESCE(flight, '') LIKE ?{cidx} ESCAPE '\\' OR COALESCE(tail, '') LIKE ?{cidx} ESCAPE '\\' OR COALESCE(label, '') LIKE ?{cidx} ESCAPE '\\' OR text LIKE ?{cidx} ESCAPE '\\' OR channel_id LIKE ?{cidx} ESCAPE '\\')"
                ));
            }
        }
        if let Some(raw_from) = from_ts.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(norm) = normalize_ts_cursor(raw_from) {
                pvals.push(Box::new(norm.clone()));
                clauses.push(format!("timestamp >= ?{}", pvals.len()));
                count_pvals.push(Box::new(norm));
                count_clauses.push(format!("timestamp >= ?{}", count_pvals.len()));
            }
        }
        if let Some(raw_to) = to_ts.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(norm) = normalize_ts_cursor(raw_to) {
                pvals.push(Box::new(norm.clone()));
                clauses.push(format!("timestamp <= ?{}", pvals.len()));
                count_pvals.push(Box::new(norm));
                count_clauses.push(format!("timestamp <= ?{}", count_pvals.len()));
            }
        }
        if let Some(raw_before) = before_ts.map(str::trim).filter(|s| !s.is_empty()) {
            let Some(norm) = normalize_ts_cursor(raw_before) else {
                return (Vec::new(), 0);
            };
            pvals.push(Box::new(norm));
            clauses.push(format!("timestamp < ?{}", pvals.len()));
        }

        let count_where = if count_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", count_clauses.join(" AND "))
        };
        let count_refs: Vec<&dyn rusqlite::ToSql> = count_pvals.iter().map(|b| b.as_ref()).collect();
        let total: u64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM aviation_msgs {count_where}"),
                count_refs.as_slice(),
                |r| Ok(r.get::<_, i64>(0)?.max(0) as u64),
            )
            .unwrap_or(0);

        let lim = limit.clamp(1, 2000) as i64;
        let off = offset.min(5_000_000) as i64;
        pvals.push(Box::new(lim));
        let lim_idx = pvals.len();
        pvals.push(Box::new(off));
        let off_idx = pvals.len();
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", clauses.join(" AND "))
        };
        let sql = format!(
            "SELECT id, protocol, channel_id, freq_hz, timestamp, tail, flight, label, text, signal_db
             FROM aviation_msgs {where_sql}ORDER BY timestamp DESC, id DESC LIMIT ?{lim_idx} OFFSET ?{off_idx}"
        );
        let refs: Vec<&dyn rusqlite::ToSql> = pvals.iter().map(|b| b.as_ref()).collect();
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(rows) = stmt.query_map(refs.as_slice(), |row| {
                let ts_str: String = row.get(4)?;
                let timestamp = DateTime::parse_from_rfc3339(&ts_str)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                Ok(AviationMessage {
                    id: row.get(0)?,
                    protocol: row.get(1)?,
                    channel_id: row.get(2)?,
                    freq_hz: row.get(3)?,
                    timestamp,
                    tail: row.get(5)?,
                    flight: row.get(6)?,
                    label: row.get(7)?,
                    text: row.get(8)?,
                    signal_db: row.get::<_, Option<f64>>(9)?.map(|v| v as f32),
                })
            }) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        (out, total)
    }

    /// Global database statistics for the full-DB explorer UI.
    pub fn db_stats(&self) -> serde_json::Value {
        let conn = self.conn.lock();
        let transcripts: u64 = conn
            .query_row("SELECT COUNT(*) FROM transcripts", [], |r| Ok(r.get::<_, i64>(0)?.max(0) as u64))
            .unwrap_or(0);
        let recordings: u64 = conn
            .query_row("SELECT COUNT(*) FROM recordings", [], |r| Ok(r.get::<_, i64>(0)?.max(0) as u64))
            .unwrap_or(0);
        let aviation_msgs: u64 = conn
            .query_row("SELECT COUNT(*) FROM aviation_msgs", [], |r| Ok(r.get::<_, i64>(0)?.max(0) as u64))
            .unwrap_or(0);
        let llm_logs: u64 = conn
            .query_row("SELECT COUNT(*) FROM llm_logs", [], |r| Ok(r.get::<_, i64>(0)?.max(0) as u64))
            .unwrap_or(0);
        let distinct_flights: u64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT flt) FROM (
                    SELECT UPPER(TRIM(flight)) AS flt FROM transcripts WHERE flight IS NOT NULL AND TRIM(flight) != ''
                    UNION
                    SELECT UPPER(TRIM(flight)) AS flt FROM aviation_msgs WHERE flight IS NOT NULL AND TRIM(flight) != ''
                )",
                [],
                |r| Ok(r.get::<_, i64>(0)?.max(0) as u64),
            )
            .unwrap_or(0);
        let earliest_ts: Option<String> = conn
            .query_row("SELECT MIN(timestamp) FROM transcripts", [], |r| r.get(0))
            .ok()
            .flatten();
        let latest_ts: Option<String> = conn
            .query_row("SELECT MAX(timestamp) FROM transcripts", [], |r| r.get(0))
            .ok()
            .flatten();
        serde_json::json!({
            "transcripts": transcripts,
            "recordings": recordings,
            "aviation_msgs": aviation_msgs,
            "llm_logs": llm_logs,
            "distinct_flights": distinct_flights,
            "earliest_ts": earliest_ts,
            "latest_ts": latest_ts,
        })
    }

    /// Paginated distinct-flight directory across the entire SQLite database (transcripts + ACARS/VDL2).
    pub fn query_flights_history(
        &self,
        q: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> (Vec<serde_json::Value>, u64) {
        let conn = self.conn.lock();
        let search = q.map(str::trim).filter(|s| !s.is_empty()).map(|s| s.to_ascii_uppercase());
        let like_pat = search.as_deref().map(escape_like);
        let mut by_flight: std::collections::HashMap<String, (u64, u64, String, String, String)> =
            std::collections::HashMap::new();

        let tr_sql = if like_pat.is_some() {
            "SELECT flight, timestamp, channel_name, text FROM transcripts WHERE flight IS NOT NULL AND TRIM(flight) != '' AND UPPER(flight) LIKE ?1 ESCAPE '\\'"
        } else {
            "SELECT flight, timestamp, channel_name, text FROM transcripts WHERE flight IS NOT NULL AND TRIM(flight) != ''"
        };
        if let Ok(mut stmt) = conn.prepare(tr_sql) {
            let mut collect_tr = |r: &rusqlite::Row<'_>| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            };
            let rows_vec: Vec<_> = if let Some(ref pat) = like_pat {
                stmt.query_map(params![pat], &mut collect_tr).map(|it| it.flatten().collect()).unwrap_or_default()
            } else {
                stmt.query_map([], &mut collect_tr).map(|it| it.flatten().collect()).unwrap_or_default()
            };
            for (flt_csv, ts, ch, txt) in rows_vec {
                for part in flt_csv.split(',') {
                    let code = part.trim().to_ascii_uppercase();
                    if code.len() < 3 {
                        continue;
                    }
                    if let Some(ref pat) = search {
                        if !code.contains(pat.as_str()) {
                            continue;
                        }
                    }
                    let e = by_flight
                        .entry(code)
                        .or_insert_with(|| (0, 0, String::new(), String::new(), String::new()));
                    e.0 += 1;
                    if ts > e.2 {
                        e.2 = ts.clone();
                        e.3 = ch.clone();
                        e.4 = txt.clone();
                    }
                }
            }
        }
        let av_sql = if like_pat.is_some() {
            "SELECT flight, timestamp, protocol, text FROM aviation_msgs WHERE flight IS NOT NULL AND TRIM(flight) != '' AND UPPER(flight) LIKE ?1 ESCAPE '\\'"
        } else {
            "SELECT flight, timestamp, protocol, text FROM aviation_msgs WHERE flight IS NOT NULL AND TRIM(flight) != ''"
        };
        if let Ok(mut stmt) = conn.prepare(av_sql) {
            let mut collect_av = |r: &rusqlite::Row<'_>| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            };
            let rows_vec: Vec<_> = if let Some(ref pat) = like_pat {
                stmt.query_map(params![pat], &mut collect_av).map(|it| it.flatten().collect()).unwrap_or_default()
            } else {
                stmt.query_map([], &mut collect_av).map(|it| it.flatten().collect()).unwrap_or_default()
            };
            for (flt, ts, proto, txt) in rows_vec {
                let code = flt.trim().to_ascii_uppercase();
                if code.len() < 3 {
                    continue;
                }
                if let Some(ref pat) = search {
                    if !code.contains(pat.as_str()) {
                        continue;
                    }
                }
                let e = by_flight
                    .entry(code)
                    .or_insert_with(|| (0, 0, String::new(), String::new(), String::new()));
                e.1 += 1;
                if ts > e.2 {
                    e.2 = ts;
                    e.3 = proto;
                    e.4 = txt;
                }
            }
        }

        let mut items: Vec<(String, u64, u64, String, String, String)> = by_flight
            .into_iter()
            .map(|(k, (tc, ac, ts, ch, txt))| (k, tc, ac, ts, ch, txt))
            .collect();
        items.sort_by(|a, b| b.3.cmp(&a.3));
        let total = items.len() as u64;
        let lim = limit.clamp(1, 500);
        let page: Vec<serde_json::Value> = items
            .into_iter()
            .skip(offset)
            .take(lim)
            .map(|(flight, tr_count, av_count, last_ts, last_channel, last_text)| {
                serde_json::json!({
                    "flight": flight,
                    "tr_count": tr_count,
                    "av_count": av_count,
                    "last_ts": last_ts,
                    "last_channel": last_channel,
                    "last_text": last_text,
                })
            })
            .collect();
        (page, total)
    }

    /// Enforce maximum disk usage for `recordings_dir` by deleting the oldest `.wav` files first (FIFO).
    /// Keeps transcript text in SQLite (clearing `audio_url` for deleted WAVs so history remains readable).
    pub fn enforce_disk_quota(&self, recordings_dir: &Path, max_bytes: u64) -> DiskUsage {
        let _guard = self.prune_lock.lock();
        let mut files: Vec<(std::time::SystemTime, u64, String, std::path::PathBuf)> = Vec::new();
        let mut total_bytes: u64 = 0;

        collect_wavs_recursive(recordings_dir, recordings_dir, &mut files, &mut total_bytes);

        let mut pruned_files = 0usize;
        if max_bytes > 0 && total_bytes > max_bytes {
            // Sort oldest first (FIFO)
            files.sort_by_key(|f| f.0);
            let mut deleted_names: Vec<String> = Vec::new();
            for (_mtime, sz, fname, path) in &files {
                if total_bytes <= max_bytes {
                    break;
                }
                if std::fs::remove_file(path).is_ok() {
                    cleanup_empty_parents(path, recordings_dir);
                    total_bytes = total_bytes.saturating_sub(*sz);
                    pruned_files += 1;
                    deleted_names.push(fname.clone());
                }
            }
            if !deleted_names.is_empty() {
                let conn = self.conn.lock();
                let _ = conn.execute_batch("BEGIN IMMEDIATE;");
                for fname in &deleted_names {
                    let _ = conn.execute("DELETE FROM recordings WHERE file_name = ?1", params![fname]);
                    let url = format!("/api/recordings/{fname}");
                    let _ = conn.execute(
                        "UPDATE transcripts SET audio_url = NULL WHERE audio_url = ?1",
                        params![url],
                    );
                }
                let _ = conn.execute_batch("COMMIT;");
            }
        }

        DiskUsage {
            used_bytes: total_bytes,
            file_count: files.len().saturating_sub(pruned_files),
            pruned_files,
        }
    }

    /// O(K log N) SQLite-indexed FIFO pruner for hot-path 24/7 operation (scales cleanly to 1M+ WAV files
    /// without ever calling `fs::read_dir` on every recording!).
    /// Re-reads `disk_used_bytes` strictly inside `prune_lock` to prevent concurrent over-deletion,
    /// checks filesystem removal errors, and commits DB deletions inside a checked IMMEDIATE transaction
    /// before updating accounting.
    pub fn prune_oldest_indexed(
        &self,
        recordings_dir: &Path,
        disk_used_bytes: &RwLock<u64>,
        disk_file_count: &RwLock<usize>,
        max_bytes: u64,
    ) -> Result<(u64, usize)> {
        if max_bytes == 0 {
            return Ok((0, 0));
        }
        let _guard = self.prune_lock.lock();
        let mut total_freed: u64 = 0;
        let mut total_removed: usize = 0;

        loop {
            let current_used = *disk_used_bytes.read();
            if current_used <= max_bytes {
                break;
            }
            let target_free = current_used - max_bytes;
            let mut conn = self.conn.lock();

            let mut batch: Vec<(String, u64)> = Vec::new();
            {
                let mut stmt = conn.prepare_cached(
                    "SELECT file_name, size_bytes FROM recordings ORDER BY started_at ASC LIMIT 256",
                )?;
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?.max(0) as u64))
                })?;
                for r in rows.flatten() {
                    batch.push(r);
                }
            }
            if batch.is_empty() {
                break;
            }

            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut batch_freed: u64 = 0;
            let mut batch_removed: usize = 0;
            let mut any_io_failure = false;

            for (fname, db_sz) in &batch {
                if batch_freed >= target_free {
                    break;
                }
                let path = recordings_dir.join(fname);
                let sz = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(*db_sz);
                let physically_removed = match std::fs::remove_file(&path) {
                    Ok(()) => {
                        cleanup_empty_parents(&path, recordings_dir);
                        true
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(e) => {
                        tracing::warn!(file = %fname, "FIFO prune remove_file failed; preserving DB row & accounting: {e}");
                        any_io_failure = true;
                        continue;
                    }
                };
                tx.execute("DELETE FROM recordings WHERE file_name = ?1", params![fname])?;
                let url = format!("/api/recordings/{fname}");
                tx.execute(
                    "UPDATE transcripts SET audio_url = NULL WHERE audio_url = ?1",
                    params![url],
                )?;
                if physically_removed {
                    batch_freed = batch_freed.saturating_add(sz);
                    batch_removed += 1;
                }
            }
            tx.commit()?;

            if batch_freed > 0 || batch_removed > 0 {
                let mut used = disk_used_bytes.write();
                *used = used.saturating_sub(batch_freed);
                let mut cnt = disk_file_count.write();
                *cnt = cnt.saturating_sub(batch_removed);
                total_freed = total_freed.saturating_add(batch_freed);
                total_removed += batch_removed;
            }

            // Keep advancing past full 256-row NotFound-cleaned batches; stop only on partial batch or IO failure
            if batch.len() < 256 || (batch_removed == 0 && any_io_failure) {
                break;
            }
        }
        Ok((total_freed, total_removed))
    }
}

/// Recursively collect `.wav` files (supports both legacy flat files and `YYYY/MM/DD/HH/MM/*.wav` sharding).
fn collect_wavs_recursive(
    base: &Path,
    dir: &Path,
    out: &mut Vec<(std::time::SystemTime, u64, String, std::path::PathBuf)>,
    total_bytes: &mut u64,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let Ok(ft) = ent.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_wavs_recursive(base, &p, out, total_bytes);
            continue;
        }
        let is_rec_audio = matches!(
            p.extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            Some("wav") | Some("ogg") | Some("m4a") | Some("flac")
        );
        if !ft.is_file() || !is_rec_audio {
            continue;
        }
        if let Ok(meta) = ent.metadata() {
            let sz = meta.len();
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            if let Ok(rel) = p.strip_prefix(base) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                *total_bytes = total_bytes.saturating_add(sz);
                out.push((mtime, sz, rel_str, p));
            }
        }
    }
}

impl Database {
    /// Return oldest `.wav` recordings older than `min_age_hours` for low-load compression.
    /// Excludes untranscribed recordings younger than 25h so STT backfill never races compression,
    /// and skips IDs in `exclude_ids` so failed/unshrinkable files never starve newer WAVs.
    pub fn query_uncompressed_wavs(
        &self,
        min_age_hours: u32,
        exclude_ids: &std::collections::HashSet<String>,
        limit: usize,
    ) -> Vec<(String, String, u64)> {
        let now = Utc::now();
        let cutoff = fmt_utc(now - Duration::hours(min_age_hours as i64));
        // 25h margin vs 24h STT backfill window so in-flight backfill never races compression
        let backfill_cutoff = fmt_utc(now - Duration::hours(25));
        let conn = self.conn.lock();
        let mut stmt = match conn.prepare(
            "SELECT r.id, r.file_name, r.size_bytes
             FROM recordings r
             WHERE r.started_at < ?1
               AND r.file_name LIKE '%.wav'
               AND (EXISTS (SELECT 1 FROM transcripts t WHERE t.recording_id = r.id) OR r.started_at < ?2)
             ORDER BY r.started_at ASC LIMIT ?3",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let cap = limit.clamp(1, 500);
        let fetch_lim = (cap + exclude_ids.len()).min(2000) as i64;
        stmt.query_map(params![cutoff, backfill_cutoff, fetch_lim], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?.max(0) as u64,
            ))
        })
        .ok()
        .map(|rows| {
            rows.filter_map(|r| r.ok())
                .filter(|(id, _, _)| !exclude_ids.contains(id))
                .take(cap)
                .collect()
        })
        .unwrap_or_default()
    }

    /// Concurrency-safe atomic commit of a compressed recording under `prune_lock`:
    /// renames `tmp_path -> out_path`, updates `recordings` & `transcripts.audio_url` in an IMMEDIATE
    /// transaction, removes `in_path`, and returns `Ok(Some(freed_bytes))` (or cleans up `tmp_path`/`out_path` on skip/error).
    pub fn commit_compressed_recording(
        &self,
        rec_id: &str,
        old_file_name: &str,
        new_file_name: &str,
        in_path: &Path,
        tmp_path: &Path,
        out_path: &Path,
    ) -> Result<Option<u64>> {
        let _guard = self.prune_lock.lock();
        let old_sz = match std::fs::metadata(in_path) {
            Ok(m) => m.len(),
            Err(_) => {
                let _ = std::fs::remove_file(tmp_path);
                return Ok(None);
            }
        };
        let new_sz = match std::fs::metadata(tmp_path) {
            Ok(m) if m.len() > 0 && m.len() < old_sz => m.len(),
            _ => {
                let _ = std::fs::remove_file(tmp_path);
                return Ok(None);
            }
        };
        // Support atomic cross-filesystem move (`/tmp` tmpfs -> SSD `recordings_dir`):
        // stream to a same-FS hidden sibling temp file first, then atomically rename.
        if std::fs::rename(tmp_path, out_path).is_err() {
            let sibling_tmp = out_path.with_file_name(format!(
                ".oaw_cmp_{}.tmp",
                out_path.file_name().and_then(|s| s.to_str()).unwrap_or("rec")
            ));
            let copied = std::fs::copy(tmp_path, &sibling_tmp).is_ok()
                && std::fs::File::open(&sibling_tmp).and_then(|f| f.sync_all()).is_ok()
                && std::fs::rename(&sibling_tmp, out_path).is_ok();
            let _ = std::fs::remove_file(tmp_path);
            if !copied {
                let _ = std::fs::remove_file(&sibling_tmp);
                return Ok(None);
            }
        }
        let mut conn = self.conn.lock();
        let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
            Ok(t) => t,
            Err(e) => {
                let _ = std::fs::remove_file(out_path);
                return Err(e.into());
            }
        };
        let n = match tx.execute(
            "UPDATE recordings SET file_name = ?1, size_bytes = ?2 WHERE id = ?3 AND file_name = ?4",
            params![new_file_name, new_sz as i64, rec_id, old_file_name],
        ) {
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_file(out_path);
                return Err(e.into());
            }
        };
        if n == 0 {
            let _ = std::fs::remove_file(out_path);
            return Ok(None);
        }
        let old_url = format!("/api/recordings/{}", old_file_name);
        let new_url = format!("/api/recordings/{}", new_file_name);
        if let Err(e) = tx.execute(
            "UPDATE transcripts SET audio_url = ?1 WHERE recording_id = ?2 OR audio_url = ?3",
            params![new_url, rec_id, old_url],
        ) {
            let _ = std::fs::remove_file(out_path);
            return Err(e.into());
        }
        if let Err(e) = tx.commit() {
            let _ = std::fs::remove_file(out_path);
            return Err(e.into());
        }
        if let Err(e) = std::fs::remove_file(in_path) {
            tracing::warn!(path = %in_path.display(), "Compressed recording committed but failed to remove old WAV: {e}");
            Ok(Some(0))
        } else {
            Ok(Some(old_sz.saturating_sub(new_sz)))
        }
    }
}

/// Remove now-empty `YYYY/MM/DD/HH/MM` parent directories after pruning a WAV, stopping strictly below `stop_dir`.
fn cleanup_empty_parents(file_path: &Path, stop_dir: &Path) {
    let mut cur = file_path.parent();
    while let Some(dir) = cur {
        if dir == stop_dir {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use uuid::Uuid;

    #[test]
    fn test_sqlite_persistence_pagination_and_fifo_pruner() {
        let tmp = std::env::temp_dir().join(format!("oaw-db-test-{}", Uuid::new_v4()));
        let rec_dir = tmp.join("recordings");
        std::fs::create_dir_all(&rec_dir).unwrap();
        let db = Database::open(tmp.join("openairwave.db")).unwrap();

        let t0 = Utc::now() - Duration::minutes(10);
        for i in 0..3 {
            let fname = format!("clip_{i}.wav");
            let p = rec_dir.join(&fname);
            std::fs::write(&p, vec![0u8; 4096]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(15));

            let ts = t0 + Duration::minutes(i * 2);
            let rec = RecordingEntry {
                id: format!("rec-{i}"),
                channel_id: "twr".into(),
                channel_name: "Tower".into(),
                device_id: "dev1".into(),
                freq_hz: 118_100_000,
                mode: DemodMode::Am,
                started_at: ts,
                duration_secs: 4.0,
                file_name: fname.clone(),
                transcript: None,
            };
            db.insert_recording(&rec, 4096).unwrap();
            let tr = TranscriptEntry {
                id: format!("tr-{i}"),
                recording_id: Some(rec.id.clone()),
                channel_id: "twr".into(),
                channel_name: "Tower".into(),
                freq_hz: 119_325_000,
                timestamp: ts,
                duration_secs: 4.0,
                text: format!("Cleared for takeoff #{i}"),
                flight: Some(format!("UAL017{i}")),
                audio_url: Some(format!("/api/recordings/{fname}")),
                latency_ms: 420,
            };
            db.insert_transcript(&tr, &rec_dir).unwrap();
        }

        // Verify newest-first ordering and flight persistence
        let all = db.query_transcripts(None, None, 10);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].id, "tr-2");
        assert_eq!(all[0].flight.as_deref(), Some("UAL0172"));

        // Verify `before_ts` cursor pagination with both `+00:00` and `Z` formats (strictly exclusive!)
        let cursor_z = all[0].timestamp.to_rfc3339_opts(SecondsFormat::Secs, true);
        let older_z = db.query_transcripts(None, Some(&cursor_z), 10);
        assert!(
            older_z.iter().all(|t| t.id != all[0].id),
            "Z cursor must strictly exclude boundary record"
        );
        let older = db.query_transcripts(None, Some(&all[0].timestamp.to_rfc3339()), 10);
        assert_eq!(older.len(), 2);
        assert_eq!(older[0].id, "tr-1");
        // Verify oldest boundary returns empty (end-of-history detection)
        let before_oldest = db.query_transcripts(None, Some(&all[2].timestamp.to_rfc3339()), 10);
        assert!(before_oldest.is_empty());

        // Enforce 8192-byte quota -> oldest clip (clip_0.wav) must be pruned, audio_url cleared
        let usage = db.enforce_disk_quota(&rec_dir, 8192);
        assert_eq!(usage.pruned_files, 1);
        assert_eq!(usage.file_count, 2);
        assert!(!rec_dir.join("clip_0.wav").exists());
        assert!(rec_dir.join("clip_2.wav").exists());

        let after = db.query_transcripts(None, None, 10);
        let tr0 = after.iter().find(|t| t.id == "tr-0").unwrap();
        assert!(tr0.audio_url.is_none(), "pruned clip audio_url should be cleared");

        // Delayed STT referencing an already-pruned WAV must store audio_url = None
        let delayed = TranscriptEntry {
            id: "tr-delayed".into(),
            recording_id: Some("rec-0".into()),
            channel_id: "twr".into(),
            channel_name: "Tower".into(),
            freq_hz: 118_100_000,
            timestamp: Utc::now(),
            duration_secs: 2.0,
            text: "Delayed transcript".into(),
            flight: None,
            audio_url: Some("/api/recordings/clip_0.wav".into()),
            latency_ms: 100,
        };
        db.insert_transcript(&delayed, &rec_dir).unwrap();
        let got = db.query_transcripts(None, None, 1);
        assert!(got[0].audio_url.is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_indexed_pruner_concurrent_no_over_delete() {
        let tmp = std::env::temp_dir().join(format!("oaw-db-conc-{}", Uuid::new_v4()));
        let rec_dir = tmp.join("recordings");
        std::fs::create_dir_all(&rec_dir).unwrap();
        let db = std::sync::Arc::new(Database::open(tmp.join("openairwave.db")).unwrap());

        let t0 = Utc::now() - Duration::minutes(20);
        for i in 0..6 {
            let rel = format!("2026/12/23/09/{:02}/clip_{i}.wav", i);
            let p = rec_dir.join(&rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, vec![0u8; 4096]).unwrap();
            let rec = RecordingEntry {
                id: format!("rec-{i}"),
                channel_id: "twr".into(),
                channel_name: "Tower".into(),
                device_id: "dev1".into(),
                freq_hz: 118_100_000,
                mode: DemodMode::Am,
                started_at: t0 + Duration::minutes(i as i64),
                duration_secs: 2.0,
                file_name: rel,
                transcript: None,
            };
            db.insert_recording(&rec, 4096).unwrap();
        }

        let used = std::sync::Arc::new(RwLock::new(6 * 4096u64));
        let count = std::sync::Arc::new(RwLock::new(6usize));
        // Quota = 4 * 4096 -> exactly 2 oldest files should be pruned even with 4 concurrent pruners!
        let mut handles = Vec::new();
        for _ in 0..4 {
            let db_c = std::sync::Arc::clone(&db);
            let used_c = std::sync::Arc::clone(&used);
            let cnt_c = std::sync::Arc::clone(&count);
            let dir_c = rec_dir.clone();
            handles.push(std::thread::spawn(move || {
                db_c.prune_oldest_indexed(&dir_c, &used_c, &cnt_c, 4 * 4096)
                    .unwrap()
            }));
        }
        let mut total_removed = 0usize;
        for h in handles {
            let (_freed, rem) = h.join().unwrap();
            total_removed += rem;
        }
        assert_eq!(total_removed, 2, "Concurrent pruners must NOT over-delete!");
        assert_eq!(*used.read(), 4 * 4096);
        assert_eq!(*count.read(), 4);
        assert!(!rec_dir.join("2026/12/23/09/00").exists(), "Empty minute dir should be cleaned up");
        assert!(rec_dir.join("2026/12/23/09/02/clip_2.wav").exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_indexed_pruner_handles_missing_and_unremovable_files() {
        let tmp = std::env::temp_dir().join(format!("oaw-db-fail-{}", Uuid::new_v4()));
        let rec_dir = tmp.join("recordings");
        std::fs::create_dir_all(&rec_dir).unwrap();
        let db = Database::open(tmp.join("openairwave.db")).unwrap();

        let t0 = Utc::now() - Duration::minutes(10);
        // File 0: physically a directory (remove_file fails with EISDIR -> must NOT delete DB row or decrement!)
        let dir_as_file = "2026/12/23/09/00/stuck.wav";
        std::fs::create_dir_all(rec_dir.join(dir_as_file)).unwrap();
        db.insert_recording(
            &RecordingEntry {
                id: "rec-stuck".into(),
                channel_id: "twr".into(),
                channel_name: "Tower".into(),
                device_id: "dev1".into(),
                freq_hz: 118_100_000,
                mode: DemodMode::Am,
                started_at: t0,
                duration_secs: 2.0,
                file_name: dir_as_file.into(),
                transcript: None,
            },
            4096,
        )
        .unwrap();

        // File 1: already missing on disk (NotFound -> SHOULD clean DB row and decrement!)
        db.insert_recording(
            &RecordingEntry {
                id: "rec-missing".into(),
                channel_id: "twr".into(),
                channel_name: "Tower".into(),
                device_id: "dev1".into(),
                freq_hz: 118_100_000,
                mode: DemodMode::Am,
                started_at: t0 + Duration::minutes(1),
                duration_secs: 2.0,
                file_name: "2026/12/23/09/01/missing.wav".into(),
                transcript: None,
            },
            4096,
        )
        .unwrap();

        let used = RwLock::new(8192u64);
        let count = RwLock::new(2usize);
        let (freed, removed) = db.prune_oldest_indexed(&rec_dir, &used, &count, 0).unwrap_or((0, 0));
        assert_eq!((freed, removed), (0, 0), "max_bytes=0 means unlimited");

        let (freed, removed) = db.prune_oldest_indexed(&rec_dir, &used, &count, 1024).unwrap();
        assert_eq!(removed, 0, "NotFound stale row must NOT subtract from physical disk accounting");
        assert_eq!(freed, 0);
        assert_eq!(*used.read(), 8192);
        assert_eq!(*count.read(), 2);
        let rem_rows = db.query_recordings(None, 10);
        assert_eq!(rem_rows.len(), 1, "Stale NotFound DB row must still be cleaned up while stuck dir is preserved");
        assert_eq!(rem_rows[0].id, "rec-stuck");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
