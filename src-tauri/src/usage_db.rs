use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rusqlite::{params, Connection, OpenFlags};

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
    pub(crate) fresh_input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_creation_tokens: u64,
    pub(crate) cost_usd: f64,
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
}

#[derive(Debug, Clone, Default)]
struct MetricsAcc {
    requests: usize,
    fresh_input: u64,
    output: u64,
    cache_read: u64,
    cache_creation: u64,
    cost: f64,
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
    let conn = Connection::open(path)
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
            cost_usd REAL NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_codex_usage_events_ts ON codex_usage_events(timestamp);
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
    Some(format!("{}:{}", meta.len(), mtime))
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
    let mut events_to_insert: Vec<(String, String, i64, String, u64, u64, u64, u64, f64)> =
        Vec::new();
    {
        let mut stmt = cc_conn
            .prepare(
                "SELECT request_id, model, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, CAST(total_cost_usd AS REAL), created_at
                 FROM proxy_request_logs
                 WHERE app_type = 'codex'",
            )
            .map_err(|error| format!("查询 cc-switch proxy_request_logs 失败: {error}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, f64>(6).unwrap_or(0.0),
                    row.get::<_, i64>(7)?,
                ))
            })
            .map_err(|error| format!("读取 cc-switch proxy_request_logs 失败: {error}"))?;

        for row in rows {
            let (req_id, raw_model, raw_in, raw_out, raw_cr, raw_cc, cost, ts) =
                row.map_err(|error| format!("解析 cc-switch 明细行失败: {error}"))?;
            let sid = extract_session_id_from_request_id(&req_id).to_string();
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
            let key = make_event_key(&sid, ts, fresh_input, output, cache_read);
            events_to_insert.push((
                key,
                sid,
                ts,
                model,
                fresh_input,
                output,
                cache_read,
                cache_creation,
                cost.max(0.0),
            ));
        }
    }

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
    {
        let mut insert_event = tx
            .prepare(
                "INSERT OR IGNORE INTO codex_usage_events
                 (event_key, source, session_id, timestamp, model, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd)
                 VALUES (?1, 'cc_switch', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .map_err(|error| format!("准备写入明细失败: {error}"))?;
        for (key, sid, ts, model, fresh_in, out, cr, cc, cost) in &events_to_insert {
            insert_event
                .execute(params![
                    key,
                    sid,
                    ts,
                    model,
                    *fresh_in as i64,
                    *out as i64,
                    *cr as i64,
                    *cc as i64,
                    cost,
                ])
                .map_err(|error| format!("写入 cc-switch 明细失败: {error}"))?;
        }
    }
    tx.execute(
        "DELETE FROM codex_usage_daily_rollups WHERE source = 'cc_switch_rollup'",
        [],
    )
    .map_err(|error| format!("清理旧日聚合失败: {error}"))?;
    {
        let mut insert_rollup = tx
            .prepare(
                "INSERT INTO codex_usage_daily_rollups
                 (date, model, source, requests, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd)
                 VALUES (?1, ?2, 'cc_switch_rollup', ?3, ?4, ?5, ?6, ?7, ?8)",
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
        let mut stmt = tx
            .prepare(
                "INSERT INTO codex_usage_events
                 (event_key, source, session_id, timestamp, model, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd)
                 VALUES (?1, 'local_jsonl', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(event_key) DO UPDATE SET
                   model = excluded.model,
                   cost_usd = excluded.cost_usd
                 WHERE codex_usage_events.source = 'local_jsonl'",
            )
            .map_err(|error| format!("准备本地明细写入失败: {error}"))?;
        for ev in events {
            let key = make_event_key(
                &ev.session_id,
                ev.timestamp,
                ev.fresh_input_tokens,
                ev.output_tokens,
                ev.cache_read_tokens,
            );
            stmt.execute(params![
                key,
                ev.session_id,
                ev.timestamp,
                ev.model,
                ev.fresh_input_tokens as i64,
                ev.output_tokens as i64,
                ev.cache_read_tokens as i64,
                ev.cache_creation_tokens as i64,
                ev.cost_usd,
            ])
            .map_err(|error| format!("写入本地明细失败: {error}"))?;
        }
    }
    tx.commit()
        .map_err(|error| format!("提交本地明细事务失败: {error}"))?;
    Ok(())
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
    persist_local_events(&mut conn, local_events)?;
    if let Some(cc_path) = cc_switch_db_path {
        if cc_path.exists() {
            // 即使 cc-switch.db 读取失败，也不阻塞本地统计
            let _ = import_cc_switch_db_if_needed(&mut conn, cc_path);
        }
    }

    aggregate_usage_from_conn(&conn, now)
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
    let mut range_totals: Vec<MetricsAcc> = vec![MetricsAcc::default(); 6];
    let mut range_models: Vec<HashMap<String, MetricsAcc>> = vec![HashMap::new(); 6];
    let mut daily: BTreeMap<String, MetricsAcc> = BTreeMap::new();
    let mut hourly_today_acc: Vec<MetricsAcc> = vec![MetricsAcc::default(); 24];
    let mut hourly_24h_acc: Vec<MetricsAcc> = vec![MetricsAcc::default(); 24];
    let current_hour_start = now - now.rem_euclid(3600);
    let rolling_start = current_hour_start.saturating_sub(23 * 3600);
    let mut event_dates: HashSet<String> = HashSet::new();

    {
        let mut stmt = conn
            .prepare(
                "SELECT timestamp, model, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd
                 FROM codex_usage_events",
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
                ))
            })
            .map_err(|error| format!("遍历本地用量明细失败: {error}"))?;

        for row in rows {
            let (ts, model, fresh_in, out, cr, cc, cost) =
                row.map_err(|error| format!("解析本地用量明细失败: {error}"))?;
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
                range_models[i]
                    .entry(model.clone())
                    .or_default()
                    .add_counts(1, fresh_in, out, cr, cc, cost);
            }
            if let Some(date) = local_date_key(ts) {
                event_dates.insert(date.clone());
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

    // 补上未被明细覆盖的历史日聚合（如 30 天之前的 cc-switch usage_daily_rollups）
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
            if event_dates.contains(&date) {
                continue;
            }
            let reqs = reqs.max(0) as usize;
            let fresh_in = fresh_in.max(0) as u64;
            let out = out.max(0) as u64;
            let cr = cr.max(0) as u64;
            let cc = cc.max(0) as u64;
            // 历史日聚合并入全量窗口（index = 5: "all"）和每日趋势
            range_totals[5].add_counts(reqs, fresh_in, out, cr, cc, cost);
            range_models[5]
                .entry(model)
                .or_default()
                .add_counts(reqs, fresh_in, out, cr, cc, cost);
            daily
                .entry(date)
                .or_default()
                .add_counts(reqs, fresh_in, out, cr, cc, cost);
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
                    app_type TEXT NOT NULL,
                    model TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL,
                    output_tokens INTEGER NOT NULL,
                    cache_read_tokens INTEGER NOT NULL,
                    cache_creation_tokens INTEGER NOT NULL,
                    total_cost_usd TEXT NOT NULL,
                    created_at INTEGER NOT NULL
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
                 ('codex_session:thread-v1:sid-1:1', 'codex', 'gpt-6-luna', 1000, 100, 800, 0, '0.01', 1797200000),
                 ('codex_session:thread-v1:sid-old:1', 'codex', 'gpt-6.2-sol', 2000, 200, 1500, 0, '0.05', 1797150000),
                 ('agy:1', 'agy', 'claude-sonnet', 99999, 9999, 0, 0, '9.99', 1797200000)",
                [],
            )
            .expect("insert proxy logs");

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
            fresh_input_tokens: 200,
            output_tokens: 100,
            cache_read_tokens: 800,
            cache_creation_tokens: 0,
            cost_usd: 0.01,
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

        let _ = fs::remove_dir_all(dir);
    }
}
