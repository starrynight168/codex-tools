use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

use crate::token_usage::{
    local_date_key, local_midnight_epoch, normalize_codex_model, round_cost, CodexDailyUsage,
    CodexHourlyUsage, CodexModelUsage, CodexTokenTotals, CodexUsageMetrics, CodexUsageRanges,
};

const USAGE_DB_FILE_NAME: &str = "codex-usage-history.sqlite3";
const DAY_SECONDS: i64 = 24 * 60 * 60;
const RANGE_KEYS: [&str; 6] = ["today", "last24h", "last7d", "last14d", "last30d", "all"];

#[derive(Debug, Clone)]
pub(crate) struct UsageEventInput {
    pub(crate) session_id: String,
    pub(crate) timestamp: i64,
    pub(crate) model: String,
    pub(crate) request_model: Option<String>,
    pub(crate) fresh_input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_creation_tokens: u64,
    pub(crate) reasoning_tokens: u64,
    pub(crate) input_cost_usd: Option<f64>,
    pub(crate) output_cost_usd: Option<f64>,
    pub(crate) cache_read_cost_usd: Option<f64>,
    pub(crate) cache_creation_cost_usd: Option<f64>,
    pub(crate) cost_usd: f64,
    pub(crate) duration_ms: Option<i64>,
    pub(crate) cost_multiplier: f64,
    pub(crate) service_tier: Option<String>,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) cwd: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PersistedUsageSummary {
    pub(crate) last_24h: CodexTokenTotals,
    pub(crate) last_3d: CodexTokenTotals,
    pub(crate) last_7d: CodexTokenTotals,
    pub(crate) last_30d: CodexTokenTotals,
    pub(crate) ranges: CodexUsageRanges,
    pub(crate) models_by_range: BTreeMap<String, Vec<CodexModelUsage>>,
    pub(crate) daily_trend: Vec<CodexDailyUsage>,
    pub(crate) hourly_today: Vec<CodexHourlyUsage>,
    pub(crate) hourly_last24h: Vec<CodexHourlyUsage>,
    pub(crate) event_log_count: usize,
    pub(crate) cc_switch_sync_warning: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct MetricsAcc {
    requests: usize,
    fresh_input: u64,
    output: u64,
    cache_read: u64,
    cache_creation: u64,
    cost: f64,
    speed_output: u64,
    speed_duration_ms: i64,
    ttft_sum_ms: i64,
    ttft_count: usize,
}

impl MetricsAcc {
    fn add_counts(
        &mut self,
        requests: usize,
        fresh_input: u64,
        output: u64,
        cache_read: u64,
        cache_creation: u64,
        cost: f64,
    ) {
        self.requests = self.requests.saturating_add(requests);
        self.fresh_input = self.fresh_input.saturating_add(fresh_input);
        self.output = self.output.saturating_add(output);
        self.cache_read = self.cache_read.saturating_add(cache_read);
        self.cache_creation = self.cache_creation.saturating_add(cache_creation);
        self.cost += cost;
    }

    fn observe_perf(&mut self, output: u64, duration_ms: Option<i64>, first_token_ms: Option<i64>) {
        if let Some(dur) = duration_ms {
            let gen_ms = match first_token_ms {
                Some(ttft) if dur > ttft && ttft > 0 => dur - ttft,
                _ => dur,
            };
            if gen_ms > 0 && output > 0 {
                self.speed_output = self.speed_output.saturating_add(output);
                self.speed_duration_ms = self.speed_duration_ms.saturating_add(gen_ms);
            }
        }
        if let Some(ttft) = first_token_ms {
            if ttft > 0 {
                self.ttft_sum_ms = self.ttft_sum_ms.saturating_add(ttft);
                self.ttft_count += 1;
            }
        }
    }

    fn into_metrics(self) -> CodexUsageMetrics {
        let real_total = self
            .fresh_input
            .saturating_add(self.output)
            .saturating_add(self.cache_creation)
            .saturating_add(self.cache_read);
        let denom = self
            .fresh_input
            .saturating_add(self.cache_creation)
            .saturating_add(self.cache_read);
        let cache_hit_rate = if denom > 0 {
            self.cache_read as f64 / denom as f64
        } else {
            0.0
        };
        CodexUsageMetrics {
            requests: self.requests,
            fresh_input_tokens: self.fresh_input,
            output_tokens: self.output,
            cache_read_tokens: self.cache_read,
            cache_creation_tokens: self.cache_creation,
            real_total_tokens: real_total,
            cache_hit_rate,
            total_cost_usd: round_cost(self.cost),
        }
    }

    fn into_model_usage(&self, model: &str) -> CodexModelUsage {
        let m = self.clone().into_metrics();
        let avg_tok_per_sec = if self.speed_duration_ms > 0 && self.speed_output > 0 {
            Some((self.speed_output as f64 * 1000.0) / self.speed_duration_ms as f64)
        } else {
            None
        };
        let avg_first_token_ms = if self.ttft_count > 0 {
            Some(self.ttft_sum_ms / self.ttft_count as i64)
        } else {
            None
        };
        CodexModelUsage {
            model: model.to_string(),
            requests: m.requests,
            fresh_input_tokens: m.fresh_input_tokens,
            output_tokens: m.output_tokens,
            cache_read_tokens: m.cache_read_tokens,
            cache_creation_tokens: m.cache_creation_tokens,
            real_total_tokens: m.real_total_tokens,
            cache_hit_rate: m.cache_hit_rate,
            total_cost_usd: m.total_cost_usd,
            avg_tok_per_sec,
            avg_first_token_ms,
        }
    }
}

pub(crate) fn default_usage_db_path() -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or_else(|| "无法读取 HOME 目录".to_string())?;
    let target = home.join(".codex-tools").join(USAGE_DB_FILE_NAME);
    if !target.exists() {
        if let Ok(legacy_dir) = crate::app_paths::app_data_dir_without_tauri() {
            let legacy = legacy_dir.join(USAGE_DB_FILE_NAME);
            if legacy.exists() {
                if let Some(parent) = target.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if fs::rename(&legacy, &target).is_err() {
                    if fs::copy(&legacy, &target).is_ok() {
                        let _ = fs::remove_file(&legacy);
                    }
                }
                for suffix in ["-wal", "-shm"] {
                    let leg_side = PathBuf::from(format!("{}{}", legacy.display(), suffix));
                    let tgt_side = PathBuf::from(format!("{}{}", target.display(), suffix));
                    if leg_side.exists() {
                        if fs::rename(&leg_side, &tgt_side).is_err() {
                            let _ = fs::copy(&leg_side, &tgt_side);
                            let _ = fs::remove_file(&leg_side);
                        }
                    }
                }
            }
        }
    }
    Ok(target)
}

pub(crate) fn default_cc_switch_db_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".cc-switch").join("cc-switch.db"))
}

fn make_event_key(
    session_id: &str,
    timestamp: i64,
    fresh_input: u64,
    output: u64,
    cache_read: u64,
) -> String {
    let total_input = fresh_input.saturating_add(cache_read);
    format!("{session_id}:{timestamp}:{total_input}:{output}:{cache_read}")
}

fn occurrence_key(base: String, counts: &mut HashMap<String, usize>) -> String {
    let count = counts.entry(base.clone()).or_default();
    let key = if *count == 0 { base } else { format!("{base}:dup:{count}") };
    *count += 1;
    key
}

/// 从 cc-switch 的 `codex_session:thread-v1:<session_id>:<seq>` 提取标准 session_id。
fn extract_session_id_from_request_id(request_id: &str) -> &str {
    if let Some(rest) = request_id.strip_prefix("codex_session:thread-v1:") {
        if let Some((sid, _)) = rest.rsplit_once(':') {
            if !sid.is_empty() {
                return sid;
            }
        }
    }
    request_id
}

fn open_usage_db(path: &Path) -> Result<Connection, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("无法创建用量数据库目录 {}: {error}", parent.display()))?;
    }
    let mut conn = Connection::open(path)
        .map_err(|error| format!("无法打开用量数据库 {}: {error}", path.display()))?;
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA busy_timeout = 3000;
        CREATE TABLE IF NOT EXISTS codex_usage_events (
            event_key TEXT PRIMARY KEY,
            source TEXT NOT NULL,
            session_id TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            model TEXT NOT NULL,
            fresh_input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            cache_read_tokens INTEGER NOT NULL,
            cache_creation_tokens INTEGER NOT NULL,
            cost_usd REAL NOT NULL,
            duration_ms INTEGER,
            first_token_ms INTEGER,
            cost_multiplier REAL NOT NULL DEFAULT 1.0,
            request_model TEXT,
            reasoning_tokens INTEGER,
            input_cost_usd REAL,
            output_cost_usd REAL,
            cache_read_cost_usd REAL,
            cache_creation_cost_usd REAL,
            status_code INTEGER,
            service_tier TEXT,
            reasoning_effort TEXT,
            cwd TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_codex_usage_events_ts ON codex_usage_events(timestamp);
        CREATE TABLE IF NOT EXISTS cc_archived_event_keys (
            event_key TEXT PRIMARY KEY
        );
        CREATE TABLE IF NOT EXISTS cc_event_aliases (
            event_key TEXT PRIMARY KEY,
            target_key TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS codex_usage_daily_rollups (
            date TEXT NOT NULL,
            model TEXT NOT NULL,
            source TEXT NOT NULL,
            requests INTEGER NOT NULL,
            fresh_input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            cache_read_tokens INTEGER NOT NULL,
            cache_creation_tokens INTEGER NOT NULL,
            cost_usd REAL NOT NULL,
            PRIMARY KEY (date, model, source)
        );
        CREATE TABLE IF NOT EXISTS usage_sync_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        ",
    )
    .map_err(|error| format!("初始化用量数据库表失败: {error}"))?;
    // 兼容已建旧库，按需补齐性能与倍率列
    for alter_sql in [
        "ALTER TABLE codex_usage_events ADD COLUMN duration_ms INTEGER",
        "ALTER TABLE codex_usage_events ADD COLUMN first_token_ms INTEGER",
        "ALTER TABLE codex_usage_events ADD COLUMN cost_multiplier REAL NOT NULL DEFAULT 1.0",
        "ALTER TABLE codex_usage_events ADD COLUMN request_model TEXT",
        "ALTER TABLE codex_usage_events ADD COLUMN reasoning_tokens INTEGER",
        "ALTER TABLE codex_usage_events ADD COLUMN input_cost_usd REAL",
        "ALTER TABLE codex_usage_events ADD COLUMN output_cost_usd REAL",
        "ALTER TABLE codex_usage_events ADD COLUMN cache_read_cost_usd REAL",
        "ALTER TABLE codex_usage_events ADD COLUMN cache_creation_cost_usd REAL",
        "ALTER TABLE codex_usage_events ADD COLUMN status_code INTEGER",
        "ALTER TABLE codex_usage_events ADD COLUMN service_tier TEXT",
        "ALTER TABLE codex_usage_events ADD COLUMN reasoning_effort TEXT",
        "ALTER TABLE codex_usage_events ADD COLUMN cwd TEXT",
    ] {
        let _ = conn.execute(alter_sql, []);
    }
    let needs_migration: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM usage_sync_meta WHERE key = 'cc_switch_db_sig' AND value LIKE 'v10:%') AND NOT EXISTS(SELECT 1 FROM usage_sync_meta WHERE key = 'cc_archive_marker_migration_v11')",
        [], |row| row.get(0),
    ).map_err(|error| format!("读取历史迁移状态失败: {error}"))?;
    if needs_migration {
        let tx = conn.transaction().map_err(|error| format!("开启历史迁移失败: {error}"))?;
        let cleared = tx.execute("DELETE FROM cc_archived_event_keys", [])
            .map_err(|error| format!("恢复历史明细失败: {error}"))?;
        if cleared > 0 {
            tx.execute("INSERT OR REPLACE INTO usage_sync_meta VALUES ('cc_history_review_required', '1')", [])
                .map_err(|error| format!("记录历史核对提示失败: {error}"))?;
        }
        tx.execute("INSERT OR REPLACE INTO usage_sync_meta VALUES ('cc_archive_marker_migration_v11', '1')", [])
            .map_err(|error| format!("保存历史迁移状态失败: {error}"))?;
        tx.commit().map_err(|error| format!("提交历史迁移失败: {error}"))?;
    }
    Ok(conn)
}

fn file_signature(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let wal_path = PathBuf::from(format!("{}-wal", path.display()));
    let (wal_len, wal_mtime) = fs::metadata(&wal_path)
        .ok()
        .map(|wm| {
            let wt = wm
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            (wm.len(), wt)
        })
        .unwrap_or((0, 0));
    Some(format!(
        "v11:{}:{}:{}:{}",
        meta.len(),
        mtime,
        wal_len,
        wal_mtime
    ))
}

fn import_cc_switch_db_if_needed(conn: &mut Connection, cc_db_path: &Path) -> Result<(), String> {
    let Some(sig) = file_signature(cc_db_path) else {
        return Ok(());
    };
    let prev_sig: Option<String> = conn
        .query_row(
            "SELECT value FROM usage_sync_meta WHERE key = 'cc_switch_db_sig'",
            [],
            |row| row.get(0),
        )
        .ok();
    if prev_sig.as_deref() == Some(sig.as_str()) {
        return Ok(());
    }

    let cc_conn = Connection::open_with_flags(
        cc_db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("只读打开 cc-switch.db 失败: {error}"))?;

    // 1. 导入 proxy_request_logs 中的 codex 明细
    struct CcImportRow {
        key: String,
        legacy_key: String,
        data_source: String,
        sid: String,
        ts: i64,
        model: String,
        request_model: Option<String>,
        fresh_in: u64,
        out: u64,
        cr: u64,
        cc: u64,
        in_cost: Option<f64>,
        out_cost: Option<f64>,
        cr_cost: Option<f64>,
        cc_cost: Option<f64>,
        cost: f64,
        dur: Option<i64>,
        ttft: Option<i64>,
        mult: f64,
        status_code: Option<i64>,
    }
    let mut events_to_insert: Vec<CcImportRow> = Vec::new();
    let mut occurrences: HashMap<String, usize> = HashMap::new();
    {
        let mut stmt = cc_conn
            .prepare(
                "SELECT request_id, NULLIF(session_id, ''), model, request_model, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                        CAST(input_cost_usd AS REAL), CAST(output_cost_usd AS REAL), CAST(cache_read_cost_usd AS REAL), CAST(cache_creation_cost_usd AS REAL),
                        CAST(total_cost_usd AS REAL), created_at, COALESCE(duration_ms, latency_ms), first_token_ms, CAST(cost_multiplier AS REAL), status_code, COALESCE(data_source, 'proxy')
                 FROM proxy_request_logs
                 WHERE app_type = 'codex' ORDER BY created_at, request_id",
            )
            .map_err(|error| format!("查询 cc-switch proxy_request_logs 失败: {error}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1).unwrap_or(None),
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3).unwrap_or(None),
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, Option<f64>>(8).unwrap_or(None),
                    row.get::<_, Option<f64>>(9).unwrap_or(None),
                    row.get::<_, Option<f64>>(10).unwrap_or(None),
                    row.get::<_, Option<f64>>(11).unwrap_or(None),
                    row.get::<_, f64>(12).unwrap_or(0.0),
                    row.get::<_, i64>(13)?,
                    row.get::<_, Option<i64>>(14).unwrap_or(None),
                    row.get::<_, Option<i64>>(15).unwrap_or(None),
                    row.get::<_, Option<f64>>(16).unwrap_or(None).unwrap_or(1.0),
                    row.get::<_, Option<i64>>(17).unwrap_or(None),
                    row.get::<_, String>(18)?,
                ))
            })
            .map_err(|error| format!("读取 cc-switch proxy_request_logs 失败: {error}"))?;

        for row in rows {
            let (
                req_id,
                explicit_sid,
                raw_model,
                req_model,
                raw_in,
                raw_out,
                raw_cr,
                raw_cc,
                in_cost,
                out_cost,
                cr_cost,
                cc_cost,
                cost,
                ts,
                duration_ms,
                first_token_ms,
                cost_multiplier,
                status_code,
                data_source,
            ) = row.map_err(|error| format!("解析 cc-switch 明细行失败: {error}"))?;
            let sid = if req_id.starts_with("codex_session:thread-v1:") {
                extract_session_id_from_request_id(&req_id).to_string()
            } else {
                explicit_sid.unwrap_or_else(|| req_id.clone())
            };
            let model = {
                let normalized = normalize_codex_model(&raw_model);
                if normalized.is_empty() {
                    "unknown".to_string()
                } else {
                    normalized
                }
            };
            let input = raw_in.max(0) as u64;
            let cache_read = (raw_cr.max(0) as u64).min(input);
            let fresh_input = input.saturating_sub(cache_read);
            let output = raw_out.max(0) as u64;
            let cache_creation = raw_cc.max(0) as u64;
            let base = make_event_key(&sid, ts, fresh_input, output, cache_read);
            let key = if data_source == "codex_session" {
                occurrence_key(base.clone(), &mut occurrences)
            } else {
                format!("cc-request:{req_id}")
            };
            let legacy_key = if data_source == "codex_session" { key.clone() } else { base };
            events_to_insert.push(CcImportRow {
                key,
                legacy_key,
                data_source,
                sid,
                ts,
                model,
                request_model: req_model.or(Some(raw_model)),
                fresh_in: fresh_input,
                out: output,
                cr: cache_read,
                cc: cache_creation,
                in_cost,
                out_cost,
                cr_cost,
                cc_cost,
                cost: cost.max(0.0),
                dur: duration_ms,
                ttft: first_token_ms,
                mult: if cost_multiplier > 0.0 {
                    cost_multiplier
                } else {
                    1.0
                },
                status_code,
            });
        }
    }

    let mut proxies: HashMap<(u64, u64, u64), Vec<usize>> = HashMap::new();
    for (i, row) in events_to_insert.iter().enumerate() {
        if row.data_source == "proxy" && row.status_code.is_some_and(|s| (200..300).contains(&s)) {
            proxies.entry((row.fresh_in, row.out, row.cr)).or_default().push(i);
        }
    }
    let mut used_proxies = std::collections::HashSet::new();
    let mut aliases = Vec::new();
    let mut suppressed = std::collections::HashSet::new();
    for (i, row) in events_to_insert.iter().enumerate() {
        if row.data_source != "codex_session" { continue; }
        let matched = proxies.get(&(row.fresh_in, row.out, row.cr)).into_iter().flatten()
            .filter(|&&j| !used_proxies.contains(&j))
            .filter(|&&j| {
                let proxy = &events_to_insert[j];
                (proxy.ts - row.ts).abs() <= 600
                    && (proxy.cc == row.cc || row.cc == 0)
                    && (proxy.model == row.model || proxy.model == "unknown" || row.model == "unknown"
                        || proxy.request_model.as_deref().map(normalize_codex_model).as_deref() == Some(row.model.as_str()))
            })
            .min_by_key(|&&j| (events_to_insert[j].ts - row.ts).abs()).copied();
        if let Some(j) = matched {
            used_proxies.insert(j);
            suppressed.insert(i);
            aliases.push((row.key.clone(), events_to_insert[j].key.clone()));
        }
    }
    events_to_insert = events_to_insert.into_iter().enumerate()
        .filter_map(|(i, row)| (!suppressed.contains(&i)).then_some(row)).collect();

    // 2. 导入 usage_daily_rollups 中的 codex 历史日聚合（按归一化后的 model 合并）
    let mut rollup_acc: BTreeMap<(String, String), MetricsAcc> = BTreeMap::new();
    {
        let mut stmt = cc_conn
            .prepare(
                "SELECT date, model, request_count, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, CAST(total_cost_usd AS REAL), input_token_semantics
                 FROM usage_daily_rollups
                 WHERE app_type = 'codex'",
            )
            .map_err(|error| format!("查询 cc-switch usage_daily_rollups 失败: {error}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, f64>(7).unwrap_or(0.0),
                    row.get::<_, Option<i64>>(8).unwrap_or(None),
                ))
            })
            .map_err(|error| format!("读取 cc-switch usage_daily_rollups 失败: {error}"))?;

        for row in rows {
            let (date, raw_model, reqs, raw_in, raw_out, raw_cr, raw_cc, cost, semantics) =
                row.map_err(|error| format!("解析 cc-switch 日聚合行失败: {error}"))?;
            let model = {
                let normalized = normalize_codex_model(&raw_model);
                if normalized.is_empty() {
                    "unknown".to_string()
                } else {
                    normalized
                }
            };
            let input = raw_in.max(0) as u64;
            let cache_read = raw_cr.max(0) as u64;
            // input_token_semantics == 2 表示 input_tokens 已扣除缓存（即 fresh_input）
            let fresh_input = if semantics == Some(2) || input < cache_read {
                input
            } else {
                input.saturating_sub(cache_read)
            };
            let output = raw_out.max(0) as u64;
            let cache_creation = raw_cc.max(0) as u64;
            rollup_acc.entry((date, model)).or_default().add_counts(
                reqs.max(0) as usize,
                fresh_input,
                output,
                cache_read,
                cache_creation,
                cost.max(0.0),
            );
        }
    }

    let tx = conn
        .transaction()
        .map_err(|error| format!("开启事务失败: {error}"))?;
    tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS current_cc_event_keys (event_key TEXT PRIMARY KEY); DELETE FROM current_cc_event_keys;
        CREATE TEMP TABLE IF NOT EXISTS cc_legacy_keys (target_key TEXT PRIMARY KEY, legacy_key TEXT NOT NULL); DELETE FROM cc_legacy_keys;")
        .map_err(|error| format!("准备 cc-switch 明细索引失败: {error}"))?;
    {
        let mut stmt = tx.prepare("INSERT OR IGNORE INTO current_cc_event_keys VALUES (?1)")
            .map_err(|error| format!("准备 cc-switch 明细键失败: {error}"))?;
        for event in &events_to_insert {
            stmt.execute(params![event.key]).map_err(|error| format!("记录 cc-switch 明细键失败: {error}"))?;
            tx.execute("INSERT OR IGNORE INTO cc_legacy_keys VALUES (?1, ?2)", params![event.key, event.legacy_key])
                .map_err(|error| format!("记录旧明细键失败: {error}"))?;
        }
    }
    {
        let mut groups: HashMap<(String, String), (MetricsAcc, Vec<String>)> = HashMap::new();
        let mut stmt = tx.prepare("SELECT event_key, timestamp, model, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd FROM codex_usage_events WHERE source IN ('cc_switch', 'cc_archive') AND event_key NOT IN (SELECT event_key FROM current_cc_event_keys) AND event_key NOT IN (SELECT event_key FROM cc_archived_event_keys)")
            .map_err(|error| format!("查找已归档明细失败: {error}"))?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?, row.get::<_, u64>(3)?, row.get::<_, u64>(4)?, row.get::<_, u64>(5)?, row.get::<_, u64>(6)?, row.get::<_, f64>(7)?)))
            .map_err(|error| format!("读取已归档明细失败: {error}"))?;
        for row in rows {
            let (key, timestamp, model, fresh, output, cache, creation, cost) = row.map_err(|error| format!("解析已归档明细失败: {error}"))?;
            if let Some(date) = local_date_key(timestamp) {
                if !rollup_acc.contains_key(&(date.clone(), model.clone())) { continue; }
                let group = groups.entry((date, model)).or_default();
                group.0.add_counts(1, fresh, output, cache, creation, cost);
                group.1.push(key);
            }
        }
        for ((date, model), (removed, keys)) in groups {
            let Some(current) = rollup_acc.get(&(date.clone(), model.clone())) else { continue; };
            let previous = tx.query_row("SELECT requests, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd FROM codex_usage_daily_rollups WHERE date = ?1 AND model = ?2 AND source = 'cc_switch_rollup'", params![date, model], |row| {
                let mut acc = MetricsAcc::default();
                acc.add_counts(row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?);
                Ok(acc)
            }).optional().map_err(|error| format!("读取已有日汇总失败: {error}"))?.unwrap_or_default();
            if current.requests.checked_sub(previous.requests) != Some(removed.requests)
                || current.fresh_input.checked_sub(previous.fresh_input) != Some(removed.fresh_input)
                || current.output.checked_sub(previous.output) != Some(removed.output)
                || current.cache_read.checked_sub(previous.cache_read) != Some(removed.cache_read)
                || current.cache_creation.checked_sub(previous.cache_creation) != Some(removed.cache_creation)
                || (current.cost - previous.cost - removed.cost).abs() > 0.000001
            {
                if current.requests > previous.requests {
                    tx.execute("INSERT OR REPLACE INTO usage_sync_meta VALUES ('cc_history_review_required', '1')", [])
                        .map_err(|error| format!("记录历史核对提示失败: {error}"))?;
                }
                continue;
            }
            for key in keys {
                tx.execute("INSERT OR IGNORE INTO cc_archived_event_keys VALUES (?1)", params![key])
                    .map_err(|error| format!("保存已归档明细失败: {error}"))?;
                tx.execute("INSERT OR IGNORE INTO cc_archived_event_keys SELECT event_key FROM cc_event_aliases WHERE target_key = ?1", params![key])
                    .map_err(|error| format!("保存已归档明细映射失败: {error}"))?;
            }
        }
    }
    tx.execute("DELETE FROM cc_event_aliases WHERE target_key NOT IN (SELECT event_key FROM current_cc_event_keys) AND target_key NOT IN (SELECT event_key FROM codex_usage_events)", []).map_err(|error| format!("清理明细映射失败: {error}"))?;
    for (key, target) in &aliases {
        tx.execute("INSERT OR REPLACE INTO cc_event_aliases VALUES (?1, ?2)", params![key, target])
            .map_err(|error| format!("保存明细映射失败: {error}"))?;
    }
    tx.execute_batch("DROP TABLE IF EXISTS temp.previous_cc_metadata;
        CREATE TEMP TABLE previous_cc_metadata AS SELECT event_key, reasoning_tokens, service_tier, reasoning_effort, cwd FROM codex_usage_events WHERE source = 'cc_switch';
        CREATE INDEX previous_cc_metadata_key ON previous_cc_metadata(event_key);")
        .map_err(|error| format!("保存本地补充信息失败: {error}"))?;
    tx.execute("UPDATE codex_usage_events SET source = 'cc_archive' WHERE source = 'cc_switch' AND event_key NOT IN (SELECT event_key FROM current_cc_event_keys)", [])
        .map_err(|error| format!("保留历史用量明细失败: {error}"))?;
    tx.execute("DELETE FROM codex_usage_events WHERE source = 'cc_switch'", [])
        .map_err(|error| format!("清理旧 cc-switch 明细失败: {error}"))?;
    {
        let mut insert_event = tx
            .prepare(
                "INSERT INTO codex_usage_events
                 (event_key, source, session_id, timestamp, model, request_model, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                  input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, cost_usd, duration_ms, first_token_ms, cost_multiplier, status_code)
                 VALUES (?1, 'cc_switch', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
                 ON CONFLICT(event_key) DO UPDATE SET
                   source = 'cc_switch',
                   request_model = COALESCE(excluded.request_model, codex_usage_events.request_model),
                   input_cost_usd = COALESCE(excluded.input_cost_usd, codex_usage_events.input_cost_usd),
                   output_cost_usd = COALESCE(excluded.output_cost_usd, codex_usage_events.output_cost_usd),
                   cache_read_cost_usd = COALESCE(excluded.cache_read_cost_usd, codex_usage_events.cache_read_cost_usd),
                   cache_creation_cost_usd = COALESCE(excluded.cache_creation_cost_usd, codex_usage_events.cache_creation_cost_usd),
                   cost_usd = excluded.cost_usd,
                   duration_ms = COALESCE(excluded.duration_ms, codex_usage_events.duration_ms),
                   first_token_ms = COALESCE(excluded.first_token_ms, codex_usage_events.first_token_ms),
                   cost_multiplier = excluded.cost_multiplier,
                   status_code = COALESCE(excluded.status_code, codex_usage_events.status_code)",
            )
            .map_err(|error| format!("准备写入明细失败: {error}"))?;
        for r in &events_to_insert {
            insert_event
                .execute(params![
                    r.key,
                    r.sid,
                    r.ts,
                    r.model,
                    r.request_model,
                    r.fresh_in as i64,
                    r.out as i64,
                    r.cr as i64,
                    r.cc as i64,
                    r.in_cost,
                    r.out_cost,
                    r.cr_cost,
                    r.cc_cost,
                    r.cost,
                    r.dur,
                    r.ttft,
                    r.mult,
                    r.status_code,
                ])
                .map_err(|error| format!("写入 cc-switch 明细失败: {error}"))?;
        }
    }
    tx.execute_batch(
        "UPDATE codex_usage_events AS target SET
           reasoning_tokens = COALESCE(target.reasoning_tokens, (SELECT old.reasoning_tokens FROM previous_cc_metadata old WHERE old.event_key = target.event_key), (SELECT old.reasoning_tokens FROM previous_cc_metadata old JOIN cc_legacy_keys k ON k.legacy_key = old.event_key WHERE k.target_key = target.event_key), (SELECT old.reasoning_tokens FROM cc_event_aliases a JOIN previous_cc_metadata old ON old.event_key = a.event_key WHERE a.target_key = target.event_key LIMIT 1), (SELECT old.reasoning_tokens FROM cc_event_aliases a JOIN codex_usage_events old ON old.event_key = a.event_key WHERE a.target_key = target.event_key LIMIT 1)),
           service_tier = COALESCE(target.service_tier, (SELECT old.service_tier FROM previous_cc_metadata old WHERE old.event_key = target.event_key), (SELECT old.service_tier FROM previous_cc_metadata old JOIN cc_legacy_keys k ON k.legacy_key = old.event_key WHERE k.target_key = target.event_key), (SELECT old.service_tier FROM cc_event_aliases a JOIN previous_cc_metadata old ON old.event_key = a.event_key WHERE a.target_key = target.event_key LIMIT 1), (SELECT old.service_tier FROM cc_event_aliases a JOIN codex_usage_events old ON old.event_key = a.event_key WHERE a.target_key = target.event_key LIMIT 1)),
           reasoning_effort = COALESCE(target.reasoning_effort, (SELECT old.reasoning_effort FROM previous_cc_metadata old WHERE old.event_key = target.event_key), (SELECT old.reasoning_effort FROM previous_cc_metadata old JOIN cc_legacy_keys k ON k.legacy_key = old.event_key WHERE k.target_key = target.event_key), (SELECT old.reasoning_effort FROM cc_event_aliases a JOIN previous_cc_metadata old ON old.event_key = a.event_key WHERE a.target_key = target.event_key LIMIT 1), (SELECT old.reasoning_effort FROM cc_event_aliases a JOIN codex_usage_events old ON old.event_key = a.event_key WHERE a.target_key = target.event_key LIMIT 1)),
           cwd = COALESCE(target.cwd, (SELECT old.cwd FROM previous_cc_metadata old WHERE old.event_key = target.event_key), (SELECT old.cwd FROM previous_cc_metadata old JOIN cc_legacy_keys k ON k.legacy_key = old.event_key WHERE k.target_key = target.event_key), (SELECT old.cwd FROM cc_event_aliases a JOIN previous_cc_metadata old ON old.event_key = a.event_key WHERE a.target_key = target.event_key LIMIT 1), (SELECT old.cwd FROM cc_event_aliases a JOIN codex_usage_events old ON old.event_key = a.event_key WHERE a.target_key = target.event_key LIMIT 1))
         WHERE target.event_key IN (SELECT target_key FROM cc_legacy_keys) OR target.event_key IN (SELECT target_key FROM cc_event_aliases);
         DELETE FROM codex_usage_events WHERE source IN ('local_jsonl', 'cc_archive') AND event_key IN (SELECT event_key FROM cc_event_aliases);"
    ).map_err(|error| format!("合并本地明细失败: {error}"))?;
    {
        let mut insert_rollup = tx
            .prepare(
                "INSERT INTO codex_usage_daily_rollups
                 (date, model, source, requests, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd)
                 VALUES (?1, ?2, 'cc_switch_rollup', ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(date, model, source) DO UPDATE SET
                   requests = excluded.requests, fresh_input_tokens = excluded.fresh_input_tokens,
                   output_tokens = excluded.output_tokens, cache_read_tokens = excluded.cache_read_tokens,
                   cache_creation_tokens = excluded.cache_creation_tokens, cost_usd = excluded.cost_usd
                 WHERE excluded.requests >= requests AND excluded.fresh_input_tokens >= fresh_input_tokens
                   AND excluded.output_tokens >= output_tokens AND excluded.cache_read_tokens >= cache_read_tokens
                   AND excluded.cache_creation_tokens >= cache_creation_tokens AND excluded.cost_usd >= cost_usd",
            )
            .map_err(|error| format!("准备写入日聚合失败: {error}"))?;
        for ((date, model), acc) in &rollup_acc {
            insert_rollup
                .execute(params![
                    date,
                    model,
                    acc.requests as i64,
                    acc.fresh_input as i64,
                    acc.output as i64,
                    acc.cache_read as i64,
                    acc.cache_creation as i64,
                    acc.cost,
                ])
                .map_err(|error| format!("写入 cc-switch 日聚合失败: {error}"))?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO usage_sync_meta (key, value) VALUES ('cc_switch_db_sig', ?1)",
        params![sig],
    )
    .map_err(|error| format!("更新同步元信息失败: {error}"))?;
    tx.commit()
        .map_err(|error| format!("提交 cc-switch 导入事务失败: {error}"))?;

    Ok(())
}

fn persist_local_events(conn: &mut Connection, events: &[UsageEventInput]) -> Result<(), String> {
    if events.is_empty() {
        return Ok(());
    }
    let tx = conn
        .transaction()
        .map_err(|error| format!("开启本地明细写入事务失败: {error}"))?;
    {
        let aliases: HashMap<String, String> = {
            let mut stmt = tx.prepare("SELECT event_key, target_key FROM cc_event_aliases")
                .map_err(|error| format!("读取明细映射失败: {error}"))?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(|error| format!("查询明细映射失败: {error}"))?;
            rows.collect::<Result<_, _>>().map_err(|error| format!("解析明细映射失败: {error}"))?
        };
        let mut used_proxies: std::collections::HashSet<String> = aliases.values().cloned().collect();
        let mut proxy_candidates: HashMap<(u64, u64, u64), Vec<(String, i64, String, Option<String>, u64)>> = HashMap::new();
        {
            let mut query = tx.prepare("SELECT event_key, timestamp, model, request_model, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens FROM codex_usage_events WHERE event_key LIKE 'cc-request:%' AND status_code >= 200 AND status_code < 300")
                .map_err(|error| format!("读取代理明细失败: {error}"))?;
            let rows = query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?, row.get::<_, u64>(4)?, row.get::<_, u64>(5)?, row.get::<_, u64>(6)?, row.get::<_, u64>(7)?)))
                .map_err(|error| format!("查询代理明细失败: {error}"))?;
            for row in rows {
                let (key, timestamp, model, request_model, fresh, output, cache, creation) = row.map_err(|error| format!("解析代理明细失败: {error}"))?;
                proxy_candidates.entry((fresh, output, cache)).or_default().push((key, timestamp, model, request_model, creation));
            }
        }
        let mut occurrences = HashMap::new();
        let mut stmt = tx
            .prepare(
                "INSERT INTO codex_usage_events
                 (event_key, source, session_id, timestamp, model, request_model, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, reasoning_tokens,
                  input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, cost_usd, duration_ms, cost_multiplier, service_tier, reasoning_effort, cwd)
                 VALUES (?1, 'local_jsonl', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
                 ON CONFLICT(event_key) DO UPDATE SET
                   model = CASE WHEN codex_usage_events.source = 'local_jsonl' THEN excluded.model ELSE codex_usage_events.model END,
                   request_model = COALESCE(codex_usage_events.request_model, excluded.request_model),
                   reasoning_tokens = COALESCE(excluded.reasoning_tokens, codex_usage_events.reasoning_tokens),
                   input_cost_usd = CASE WHEN codex_usage_events.source = 'local_jsonl' THEN excluded.input_cost_usd ELSE codex_usage_events.input_cost_usd END,
                   output_cost_usd = CASE WHEN codex_usage_events.source = 'local_jsonl' THEN excluded.output_cost_usd ELSE codex_usage_events.output_cost_usd END,
                   cache_read_cost_usd = CASE WHEN codex_usage_events.source = 'local_jsonl' THEN excluded.cache_read_cost_usd ELSE codex_usage_events.cache_read_cost_usd END,
                   cache_creation_cost_usd = CASE WHEN codex_usage_events.source = 'local_jsonl' THEN excluded.cache_creation_cost_usd ELSE codex_usage_events.cache_creation_cost_usd END,
                   cost_usd = CASE WHEN codex_usage_events.source = 'local_jsonl' THEN excluded.cost_usd ELSE codex_usage_events.cost_usd END,
                   cost_multiplier = CASE WHEN codex_usage_events.source = 'local_jsonl' THEN excluded.cost_multiplier ELSE codex_usage_events.cost_multiplier END,
                   duration_ms = COALESCE(codex_usage_events.duration_ms, excluded.duration_ms),
                   service_tier = COALESCE(excluded.service_tier, codex_usage_events.service_tier),
                   reasoning_effort = COALESCE(excluded.reasoning_effort, codex_usage_events.reasoning_effort),
                   cwd = COALESCE(excluded.cwd, codex_usage_events.cwd)",
            )
            .map_err(|error| format!("准备本地明细写入失败: {error}"))?;
        for ev in events {
            let key = occurrence_key(make_event_key(
                &ev.session_id,
                ev.timestamp,
                ev.fresh_input_tokens,
                ev.output_tokens,
                ev.cache_read_tokens,
            ), &mut occurrences);
            let matched = aliases.get(&key).cloned().or_else(|| {
                proxy_candidates.get(&(ev.fresh_input_tokens, ev.output_tokens, ev.cache_read_tokens))?
                    .iter().filter(|(proxy_key, ts, model, requested, creation)| {
                        !used_proxies.contains(proxy_key) && (*ts - ev.timestamp).abs() <= 600
                            && (*creation == ev.cache_creation_tokens || ev.cache_creation_tokens == 0)
                            && (model == &ev.model || model == "unknown" || ev.model == "unknown"
                                || requested.as_deref().map(normalize_codex_model).as_deref() == Some(ev.model.as_str()))
                    }).min_by_key(|(_, ts, _, _, _)| (*ts - ev.timestamp).abs()).map(|(key, _, _, _, _)| key.clone())
            });
            if let Some(target) = &matched {
                used_proxies.insert(target.clone());
                tx.execute("INSERT OR REPLACE INTO cc_event_aliases VALUES (?1, ?2)", params![key, target])
                    .map_err(|error| format!("保存本地明细映射失败: {error}"))?;
                tx.execute("DELETE FROM codex_usage_events WHERE event_key = ?1 AND source IN ('local_jsonl', 'cc_archive')", params![key])
                    .map_err(|error| format!("清理重复本地明细失败: {error}"))?;
            }
            let key = matched.as_ref().unwrap_or(&key);
            stmt.execute(params![
                key,
                ev.session_id,
                ev.timestamp,
                ev.model,
                ev.request_model,
                ev.fresh_input_tokens as i64,
                ev.output_tokens as i64,
                ev.cache_read_tokens as i64,
                ev.cache_creation_tokens as i64,
                ev.reasoning_tokens as i64,
                ev.input_cost_usd,
                ev.output_cost_usd,
                ev.cache_read_cost_usd,
                ev.cache_creation_cost_usd,
                ev.cost_usd,
                ev.duration_ms,
                ev.cost_multiplier,
                ev.service_tier,
                ev.reasoning_effort,
                ev.cwd,
            ])
            .map_err(|error| format!("写入本地明细失败: {error}"))?;
        }
    }
    tx.commit()
        .map_err(|error| format!("提交本地明细事务失败: {error}"))?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexUsageEventRow {
    pub(crate) event_key: String,
    pub(crate) source: String,
    pub(crate) session_id: String,
    pub(crate) timestamp: i64,
    pub(crate) model: String,
    pub(crate) fresh_input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cost_usd: f64,
    pub(crate) duration_ms: Option<i64>,
    pub(crate) first_token_ms: Option<i64>,
    pub(crate) cost_multiplier: f64,
    pub(crate) request_model: Option<String>,
    pub(crate) reasoning_tokens: Option<u64>,
    pub(crate) input_cost_usd: Option<f64>,
    pub(crate) output_cost_usd: Option<f64>,
    pub(crate) cache_read_cost_usd: Option<f64>,
    pub(crate) cache_creation_cost_usd: Option<f64>,
    pub(crate) status_code: Option<i64>,
    pub(crate) service_tier: Option<String>,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexUsageEventsPage {
    pub(crate) total: usize,
    pub(crate) items: Vec<CodexUsageEventRow>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexUsageRangeDetail {
    pub(crate) metrics: CodexUsageMetrics,
    pub(crate) models: Vec<CodexModelUsage>,
    pub(crate) hourly: Vec<CodexHourlyUsage>,
}

fn date_range_to_epoch(start_date: &str, end_date: &str) -> Option<(i64, i64)> {
    use chrono::{Local, NaiveDate, TimeZone};
    let s = NaiveDate::parse_from_str(start_date, "%Y-%m-%d").ok()?;
    let e = NaiveDate::parse_from_str(end_date, "%Y-%m-%d").ok()?;
    let (lo, hi) = if s <= e { (s, e) } else { (e, s) };
    let start_dt = lo.and_hms_opt(0, 0, 0)?;
    let end_dt = hi.and_hms_opt(23, 59, 59)?;
    let start_ts = Local.from_local_datetime(&start_dt).earliest()?.timestamp();
    let end_ts = Local.from_local_datetime(&end_dt).latest()?.timestamp();
    Some((start_ts, end_ts))
}

/// 按日期区间查询聚合指标、按模型明细及（单日时）按小时分布。
pub(crate) fn query_usage_range_detail(
    usage_db_path: &Path,
    start_date: &str,
    end_date: &str,
) -> Result<CodexUsageRangeDetail, String> {
    let conn = open_usage_db(usage_db_path)?;
    let (start_ts, end_ts) = date_range_to_epoch(start_date, end_date)
        .ok_or_else(|| format!("无效日期区间: {start_date} ~ {end_date}"))?;
    let (lo_date, hi_date) = if start_date <= end_date {
        (start_date, end_date)
    } else {
        (end_date, start_date)
    };
    let is_single_day = lo_date == hi_date;

    let mut total_acc = MetricsAcc::default();
    let mut models_map: HashMap<String, MetricsAcc> = HashMap::new();
    let mut hourly_acc: Vec<MetricsAcc> = if is_single_day {
        vec![MetricsAcc::default(); 24]
    } else {
        Vec::new()
    };

    {
        let mut stmt = conn
            .prepare(
                "SELECT date, model, requests, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd
                 FROM codex_usage_daily_rollups
                 WHERE date >= ?1 AND date <= ?2",
            )
            .map_err(|error| format!("准备区间日聚合查询失败: {error}"))?;
        let rows = stmt
            .query_map(params![lo_date, hi_date], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, f64>(7)?,
                ))
            })
            .map_err(|error| format!("执行区间日聚合查询失败: {error}"))?;

        for row in rows {
            let (date, model, reqs, fresh_in, out, cr, cc, cost) =
                row.map_err(|error| format!("解析区间日聚合失败: {error}"))?;
            let _ = date;
            let reqs = reqs.max(0) as usize;
            let fresh_in = fresh_in.max(0) as u64;
            let out = out.max(0) as u64;
            let cr = cr.max(0) as u64;
            let cc = cc.max(0) as u64;
            total_acc.add_counts(reqs, fresh_in, out, cr, cc, cost);
            models_map
                .entry(model)
                .or_default()
                .add_counts(reqs, fresh_in, out, cr, cc, cost);
        }
    }

    {
        let mut stmt = conn
            .prepare(
                "SELECT timestamp, model, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd, duration_ms, first_token_ms
                 FROM codex_usage_events
                 WHERE timestamp >= ?1 AND timestamp <= ?2
                   AND event_key NOT IN (SELECT event_key FROM cc_archived_event_keys)",
            )
            .map_err(|error| format!("准备区间查询失败: {error}"))?;
        let rows = stmt
            .query_map(params![start_ts, end_ts], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, f64>(6)?,
                    row.get::<_, Option<i64>>(7).unwrap_or(None),
                    row.get::<_, Option<i64>>(8).unwrap_or(None),
                ))
            })
            .map_err(|error| format!("执行区间查询失败: {error}"))?;

        for row in rows {
            let (ts, model, fresh_in, out, cr, cc, cost, dur, ttft) =
                row.map_err(|error| format!("解析区间行失败: {error}"))?;
            let fresh_in = fresh_in.max(0) as u64;
            let out = out.max(0) as u64;
            let cr = cr.max(0) as u64;
            let cc = cc.max(0) as u64;
            total_acc.add_counts(1, fresh_in, out, cr, cc, cost);
            let m_acc = models_map.entry(model).or_default();
            m_acc.add_counts(1, fresh_in, out, cr, cc, cost);
            m_acc.observe_perf(out, dur, ttft);
            if is_single_day {
                let hour_idx = ((ts - start_ts) / 3600).clamp(0, 23) as usize;
                hourly_acc[hour_idx].add_counts(1, fresh_in, out, cr, cc, cost);
            }
        }
    }

    let mut models: Vec<CodexModelUsage> = models_map
        .iter()
        .map(|(m, acc)| acc.into_model_usage(m))
        .collect();
    models.sort_by(|a, b| {
        b.real_total_tokens
            .cmp(&a.real_total_tokens)
            .then_with(|| a.model.cmp(&b.model))
    });

    let hourly = hourly_acc
        .into_iter()
        .enumerate()
        .map(|(hour, acc)| {
            let m = acc.into_metrics();
            CodexHourlyUsage {
                label: format!("{hour:02}:00"),
                requests: m.requests,
                real_total_tokens: m.real_total_tokens,
                total_cost_usd: m.total_cost_usd,
            }
        })
        .collect();

    Ok(CodexUsageRangeDetail {
        metrics: total_acc.into_metrics(),
        models,
        hourly,
    })
}

/// 分页读取自有库中的请求明细（按时间倒序，支持可选日期区间过滤）。
pub(crate) fn query_usage_events_page(
    usage_db_path: &Path,
    offset: usize,
    limit: usize,
    start_date: Option<&str>,
    end_date: Option<&str>,
) -> Result<CodexUsageEventsPage, String> {
    let conn = open_usage_db(usage_db_path)?;
    let safe_limit = limit.clamp(1, 200) as i64;
    let safe_offset = offset as i64;
    let epoch_range = match (start_date, end_date) {
        (Some(s), Some(e)) => date_range_to_epoch(s, e),
        (Some(s), None) => date_range_to_epoch(s, s),
        _ => None,
    };

    let (total, items) = if let Some((start_ts, end_ts)) = epoch_range {
        let total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM codex_usage_events WHERE timestamp >= ?1 AND timestamp <= ?2",
                params![start_ts, end_ts],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let mut stmt = conn
            .prepare(
                "SELECT event_key, source, session_id, timestamp, model, fresh_input_tokens, output_tokens, cache_read_tokens, cost_usd, duration_ms, first_token_ms, cost_multiplier,
                        request_model, reasoning_tokens, input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, status_code, service_tier, reasoning_effort, cwd
                 FROM codex_usage_events
                 WHERE timestamp >= ?1 AND timestamp <= ?2
                 ORDER BY timestamp DESC
                 LIMIT ?3 OFFSET ?4",
            )
            .map_err(|error| format!("准备分页查询请求日志失败: {error}"))?;
        let rows = stmt
            .query_map(params![start_ts, end_ts, safe_limit, safe_offset], |row| {
                Ok(CodexUsageEventRow {
                    event_key: row.get(0)?,
                    source: row.get(1)?,
                    session_id: row.get(2)?,
                    timestamp: row.get(3)?,
                    model: row.get(4)?,
                    fresh_input_tokens: row.get::<_, i64>(5)?.max(0) as u64,
                    output_tokens: row.get::<_, i64>(6)?.max(0) as u64,
                    cache_read_tokens: row.get::<_, i64>(7)?.max(0) as u64,
                    cost_usd: row.get(8)?,
                    duration_ms: row.get(9)?,
                    first_token_ms: row.get(10)?,
                    cost_multiplier: row.get::<_, Option<f64>>(11).unwrap_or(None).unwrap_or(1.0),
                    request_model: row.get(12)?,
                    reasoning_tokens: row.get::<_, Option<i64>>(13)?.map(|v| v.max(0) as u64),
                    input_cost_usd: row.get(14)?,
                    output_cost_usd: row.get(15)?,
                    cache_read_cost_usd: row.get(16)?,
                    cache_creation_cost_usd: row.get(17)?,
                    status_code: row.get(18)?,
                    service_tier: row.get(19)?,
                    reasoning_effort: row.get(20)?,
                    cwd: row.get(21)?,
                })
            })
            .map_err(|error| format!("查询请求日志失败: {error}"))?;
        let mut list = Vec::new();
        for row in rows {
            list.push(row.map_err(|error| format!("解析请求日志行失败: {error}"))?);
        }
        (total, list)
    } else {
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM codex_usage_events", [], |r| r.get(0))
            .unwrap_or(0);
        let mut stmt = conn
            .prepare(
                "SELECT event_key, source, session_id, timestamp, model, fresh_input_tokens, output_tokens, cache_read_tokens, cost_usd, duration_ms, first_token_ms, cost_multiplier,
                        request_model, reasoning_tokens, input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, status_code, service_tier, reasoning_effort, cwd
                 FROM codex_usage_events
                 ORDER BY timestamp DESC
                 LIMIT ?1 OFFSET ?2",
            )
            .map_err(|error| format!("准备分页查询请求日志失败: {error}"))?;
        let rows = stmt
            .query_map(params![safe_limit, safe_offset], |row| {
                Ok(CodexUsageEventRow {
                    event_key: row.get(0)?,
                    source: row.get(1)?,
                    session_id: row.get(2)?,
                    timestamp: row.get(3)?,
                    model: row.get(4)?,
                    fresh_input_tokens: row.get::<_, i64>(5)?.max(0) as u64,
                    output_tokens: row.get::<_, i64>(6)?.max(0) as u64,
                    cache_read_tokens: row.get::<_, i64>(7)?.max(0) as u64,
                    cost_usd: row.get(8)?,
                    duration_ms: row.get(9)?,
                    first_token_ms: row.get(10)?,
                    cost_multiplier: row.get::<_, Option<f64>>(11).unwrap_or(None).unwrap_or(1.0),
                    request_model: row.get(12)?,
                    reasoning_tokens: row.get::<_, Option<i64>>(13)?.map(|v| v.max(0) as u64),
                    input_cost_usd: row.get(14)?,
                    output_cost_usd: row.get(15)?,
                    cache_read_cost_usd: row.get(16)?,
                    cache_creation_cost_usd: row.get(17)?,
                    status_code: row.get(18)?,
                    service_tier: row.get(19)?,
                    reasoning_effort: row.get(20)?,
                    cwd: row.get(21)?,
                })
            })
            .map_err(|error| format!("查询请求日志失败: {error}"))?;
        let mut list = Vec::new();
        for row in rows {
            list.push(row.map_err(|error| format!("解析请求日志行失败: {error}"))?);
        }
        (total, list)
    };

    Ok(CodexUsageEventsPage {
        total: total.max(0) as usize,
        items,
    })
}

/// 仅从已有的自建 SQLite 库读取汇总（供成本分析概览卡对齐全量历史）。
pub(crate) fn query_persisted_usage_summary(
    usage_db_path: &Path,
    now: i64,
) -> Result<PersistedUsageSummary, String> {
    let conn = open_usage_db(usage_db_path)?;
    aggregate_usage_from_conn(&conn, now)
}

/// 将本地扫描事件写入自建 SQLite 库，并按需只读合并 `~/.cc-switch/cc-switch.db` 的历史 Codex 记录，
/// 返回完整的全量统计快照。
pub(crate) fn sync_and_aggregate_codex_usage(
    usage_db_path: &Path,
    cc_switch_db_path: Option<&Path>,
    local_events: &[UsageEventInput],
    now: i64,
) -> Result<PersistedUsageSummary, String> {
    let mut conn = open_usage_db(usage_db_path)?;
    let mut warning = None;
    if let Some(cc_path) = cc_switch_db_path {
        if cc_path.exists() {
            if let Err(error) = import_cc_switch_db_if_needed(&mut conn, cc_path) {
                log::warn!("导入 cc-switch 用量失败: {error}");
                warning = Some(format!("cc-switch 用量导入失败：{error}"));
            }
        }
    }
    persist_local_events(&mut conn, local_events)?;
    let mut summary = aggregate_usage_from_conn(&conn, now)?;
    let review_required: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM usage_sync_meta WHERE key = 'cc_history_review_required')", [], |row| row.get(0))
        .map_err(|error| format!("读取历史核对状态失败: {error}"))?;
    if review_required {
        let review = "部分历史请求可能与日汇总重复，请核对历史统计";
        warning = Some(match warning { Some(w) => format!("{w}；{review}"), None => review.to_string() });
    }
    summary.cc_switch_sync_warning = warning;
    Ok(summary)
}

fn aggregate_usage_from_conn(
    conn: &Connection,
    now: i64,
) -> Result<PersistedUsageSummary, String> {

    let today_start = local_midnight_epoch(now);
    let last_24h_start = now.saturating_sub(DAY_SECONDS);
    let last_3d_start = now.saturating_sub(3 * DAY_SECONDS);
    let last_7d_start = now.saturating_sub(7 * DAY_SECONDS);
    let last_14d_start = now.saturating_sub(14 * DAY_SECONDS);
    let last_30d_start = now.saturating_sub(30 * DAY_SECONDS);
    let range_starts: [Option<i64>; 6] = [
        Some(today_start),
        Some(last_24h_start),
        Some(last_7d_start),
        Some(last_14d_start),
        Some(last_30d_start),
        None,
    ];

    let mut summary = PersistedUsageSummary::default();
    summary.event_log_count = conn.query_row("SELECT COUNT(*) FROM codex_usage_events", [], |row| row.get(0))
        .map_err(|error| format!("读取用量明细数量失败: {error}"))?;
    let mut range_totals: Vec<MetricsAcc> = vec![MetricsAcc::default(); 6];
    let mut range_models: Vec<HashMap<String, MetricsAcc>> = vec![HashMap::new(); 6];
    let mut daily: BTreeMap<String, MetricsAcc> = BTreeMap::new();
    let mut hourly_today_acc: Vec<MetricsAcc> = vec![MetricsAcc::default(); 24];
    let mut hourly_24h_acc: Vec<MetricsAcc> = vec![MetricsAcc::default(); 24];
    let current_hour_start = now - now.rem_euclid(3600);
    let rolling_start = current_hour_start.saturating_sub(23 * 3600);

    // 先读取已归档的日汇总，并记录已归档日期集合，避免已归档日与本地残留明细重复计入
    {
        let mut stmt = conn
            .prepare(
                "SELECT date, model, requests, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd
                 FROM codex_usage_daily_rollups",
            )
            .map_err(|error| format!("读取本地日聚合失败: {error}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, f64>(7)?,
                ))
            })
            .map_err(|error| format!("遍历本地日聚合失败: {error}"))?;

        for row in rows {
            let (date, model, reqs, fresh_in, out, cr, cc, cost) =
                row.map_err(|error| format!("解析本地日聚合失败: {error}"))?;
            let reqs = reqs.max(0) as usize;
            let fresh_in = fresh_in.max(0) as u64;
            let out = out.max(0) as u64;
            let cr = cr.max(0) as u64;
            let cc = cc.max(0) as u64;

            // 与 cc-switch 一致：仅当该日完整落在滚动时间窗内（day_start_ts >= start）才计入该窗口
            let day_start_ts = date_range_to_epoch(&date, &date).map(|(start, _)| start);
            let total_input = fresh_in.saturating_add(cr);
            let totals = CodexTokenTotals {
                input_tokens: total_input,
                cached_input_tokens: cr,
                output_tokens: out,
                reasoning_output_tokens: 0,
                total_tokens: total_input.saturating_add(out),
            };
            if let Some(start_ts) = day_start_ts {
                if start_ts >= last_24h_start {
                    summary.last_24h.add(&totals);
                }
                if start_ts >= last_3d_start {
                    summary.last_3d.add(&totals);
                }
                if start_ts >= last_7d_start {
                    summary.last_7d.add(&totals);
                }
                if start_ts >= last_30d_start {
                    summary.last_30d.add(&totals);
                }
            }
            for (i, start) in range_starts.iter().enumerate() {
                if let Some(start) = start {
                    match day_start_ts {
                        Some(dts) if dts >= *start => {}
                        _ => continue,
                    }
                }
                range_totals[i].add_counts(reqs, fresh_in, out, cr, cc, cost);
                range_models[i]
                    .entry(model.clone())
                    .or_default()
                    .add_counts(reqs, fresh_in, out, cr, cc, cost);
            }
            daily
                .entry(date)
                .or_default()
                .add_counts(reqs, fresh_in, out, cr, cc, cost);
        }
    }

    {
        let mut stmt = conn
            .prepare(
                "SELECT timestamp, model, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd, duration_ms, first_token_ms
                 FROM codex_usage_events
                 WHERE event_key NOT IN (SELECT event_key FROM cc_archived_event_keys)",
            )
            .map_err(|error| format!("读取本地用量明细失败: {error}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, f64>(6)?,
                    row.get::<_, Option<i64>>(7).unwrap_or(None),
                    row.get::<_, Option<i64>>(8).unwrap_or(None),
                ))
            })
            .map_err(|error| format!("遍历本地用量明细失败: {error}"))?;

        for row in rows {
            let (ts, model, fresh_in, out, cr, cc, cost, dur, ttft) =
                row.map_err(|error| format!("解析本地用量明细失败: {error}"))?;
            let date_opt = local_date_key(ts);
            let fresh_in = fresh_in.max(0) as u64;
            let out = out.max(0) as u64;
            let cr = cr.max(0) as u64;
            let cc = cc.max(0) as u64;
            let total_input = fresh_in.saturating_add(cr);
            let totals = CodexTokenTotals {
                input_tokens: total_input,
                cached_input_tokens: cr,
                output_tokens: out,
                reasoning_output_tokens: 0,
                total_tokens: total_input.saturating_add(out),
            };
            if ts >= last_24h_start {
                summary.last_24h.add(&totals);
            }
            if ts >= last_3d_start {
                summary.last_3d.add(&totals);
            }
            if ts >= last_7d_start {
                summary.last_7d.add(&totals);
            }
            if ts >= last_30d_start {
                summary.last_30d.add(&totals);
            }
            for (i, start) in range_starts.iter().enumerate() {
                if let Some(start) = start {
                    if ts < *start {
                        continue;
                    }
                }
                range_totals[i].add_counts(1, fresh_in, out, cr, cc, cost);
                let m_acc = range_models[i].entry(model.clone()).or_default();
                m_acc.add_counts(1, fresh_in, out, cr, cc, cost);
                m_acc.observe_perf(out, dur, ttft);
            }
            if let Some(date) = date_opt {
                daily
                    .entry(date)
                    .or_default()
                    .add_counts(1, fresh_in, out, cr, cc, cost);
            }
            if ts >= today_start {
                let hour_idx = ((ts - today_start) / 3600).clamp(0, 23) as usize;
                hourly_today_acc[hour_idx].add_counts(1, fresh_in, out, cr, cc, cost);
            }
            if ts >= rolling_start && ts <= now {
                let bucket = ((ts - rolling_start) / 3600).clamp(0, 23) as usize;
                hourly_24h_acc[bucket].add_counts(1, fresh_in, out, cr, cc, cost);
            }
        }
    }

    let mut totals_iter = range_totals.into_iter();
    summary.ranges = CodexUsageRanges {
        today: totals_iter.next().unwrap_or_default().into_metrics(),
        last24h: totals_iter.next().unwrap_or_default().into_metrics(),
        last7d: totals_iter.next().unwrap_or_default().into_metrics(),
        last14d: totals_iter.next().unwrap_or_default().into_metrics(),
        last30d: totals_iter.next().unwrap_or_default().into_metrics(),
        all_time: totals_iter.next().unwrap_or_default().into_metrics(),
    };
    for (key, map) in RANGE_KEYS.iter().zip(range_models.into_iter()) {
        let mut list: Vec<CodexModelUsage> = map
            .iter()
            .map(|(model, acc)| acc.into_model_usage(model))
            .collect();
        list.sort_by(|a, b| {
            b.real_total_tokens
                .cmp(&a.real_total_tokens)
                .then_with(|| a.model.cmp(&b.model))
        });
        summary.models_by_range.insert((*key).to_string(), list);
    }
    summary.daily_trend = daily
        .into_iter()
        .map(|(date, acc)| {
            let m = acc.into_metrics();
            CodexDailyUsage {
                date,
                requests: m.requests,
                real_total_tokens: m.real_total_tokens,
                total_cost_usd: m.total_cost_usd,
            }
        })
        .collect();
    summary.hourly_today = hourly_today_acc
        .into_iter()
        .enumerate()
        .map(|(hour, acc)| {
            let m = acc.into_metrics();
            CodexHourlyUsage {
                label: format!("{hour:02}:00"),
                requests: m.requests,
                real_total_tokens: m.real_total_tokens,
                total_cost_usd: m.total_cost_usd,
            }
        })
        .collect();
    summary.hourly_last24h = hourly_24h_acc
        .into_iter()
        .enumerate()
        .map(|(idx, acc)| {
            use chrono::{Local, TimeZone};
            let bucket_ts = rolling_start + (idx as i64) * 3600;
            let label = Local
                .timestamp_opt(bucket_ts, 0)
                .single()
                .map(|dt| dt.format("%H:00").to_string())
                .unwrap_or_else(|| format!("{idx:02}:00"));
            let m = acc.into_metrics();
            CodexHourlyUsage {
                label,
                requests: m.requests,
                real_total_tokens: m.real_total_tokens,
                total_cost_usd: m.total_cost_usd,
            }
        })
        .collect();

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "codex-usage-db-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn deduplicates_local_and_cc_switch_events_and_merges_rollups() {
        let dir = temp_dir("dedup");
        let usage_db = dir.join("usage.sqlite3");
        let cc_db = dir.join("cc-switch.db");

        // 构造一个模拟的 cc-switch.db
        {
            let cc = Connection::open(&cc_db).expect("open cc-switch mock");
            cc.execute_batch(
                "
                CREATE TABLE proxy_request_logs (
                    request_id TEXT PRIMARY KEY,
                    session_id TEXT,
                    app_type TEXT NOT NULL,
                    model TEXT NOT NULL,
                    request_model TEXT,
                    input_tokens INTEGER NOT NULL,
                    output_tokens INTEGER NOT NULL,
                    cache_read_tokens INTEGER NOT NULL,
                    cache_creation_tokens INTEGER NOT NULL,
                    input_cost_usd TEXT,
                    output_cost_usd TEXT,
                    cache_read_cost_usd TEXT,
                    cache_creation_cost_usd TEXT,
                    total_cost_usd TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    duration_ms INTEGER,
                    latency_ms INTEGER,
                    first_token_ms INTEGER,
                    cost_multiplier TEXT,
                    status_code INTEGER
                );
                CREATE TABLE usage_daily_rollups (
                    date TEXT NOT NULL,
                    app_type TEXT NOT NULL,
                    model TEXT NOT NULL,
                    request_count INTEGER NOT NULL,
                    input_tokens INTEGER NOT NULL,
                    output_tokens INTEGER NOT NULL,
                    cache_read_tokens INTEGER NOT NULL,
                    cache_creation_tokens INTEGER NOT NULL,
                    total_cost_usd TEXT NOT NULL,
                    input_token_semantics INTEGER
                );
                ",
            )
            .expect("create cc schema");

            // 与 local_events 重叠的一条 + 一条已删日志的历史明细
            cc.execute(
                "INSERT INTO proxy_request_logs VALUES
                 ('codex_session:thread-v1:sid-1:1', 'sid-1', 'codex', 'gpt-6-luna', 'gpt-6-luna', 1000, 100, 800, 0, '0.002', '0.005', '0.003', '0', '0.01', 1797200000, 1000, NULL, 200, '1', 200),
                 ('codex_session:thread-v1:sid-old:1', 'sid-old', 'codex', 'gpt-6.2-sol', 'gpt-6.2-sol', 2000, 200, 1500, 0, '0.01', '0.01', '0.005', '0', '0.05', 1797150000, NULL, 2000, 300, '2', 200),
                 ('agy:1', NULL, 'agy', 'claude-sonnet', 'claude-sonnet', 99999, 9999, 0, 0, '1', '1', '0', '0', '9.99', 1797200000, NULL, NULL, NULL, '1', 200)",
                [],
            )
            .expect("insert proxy logs");
            cc.execute("ALTER TABLE proxy_request_logs ADD COLUMN data_source TEXT DEFAULT 'codex_session'", [])
                .expect("add data source");

            // 一条 30 天前的日聚合（input_token_semantics=2 表示 input_tokens 已经是 fresh_input）
            cc.execute(
                "INSERT INTO usage_daily_rollups VALUES
                 ('2026-08-01', 'codex', 'gpt-5', 10, 500, 100, 4000, 0, '0.25', 2)",
                [],
            )
            .expect("insert rollups");
        }

        let local_events = vec![UsageEventInput {
            session_id: "sid-1".to_string(),
            timestamp: 1797200000,
            model: "gpt-6-luna".to_string(),
            request_model: Some("gpt-6-luna".to_string()),
            fresh_input_tokens: 200,
            output_tokens: 100,
            cache_read_tokens: 800,
            cache_creation_tokens: 0,
            reasoning_tokens: 20,
            input_cost_usd: Some(0.002),
            output_cost_usd: Some(0.005),
            cache_read_cost_usd: Some(0.003),
            cache_creation_cost_usd: Some(0.0),
            cost_usd: 0.01,
            duration_ms: Some(1000),
            cost_multiplier: 1.0,
            service_tier: Some("default".to_string()),
            reasoning_effort: Some("high".to_string()),
            cwd: Some("E:\\app".to_string()),
        }];

        let summary = sync_and_aggregate_codex_usage(
            &usage_db,
            Some(&cc_db),
            &local_events,
            1797200100,
        )
        .expect("sync and aggregate");

        // sid-1 应去重只算 1 次，加上 sid-old(1 次) 和 rollup(10 次) = 12 次
        assert_eq!(summary.ranges.all_time.requests, 12);
        // 200+100+800 (sid-1) + 500+200+1500 (sid-old) + 500+100+4000 (rollup) = 7900
        assert_eq!(summary.ranges.all_time.real_total_tokens, 7900);
        // last24h 只含明细 2 次（不含 2026-08-01 的 rollup，也不含 agy）
        assert_eq!(summary.ranges.last24h.requests, 2);
        assert!((summary.ranges.all_time.total_cost_usd - 0.31).abs() < 1e-6);

        let conn = open_usage_db(&usage_db).unwrap();
        let metadata: (Option<i64>, Option<String>, Option<String>) = conn.query_row(
            "SELECT reasoning_tokens, service_tier, cwd FROM codex_usage_events WHERE session_id = 'sid-1'",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(metadata, (Some(20), Some("default".into()), Some("E:\\app".into())));

        let date = local_date_key(1797200000).unwrap();
        conn.execute("INSERT INTO codex_usage_daily_rollups VALUES (?1, 'other-model', 'test', 3, 10, 2, 0, 0, 0.0)", params![date]).unwrap();
        conn.execute("INSERT INTO codex_usage_daily_rollups VALUES (?1, 'gpt-6-luna', 'test', 2, 10, 2, 0, 0, 0.0)", params![date]).unwrap();
        let summary = aggregate_usage_from_conn(&conn, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 17);
        assert_eq!(query_usage_range_detail(&usage_db, &date, &date).unwrap().metrics.requests, 6);
        conn.execute("DELETE FROM codex_usage_daily_rollups WHERE source = 'test'", []).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &[], 1797200100).unwrap();
        let conn = open_usage_db(&usage_db).unwrap();
        let cwd: Option<String> = conn.query_row("SELECT cwd FROM codex_usage_events WHERE session_id = 'sid-1'", [], |row| row.get(0)).unwrap();
        assert_eq!(cwd.as_deref(), Some("E:\\app"));
        drop(conn);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute_batch("INSERT INTO proxy_request_logs SELECT 'codex_session:thread-v1:sid-1:2', session_id, app_type, model, request_model, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd, created_at, duration_ms, latency_ms, first_token_ms, cost_multiplier, status_code, data_source FROM proxy_request_logs WHERE request_id = 'codex_session:thread-v1:sid-1:1';
            INSERT INTO proxy_request_logs SELECT 'proxy-request-1', session_id, app_type, model, request_model, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd, created_at + 3, duration_ms, latency_ms, first_token_ms, cost_multiplier, status_code, 'proxy' FROM proxy_request_logs WHERE request_id = 'codex_session:thread-v1:sid-1:1';").unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        let repeated = vec![local_events[0].clone(), local_events[0].clone()];
        let summary = sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &[], 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 13);
        let conn = open_usage_db(&usage_db).unwrap();
        let metadata: (Option<i64>, Option<String>) = conn.query_row("SELECT reasoning_tokens, cwd FROM codex_usage_events WHERE event_key = 'cc-request:proxy-request-1'", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(metadata, (Some(20), Some("E:\\app".into())));
        drop(conn);
        let summary = sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &repeated, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 13);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("DELETE FROM proxy_request_logs WHERE request_id IN ('codex_session:thread-v1:sid-1:1', 'codex_session:thread-v1:sid-1:2', 'proxy-request-1')", []).unwrap();
        cc.execute("INSERT INTO usage_daily_rollups VALUES (?1, 'codex', 'gpt-6-luna', 2, 400, 200, 1600, 0, '0.02', 2)", params![date]).unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        let mut independent = local_events[0].clone();
        independent.session_id = "independent".into();
        independent.model = "other-model".into();
        let mut events = repeated;
        events.push(independent);
        let summary = sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &events, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 14);

        assert_eq!(query_usage_range_detail(&usage_db, &date, &date).unwrap().metrics.requests, 3);
        let conn = open_usage_db(&usage_db).unwrap();
        let archived: i64 = conn.query_row("SELECT COUNT(*) FROM codex_usage_events WHERE source = 'cc_archive'", [], |row| row.get(0)).unwrap();
        assert!(archived > 0);
        drop(conn);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("INSERT INTO proxy_request_logs SELECT 'proxy-only', session_id, app_type, 'other-model', 'other-model', 1000, 100, 800, 0, input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd, 1797200003, duration_ms, latency_ms, first_token_ms, cost_multiplier, status_code, 'proxy' FROM proxy_request_logs WHERE request_id = 'codex_session:thread-v1:sid-old:1'", []).unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        let summary = sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &events, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 14);
        let conn = open_usage_db(&usage_db).unwrap();
        let cwd: Option<String> = conn.query_row("SELECT cwd FROM codex_usage_events WHERE event_key = 'cc-request:proxy-only'", [], |row| row.get(0)).unwrap();
        assert_eq!(cwd.as_deref(), Some("E:\\app"));
        drop(conn);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("DELETE FROM proxy_request_logs WHERE request_id = 'codex_session:thread-v1:sid-old:1'", []).unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        assert_eq!(sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &events, 1797200100).unwrap().ranges.all_time.requests, 14);
        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("INSERT INTO usage_daily_rollups VALUES (?1, 'codex', 'gpt-6.2-sol', 1, 500, 200, 1500, 0, '0.05', 2)", params![local_date_key(1797150000).unwrap()]).unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        assert_eq!(sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &events, 1797200100).unwrap().ranges.all_time.requests, 14);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("DELETE FROM usage_daily_rollups", []).unwrap();
        assert_eq!(cc.execute("INSERT INTO proxy_request_logs SELECT 'proxy-request-1', session_id, app_type, 'gpt-6-luna', 'gpt-6-luna', input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd, 1797200003, duration_ms, latency_ms, first_token_ms, cost_multiplier, status_code, 'proxy' FROM proxy_request_logs WHERE request_id = 'proxy-only'", []).unwrap(), 1);
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        let summary = sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &events, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 14);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("INSERT INTO usage_daily_rollups VALUES (?1, 'codex', 'other-model', 5, 50, 10, 0, 0, '0.03', 2)", params![date]).unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta WHERE key = 'cc_switch_db_sig'", []).unwrap();
        drop(conn);
        assert_eq!(sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &events, 1797200100).unwrap().ranges.all_time.requests, 19);
        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("DELETE FROM proxy_request_logs WHERE request_id = 'proxy-only'", []).unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta WHERE key = 'cc_switch_db_sig'", []).unwrap();
        drop(conn);
        let summary = sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &events, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 19);
        let conn = open_usage_db(&usage_db).unwrap();
        let marked: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM cc_archived_event_keys WHERE event_key = 'cc-request:proxy-only')", [], |row| row.get(0)).unwrap();
        assert!(!marked);
        drop(conn);
        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("UPDATE usage_daily_rollups SET request_count = 1, input_tokens = 10, output_tokens = 2, total_cost_usd = '0.01' WHERE model = 'other-model'", []).unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta WHERE key = 'cc_switch_db_sig'", []).unwrap();
        drop(conn);
        assert_eq!(sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &events, 1797200100).unwrap().ranges.all_time.requests, 19);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("UPDATE usage_daily_rollups SET request_count = 7, input_tokens = 70, output_tokens = 14, total_cost_usd = '0.04' WHERE model = 'other-model'", []).unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta WHERE key = 'cc_switch_db_sig'", []).unwrap();
        drop(conn);
        let summary = sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &events, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 21);
        assert!(summary.cc_switch_sync_warning.as_deref().unwrap().contains("核对"));

        let invalid_cc = dir.join("invalid.db");
        drop(Connection::open(&invalid_cc).unwrap());
        let summary = sync_and_aggregate_codex_usage(&usage_db, Some(&invalid_cc), &events, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 21);
        assert!(summary.cc_switch_sync_warning.as_deref().unwrap().contains("导入失败"));

        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("INSERT OR REPLACE INTO usage_sync_meta VALUES ('cc_switch_db_sig', 'v10:legacy')", []).unwrap();
        conn.execute("INSERT OR IGNORE INTO cc_archived_event_keys VALUES ('cc-request:proxy-only')", []).unwrap();
        drop(conn);
        let summary = sync_and_aggregate_codex_usage(&usage_db, None, &events, 1797200100).unwrap();
        assert!(summary.ranges.all_time.requests >= 21);
        assert!(summary.cc_switch_sync_warning.as_deref().unwrap().contains("核对"));
        let summary = sync_and_aggregate_codex_usage(&usage_db, Some(&cc_db), &events, 1797200100).unwrap();
        assert!(summary.ranges.all_time.requests >= 21);
        assert!(summary.cc_switch_sync_warning.as_deref().unwrap().contains("核对"));

        let _ = fs::remove_dir_all(dir);
    }
}
