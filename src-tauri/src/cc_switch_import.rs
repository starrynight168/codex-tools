use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

use crate::token_usage::{local_date_key, normalize_codex_model};
use crate::usage_db::{
    make_event_key, occurrence_key, open_usage_db, read_cc_history_review_warning, MetricsAcc,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CcSwitchImportResult {
    pub(crate) imported_events: usize,
    pub(crate) imported_rollups: usize,
    pub(crate) already_up_to_date: bool,
    pub(crate) warning: Option<String>,
}

pub(crate) fn default_cc_switch_db_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".cc-switch").join("cc-switch.db"))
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

fn import_cc_switch_db_if_needed(
    conn: &mut Connection,
    cc_db_path: &Path,
) -> Result<CcSwitchImportResult, String> {
    let Some(sig) = file_signature(cc_db_path) else {
        return Err(format!("未找到 cc-switch 数据库: {}", cc_db_path.display()));
    };
    let prev_sig: Option<String> = conn
        .query_row(
            "SELECT value FROM usage_sync_meta WHERE key = 'cc_switch_db_sig'",
            [],
            |row| row.get(0),
        )
        .ok();
    if prev_sig.as_deref() == Some(sig.as_str()) {
        return Ok(CcSwitchImportResult {
            imported_events: 0,
            imported_rollups: 0,
            already_up_to_date: true,
            warning: read_cc_history_review_warning(conn)?,
        });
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
            let legacy_key = if data_source == "codex_session" {
                key.clone()
            } else {
                base
            };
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
            proxies
                .entry((row.fresh_in, row.out, row.cr))
                .or_default()
                .push(i);
        }
    }
    let mut used_proxies = std::collections::HashSet::new();
    let mut aliases = Vec::new();
    let mut suppressed = std::collections::HashSet::new();
    for (i, row) in events_to_insert.iter().enumerate() {
        if row.data_source != "codex_session" {
            continue;
        }
        let matched = proxies
            .get(&(row.fresh_in, row.out, row.cr))
            .into_iter()
            .flatten()
            .filter(|&&j| !used_proxies.contains(&j))
            .filter(|&&j| {
                let proxy = &events_to_insert[j];
                (proxy.ts - row.ts).abs() <= 600
                    && (proxy.cc == row.cc || row.cc == 0)
                    && (proxy.model == row.model
                        || proxy.model == "unknown"
                        || row.model == "unknown"
                        || proxy
                            .request_model
                            .as_deref()
                            .map(normalize_codex_model)
                            .as_deref()
                            == Some(row.model.as_str()))
            })
            .min_by_key(|&&j| (events_to_insert[j].ts - row.ts).abs())
            .copied();
        if let Some(j) = matched {
            used_proxies.insert(j);
            suppressed.insert(i);
            aliases.push((row.key.clone(), events_to_insert[j].key.clone()));
        }
    }
    events_to_insert = events_to_insert
        .into_iter()
        .enumerate()
        .filter_map(|(i, row)| (!suppressed.contains(&i)).then_some(row))
        .collect();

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
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS current_cc_event_keys (event_key TEXT PRIMARY KEY); DELETE FROM current_cc_event_keys;
        CREATE TEMP TABLE IF NOT EXISTS cc_legacy_keys (target_key TEXT PRIMARY KEY, legacy_key TEXT NOT NULL); DELETE FROM cc_legacy_keys;",
    )
    .map_err(|error| format!("准备 cc-switch 明细索引失败: {error}"))?;
    {
        let mut stmt = tx
            .prepare("INSERT OR IGNORE INTO current_cc_event_keys VALUES (?1)")
            .map_err(|error| format!("准备 cc-switch 明细键失败: {error}"))?;
        for event in &events_to_insert {
            stmt.execute(params![event.key])
                .map_err(|error| format!("记录 cc-switch 明细键失败: {error}"))?;
            tx.execute(
                "INSERT OR IGNORE INTO cc_legacy_keys VALUES (?1, ?2)",
                params![event.key, event.legacy_key],
            )
            .map_err(|error| format!("记录旧明细键失败: {error}"))?;
        }
    }
    {
        let mut groups: HashMap<(String, String), (MetricsAcc, Vec<String>)> = HashMap::new();
        let mut stmt = tx
            .prepare(
                "SELECT event_key, timestamp, model, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd
                 FROM codex_usage_events
                 WHERE source IN ('cc_switch', 'cc_archive')
                   AND event_key NOT IN (SELECT event_key FROM current_cc_event_keys)
                   AND event_key NOT IN (SELECT event_key FROM cc_archived_event_keys)",
            )
            .map_err(|error| format!("查找已归档明细失败: {error}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, u64>(3)?,
                    row.get::<_, u64>(4)?,
                    row.get::<_, u64>(5)?,
                    row.get::<_, u64>(6)?,
                    row.get::<_, f64>(7)?,
                ))
            })
            .map_err(|error| format!("读取已归档明细失败: {error}"))?;
        for row in rows {
            let (key, timestamp, model, fresh, output, cache, creation, cost) =
                row.map_err(|error| format!("解析已归档明细失败: {error}"))?;
            if let Some(date) = local_date_key(timestamp) {
                if !rollup_acc.contains_key(&(date.clone(), model.clone())) {
                    continue;
                }
                let group = groups.entry((date, model)).or_default();
                group.0.add_counts(1, fresh, output, cache, creation, cost);
                group.1.push(key);
            }
        }
        for ((date, model), (removed, keys)) in groups {
            let Some(current) = rollup_acc.get(&(date.clone(), model.clone())) else {
                continue;
            };
            let previous = tx
                .query_row(
                    "SELECT requests, fresh_input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd
                     FROM codex_usage_daily_rollups
                     WHERE date = ?1 AND model = ?2 AND source = 'cc_switch_rollup'",
                    params![date, model],
                    |row| {
                        let mut acc = MetricsAcc::default();
                        acc.add_counts(
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        );
                        Ok(acc)
                    },
                )
                .optional()
                .map_err(|error| format!("读取已有日汇总失败: {error}"))?
                .unwrap_or_default();
            if current.requests.checked_sub(previous.requests) != Some(removed.requests)
                || current.fresh_input.checked_sub(previous.fresh_input) != Some(removed.fresh_input)
                || current.output.checked_sub(previous.output) != Some(removed.output)
                || current.cache_read.checked_sub(previous.cache_read) != Some(removed.cache_read)
                || current.cache_creation.checked_sub(previous.cache_creation)
                    != Some(removed.cache_creation)
                || (current.cost - previous.cost - removed.cost).abs() > 0.000001
            {
                if current.requests > previous.requests {
                    tx.execute(
                        "INSERT OR REPLACE INTO usage_sync_meta VALUES ('cc_history_review_required', '1')",
                        [],
                    )
                    .map_err(|error| format!("记录历史核对提示失败: {error}"))?;
                }
                continue;
            }
            for key in keys {
                tx.execute(
                    "INSERT OR IGNORE INTO cc_archived_event_keys VALUES (?1)",
                    params![key],
                )
                .map_err(|error| format!("保存已归档明细失败: {error}"))?;
                tx.execute(
                    "INSERT OR IGNORE INTO cc_archived_event_keys SELECT event_key FROM cc_event_aliases WHERE target_key = ?1",
                    params![key],
                )
                .map_err(|error| format!("保存已归档明细映射失败: {error}"))?;
            }
        }
    }
    tx.execute(
        "DELETE FROM cc_event_aliases WHERE target_key NOT IN (SELECT event_key FROM current_cc_event_keys) AND target_key NOT IN (SELECT event_key FROM codex_usage_events)",
        [],
    )
    .map_err(|error| format!("清理明细映射失败: {error}"))?;
    for (key, target) in &aliases {
        tx.execute(
            "INSERT OR REPLACE INTO cc_event_aliases VALUES (?1, ?2)",
            params![key, target],
        )
        .map_err(|error| format!("保存明细映射失败: {error}"))?;
    }
    tx.execute_batch(
        "DROP TABLE IF EXISTS temp.previous_cc_metadata;
        CREATE TEMP TABLE previous_cc_metadata AS SELECT event_key, reasoning_tokens, service_tier, reasoning_effort, cwd FROM codex_usage_events WHERE source = 'cc_switch';
        CREATE INDEX previous_cc_metadata_key ON previous_cc_metadata(event_key);",
    )
    .map_err(|error| format!("保存本地补充信息失败: {error}"))?;
    tx.execute(
        "UPDATE codex_usage_events SET source = 'cc_archive' WHERE source = 'cc_switch' AND event_key NOT IN (SELECT event_key FROM current_cc_event_keys)",
        [],
    )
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
         DELETE FROM codex_usage_events WHERE source IN ('local_jsonl', 'cc_archive') AND event_key IN (SELECT event_key FROM cc_event_aliases);",
    )
    .map_err(|error| format!("合并本地明细失败: {error}"))?;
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

    Ok(CcSwitchImportResult {
        imported_events: events_to_insert.len(),
        imported_rollups: rollup_acc.len(),
        already_up_to_date: false,
        warning: read_cc_history_review_warning(conn)?,
    })
}

/// 手动从 `~/.cc-switch/cc-switch.db` 只读导入历史 Codex 用量并去重合并到自建 SQLite 库。
pub(crate) fn import_cc_switch_usage(
    usage_db_path: &Path,
    cc_switch_db_path: &Path,
) -> Result<CcSwitchImportResult, String> {
    let mut conn = open_usage_db(usage_db_path)?;
    import_cc_switch_db_if_needed(&mut conn, cc_switch_db_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage_db::{
        aggregate_usage_from_conn, query_usage_range_detail, sync_and_aggregate_codex_usage,
        UsageEventInput,
    };

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "codex-cc-import-test-{name}-{}",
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
                 ('codex_session:thread-v1:sid-old:1', 'sid-old', 'codex', 'gpt-6.2-sol', 'gpt-6.2-sol', 2000, 200, 1500, 0, '0.01', '0.01', '0.01', '0', '0.05', 1797150000, 2000, NULL, 300, '2', 200),
                 ('agy-1', 'agy', 'antigravity', 'claude-4', NULL, 9999, 999, 0, 0, NULL, NULL, NULL, NULL, '9.99', 1797200000, 500, NULL, 100, '1', 200)",
                [],
            )
            .expect("insert cc logs");
            cc.execute(
                "ALTER TABLE proxy_request_logs ADD COLUMN data_source TEXT DEFAULT 'codex_session'",
                [],
            )
            .expect("add data source");

            // 历史日聚合（30 天前归档）
            cc.execute(
                "INSERT INTO usage_daily_rollups VALUES
                 ('2026-08-01', 'codex', 'gpt-6-luna', 10, 500, 100, 4000, 0, '0.25', 2),
                 ('2026-08-01', 'claude', 'claude-4', 5, 1000, 200, 0, 0, '1.00', 2)",
                [],
            )
            .expect("insert cc rollups");
        }

        // 先构造与 cc-switch 重叠的本地事件（注意：本地 1x 成本 $0.01，但也有 reasoning/cwd 等补充字段）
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

        let import_result = import_cc_switch_usage(&usage_db, &cc_db).expect("import cc-switch");
        assert!(!import_result.already_up_to_date);
        assert_eq!(import_result.imported_events, 2);
        assert_eq!(import_result.imported_rollups, 1);
        assert!(import_cc_switch_usage(&usage_db, &cc_db)
            .unwrap()
            .already_up_to_date);

        let summary =
            sync_and_aggregate_codex_usage(&usage_db, &local_events, 1797200100)
                .expect("sync and aggregate");

        // sid-1 应去重只算 1 次，加上 sid-old(1 次) 和 rollup(10 次) = 12 次
        assert_eq!(summary.ranges.all_time.requests, 12);
        // 200+100+800 (sid-1) + 500+200+1500 (sid-old) + 500+100+4000 (rollup) = 7900
        assert_eq!(summary.ranges.all_time.real_total_tokens, 7900);
        // last24h 只含明细 2 次（不含 2026-08-01 的 rollup，也不含 agy）
        assert_eq!(summary.ranges.last24h.requests, 2);
        assert!((summary.ranges.all_time.total_cost_usd - 0.31).abs() < 1e-6);

        let conn = open_usage_db(&usage_db).unwrap();
        let metadata: (Option<i64>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT reasoning_tokens, service_tier, cwd FROM codex_usage_events WHERE session_id = 'sid-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            metadata,
            (Some(20), Some("default".into()), Some("E:\\app".into()))
        );

        let date = local_date_key(1797200000).unwrap();
        conn.execute(
            "INSERT INTO codex_usage_daily_rollups VALUES (?1, 'other-model', 'test', 3, 10, 2, 0, 0, 0.0)",
            params![date],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO codex_usage_daily_rollups VALUES (?1, 'gpt-6-luna', 'test', 2, 10, 2, 0, 0, 0.0)",
            params![date],
        )
        .unwrap();
        let summary = aggregate_usage_from_conn(&conn, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 17);
        assert_eq!(
            query_usage_range_detail(&usage_db, &date, &date)
                .unwrap()
                .metrics
                .requests,
            6
        );
        conn.execute(
            "DELETE FROM codex_usage_daily_rollups WHERE source = 'test'",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        sync_and_aggregate_codex_usage(&usage_db, &[], 1797200100).unwrap();
        let conn = open_usage_db(&usage_db).unwrap();
        let cwd: Option<String> = conn
            .query_row(
                "SELECT cwd FROM codex_usage_events WHERE session_id = 'sid-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cwd.as_deref(), Some("E:\\app"));
        drop(conn);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute_batch(
            "INSERT INTO proxy_request_logs SELECT 'codex_session:thread-v1:sid-1:2', session_id, app_type, model, request_model, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd, created_at, duration_ms, latency_ms, first_token_ms, cost_multiplier, status_code, data_source FROM proxy_request_logs WHERE request_id = 'codex_session:thread-v1:sid-1:1';
             INSERT INTO proxy_request_logs SELECT 'proxy-request-1', session_id, app_type, model, request_model, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd, created_at + 3, duration_ms, latency_ms, first_token_ms, cost_multiplier, status_code, 'proxy' FROM proxy_request_logs WHERE request_id = 'codex_session:thread-v1:sid-1:1';",
        )
        .unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        let repeated = vec![local_events[0].clone(), local_events[0].clone()];
        import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        let summary = sync_and_aggregate_codex_usage(&usage_db, &[], 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 13);
        let conn = open_usage_db(&usage_db).unwrap();
        let metadata: (Option<i64>, Option<String>) = conn
            .query_row(
                "SELECT reasoning_tokens, cwd FROM codex_usage_events WHERE event_key = 'cc-request:proxy-request-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(metadata, (Some(20), Some("E:\\app".into())));
        drop(conn);
        let summary = sync_and_aggregate_codex_usage(&usage_db, &repeated, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 13);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("DELETE FROM proxy_request_logs WHERE request_id IN ('codex_session:thread-v1:sid-1:1', 'codex_session:thread-v1:sid-1:2', 'proxy-request-1')", []).unwrap();
        cc.execute(
            "INSERT INTO usage_daily_rollups VALUES (?1, 'codex', 'gpt-6-luna', 2, 400, 200, 1600, 0, '0.02', 2)",
            params![date],
        )
        .unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        let mut independent = local_events[0].clone();
        independent.session_id = "independent".into();
        independent.model = "other-model".into();
        let mut events = repeated;
        events.push(independent);
        import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        let summary = sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 14);

        assert_eq!(
            query_usage_range_detail(&usage_db, &date, &date)
                .unwrap()
                .metrics
                .requests,
            3
        );
        let conn = open_usage_db(&usage_db).unwrap();
        let archived: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM codex_usage_events WHERE source = 'cc_archive'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(archived > 0);
        drop(conn);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("INSERT INTO proxy_request_logs SELECT 'proxy-only', session_id, app_type, 'other-model', 'other-model', 1000, 100, 800, 0, input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd, 1797200003, duration_ms, latency_ms, first_token_ms, cost_multiplier, status_code, 'proxy' FROM proxy_request_logs WHERE request_id = 'codex_session:thread-v1:sid-old:1'", []).unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        let summary = sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 14);
        let conn = open_usage_db(&usage_db).unwrap();
        let cwd: Option<String> = conn
            .query_row(
                "SELECT cwd FROM codex_usage_events WHERE event_key = 'cc-request:proxy-only'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cwd.as_deref(), Some("E:\\app"));
        drop(conn);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute(
            "DELETE FROM proxy_request_logs WHERE request_id = 'codex_session:thread-v1:sid-old:1'",
            [],
        )
        .unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        assert_eq!(
            sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100)
                .unwrap()
                .ranges
                .all_time
                .requests,
            14
        );
        let cc = Connection::open(&cc_db).unwrap();
        cc.execute(
            "INSERT INTO usage_daily_rollups VALUES (?1, 'codex', 'gpt-6.2-sol', 1, 500, 200, 1500, 0, '0.05', 2)",
            params![local_date_key(1797150000).unwrap()],
        )
        .unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        assert_eq!(
            sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100)
                .unwrap()
                .ranges
                .all_time
                .requests,
            14
        );

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("DELETE FROM usage_daily_rollups", []).unwrap();
        assert_eq!(cc.execute("INSERT INTO proxy_request_logs SELECT 'proxy-request-1', session_id, app_type, 'gpt-6-luna', 'gpt-6-luna', input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd, 1797200003, duration_ms, latency_ms, first_token_ms, cost_multiplier, status_code, 'proxy' FROM proxy_request_logs WHERE request_id = 'proxy-only'", []).unwrap(), 1);
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute("DELETE FROM usage_sync_meta", []).unwrap();
        drop(conn);
        import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        let summary = sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 14);

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute(
            "INSERT INTO usage_daily_rollups VALUES (?1, 'codex', 'other-model', 5, 50, 10, 0, 0, '0.03', 2)",
            params![date],
        )
        .unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute(
            "DELETE FROM usage_sync_meta WHERE key = 'cc_switch_db_sig'",
            [],
        )
        .unwrap();
        drop(conn);
        // 仅正常刷新时不会自动导入 cc-switch
        assert_eq!(
            sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100)
                .unwrap()
                .ranges
                .all_time
                .requests,
            14
        );
        import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        assert_eq!(
            sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100)
                .unwrap()
                .ranges
                .all_time
                .requests,
            19
        );
        let cc = Connection::open(&cc_db).unwrap();
        cc.execute(
            "DELETE FROM proxy_request_logs WHERE request_id = 'proxy-only'",
            [],
        )
        .unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute(
            "DELETE FROM usage_sync_meta WHERE key = 'cc_switch_db_sig'",
            [],
        )
        .unwrap();
        drop(conn);
        import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        let summary = sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 19);
        let conn = open_usage_db(&usage_db).unwrap();
        let marked: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM cc_archived_event_keys WHERE event_key = 'cc-request:proxy-only')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!marked);
        drop(conn);
        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("UPDATE usage_daily_rollups SET request_count = 1, input_tokens = 10, output_tokens = 2, total_cost_usd = '0.01' WHERE model = 'other-model'", []).unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute(
            "DELETE FROM usage_sync_meta WHERE key = 'cc_switch_db_sig'",
            [],
        )
        .unwrap();
        drop(conn);
        import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        assert_eq!(
            sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100)
                .unwrap()
                .ranges
                .all_time
                .requests,
            19
        );

        let cc = Connection::open(&cc_db).unwrap();
        cc.execute("UPDATE usage_daily_rollups SET request_count = 7, input_tokens = 70, output_tokens = 14, total_cost_usd = '0.04' WHERE model = 'other-model'", []).unwrap();
        drop(cc);
        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute(
            "DELETE FROM usage_sync_meta WHERE key = 'cc_switch_db_sig'",
            [],
        )
        .unwrap();
        drop(conn);
        let import_res = import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        assert!(import_res.warning.as_deref().unwrap().contains("核对"));
        let summary = sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100).unwrap();
        assert_eq!(summary.ranges.all_time.requests, 21);
        assert!(summary
            .cc_switch_sync_warning
            .as_deref()
            .unwrap()
            .contains("核对"));

        let invalid_cc = dir.join("invalid.db");
        drop(Connection::open(&invalid_cc).unwrap());
        assert!(import_cc_switch_usage(&usage_db, &invalid_cc).is_err());
        assert!(import_cc_switch_usage(&usage_db, &dir.join("missing.db")).is_err());

        let conn = open_usage_db(&usage_db).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO usage_sync_meta VALUES ('cc_switch_db_sig', 'v10:legacy')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO cc_archived_event_keys VALUES ('cc-request:proxy-only')",
            [],
        )
        .unwrap();
        drop(conn);
        let summary = sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100).unwrap();
        assert!(summary.ranges.all_time.requests >= 21);
        assert!(summary
            .cc_switch_sync_warning
            .as_deref()
            .unwrap()
            .contains("核对"));
        let import_res = import_cc_switch_usage(&usage_db, &cc_db).unwrap();
        assert!(import_res.warning.as_deref().unwrap().contains("核对"));
        let summary = sync_and_aggregate_codex_usage(&usage_db, &events, 1797200100).unwrap();
        assert!(summary.ranges.all_time.requests >= 21);
        assert!(summary
            .cc_switch_sync_warning
            .as_deref()
            .unwrap()
            .contains("核对"));

        let _ = fs::remove_dir_all(dir);
    }
}
