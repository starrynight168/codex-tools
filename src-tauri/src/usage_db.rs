use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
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
pub(crate) struct MetricsAcc {
    pub(crate) requests: usize,
    pub(crate) fresh_input: u64,
    pub(crate) output: u64,
    pub(crate) cache_read: u64,
    pub(crate) cache_creation: u64,
    pub(crate) cost: f64,
    speed_output: u64,
    speed_duration_ms: i64,
    ttft_sum_ms: i64,
    ttft_count: usize,
}

impl MetricsAcc {
    pub(crate) fn add_counts(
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

pub(crate) fn make_event_key(
    session_id: &str,
    timestamp: i64,
    fresh_input: u64,
    output: u64,
    cache_read: u64,
) -> String {
    let total_input = fresh_input.saturating_add(cache_read);
    format!("{session_id}:{timestamp}:{total_input}:{output}:{cache_read}")
}

pub(crate) fn occurrence_key(base: String, counts: &mut HashMap<String, usize>) -> String {
    let count = counts.entry(base.clone()).or_default();
    let key = if *count == 0 { base } else { format!("{base}:dup:{count}") };
    *count += 1;
    key
}

pub(crate) fn open_usage_db(path: &Path) -> Result<Connection, String> {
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

pub(crate) fn read_cc_history_review_warning(conn: &Connection) -> Result<Option<String>, String> {
    let review_required: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM usage_sync_meta WHERE key = 'cc_history_review_required')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| format!("读取历史核对状态失败: {error}"))?;
    Ok(if review_required {
        Some("部分历史请求可能与日汇总重复，请核对历史统计".to_string())
    } else {
        None
    })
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

/// 将本地扫描事件写入自建 SQLite 库，并返回完整的全量统计快照（含历史已导入记录）。
pub(crate) fn sync_and_aggregate_codex_usage(
    usage_db_path: &Path,
    local_events: &[UsageEventInput],
    now: i64,
) -> Result<PersistedUsageSummary, String> {
    let mut conn = open_usage_db(usage_db_path)?;
    persist_local_events(&mut conn, local_events)?;
    let mut summary = aggregate_usage_from_conn(&conn, now)?;
    summary.cc_switch_sync_warning = read_cc_history_review_warning(&conn)?;
    Ok(summary)
}

pub(crate) fn aggregate_usage_from_conn(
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
    fn persists_local_events_and_aggregates_without_cc_switch() {
        let dir = temp_dir("local-only");
        let usage_db = dir.join("usage.sqlite3");

        let local_events = vec![UsageEventInput {
            session_id: "sid-local-1".to_string(),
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

        let summary = sync_and_aggregate_codex_usage(&usage_db, &local_events, 1797200100)
            .expect("sync local events");
        assert_eq!(summary.ranges.all_time.requests, 1);
        assert_eq!(summary.ranges.all_time.real_total_tokens, 1100);
        assert!(summary.cc_switch_sync_warning.is_none());

        let date = local_date_key(1797200000).unwrap();
        let detail = query_usage_range_detail(&usage_db, &date, &date).unwrap();
        assert_eq!(detail.metrics.requests, 1);

        let page = query_usage_events_page(&usage_db, 0, 20, None, None).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].session_id, "sid-local-1");

        let _ = fs::remove_dir_all(dir);
    }
}
