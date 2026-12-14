import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { CodexUsageEventRow, CodexUsageEventsPage } from "../../types/app";
import { formatTokenCount } from "../../utils/usage";
import type { DateRangeFilter } from "./UsageMetricsPanel";

const PAGE_SIZE = 50;

function estimateUnitRates(model: string): {
  input: number;
  cached: number;
  output: number;
} {
  const m = model.toLowerCase();
  if (m.startsWith("gpt-6.3-astra") || m.startsWith("gpt-6.2-astra")) {
    return { input: 8.0, cached: 0.4, output: 40.0 };
  }
  if (m.startsWith("gpt-6.2-sol") || m.startsWith("gpt-6.1-sol") || m === "gpt-6.1") {
    return { input: 2.0, cached: 0.1, output: 10.0 };
  }
  if (m.startsWith("gpt-6.1-terra")) {
    return { input: 1.0, cached: 0.05, output: 5.0 };
  }
  if (m.startsWith("gpt-6-astra") || m === "gpt-6") {
    return { input: 10.0, cached: 1.0, output: 50.0 };
  }
  if (m.startsWith("gpt-6-sol")) {
    return { input: 2.0, cached: 0.2, output: 10.0 };
  }
  if (m.startsWith("gpt-6-luna")) {
    return { input: 0.1, cached: 0.01, output: 0.5 };
  }
  if (m.startsWith("gpt-5.6-luna")) {
    return { input: 0.2, cached: 0.02, output: 1.2 };
  }
  if (m.startsWith("gpt-5.6-terra")) {
    return { input: 2.0, cached: 0.2, output: 12.0 };
  }
  if (m.startsWith("gpt-5.6")) {
    return { input: 4.0, cached: 0.4, output: 20.0 };
  }
  return { input: 1.25, cached: 0.125, output: 10.0 };
}

function formatSpeed(outputTokens: number, durationMs?: number | null): string {
  if (!durationMs || durationMs <= 0 || outputTokens <= 0) {
    return "—";
  }
  return `≈ ${Math.round((outputTokens * 1000) / durationMs)} tok/s`;
}

function formatSeconds(ms?: number | null): string {
  if (!ms || ms <= 0) {
    return "—";
  }
  return `${(ms / 1000).toFixed(1)}s`;
}

function formatTime(ts: number, locale: string, withYear = false): string {
  return new Intl.DateTimeFormat(locale, {
    ...(withYear ? { year: "numeric" } : {}),
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  }).format(new Date(ts * 1000));
}

export function RequestLogsTable({
  locale,
  refreshKey,
  dateFilter,
  updatedAt,
}: {
  locale: string;
  refreshKey?: number;
  dateFilter?: DateRangeFilter;
  updatedAt?: number;
}) {
  const [page, setPage] = useState(0);
  const [jumpInput, setJumpInput] = useState("");
  const [data, setData] = useState<CodexUsageEventsPage | null>(null);
  const [loadedKey, setLoadedKey] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [selected, setSelected] = useState<CodexUsageEventRow | null>(null);
  const [copied, setCopied] = useState(false);

  const zh = (locale ?? "").toLowerCase().startsWith("zh");
  const t = (z: string, e: string) => (zh ? z : e);

  const requestKey = `${page}:${refreshKey ?? 0}:${dateFilter?.startDate ?? ""}:${dateFilter?.endDate ?? ""}`;
  const loading = loadedKey !== requestKey;

  useEffect(() => {
    let cancelled = false;
    invoke<CodexUsageEventsPage>("get_codex_usage_events_page", {
      offset: page * PAGE_SIZE,
      limit: PAGE_SIZE,
      startDate: dateFilter?.startDate ?? null,
      endDate: dateFilter?.endDate ?? null,
    })
      .then((res) => {
        if (!cancelled) {
          setData(res);
          setError(null);
          setLoadedKey(requestKey);
        }
      })
      .catch((err) => {
        if (!cancelled) {
          setError(String(err));
          setLoadedKey(requestKey);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [page, refreshKey, dateFilter?.startDate, dateFilter?.endDate, requestKey]);

  const total = data?.total ?? 0;
  const totalPages = Math.max(1, Math.ceil(total / PAGE_SIZE));

  const handleJump = () => {
    const parsed = Number.parseInt(jumpInput.trim(), 10);
    if (Number.isNaN(parsed)) return;
    const target = Math.max(1, Math.min(totalPages, parsed)) - 1;
    setPage(target);
    setJumpInput("");
  };

  return (
    <section className="analyticsBlock">
      {error ? <p className="analyticsNoResults">{error}</p> : null}
      {data && data.items.length > 0 ? (
        <>
          <div className="analyticsTableWrap">
            <table className="analyticsTable analyticsUsageTable">
              <thead>
                <tr>
                  <th>{t("时间", "Time")}</th>
                  <th>{t("来源", "Source")}</th>
                  <th>{t("模型", "Model")}</th>
                  <th className="num">{t("成本", "Cost")}</th>
                  <th className="num">{t("新增输入", "Fresh in")}</th>
                  <th className="num">{t("输出", "Output")}</th>
                  <th className="num">{t("缓存命中", "Cache read")}</th>
                  <th className="num">{t("速度", "Speed")}</th>
                  <th className="num">{t("首字", "TTFT")}</th>
                </tr>
              </thead>
              <tbody>
                {data.items.map((row) => (
                  <tr
                    key={row.eventKey}
                    className="analyticsUsageLogRow"
                    onClick={() => {
                      setCopied(false);
                      setSelected(row);
                    }}
                  >
                    <td>{formatTime(row.timestamp, locale)}</td>
                    <td>
                      {row.source === "cc_switch" || row.source === "cc_archive"
                        ? t("cc-switch 历史", "cc-switch")
                        : t("本地日志", "Local")}
                    </td>
                    <td>
                      <strong>{row.model}</strong>
                    </td>
                    <td className="num">
                      <strong>${row.costUsd.toFixed(4)}</strong>
                    </td>
                    <td className="num">
                      {new Intl.NumberFormat(locale).format(row.freshInputTokens)}
                    </td>
                    <td className="num">
                      {new Intl.NumberFormat(locale).format(row.outputTokens)}
                    </td>
                    <td className="num">
                      {formatTokenCount(row.cacheReadTokens, locale)}
                    </td>
                    <td className="num">
                      {formatSpeed(row.outputTokens, row.durationMs)}
                    </td>
                    <td className="num">{formatSeconds(row.firstTokenMs)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          <div className="analyticsUsageLogsPager">
            <span>
              {t(
                `共 ${new Intl.NumberFormat(locale).format(total)} 条 · 第 ${page + 1} / ${totalPages} 页`,
                `${total} total · Page ${page + 1} / ${totalPages}`,
              )}
              {updatedAt
                ? ` · ${t("更新于", "Updated")} ${formatTime(updatedAt, locale)}`
                : ""}
            </span>
            <div style={{ display: "flex", alignItems: "center", gap: 6, flexWrap: "wrap" }}>
              <button
                type="button"
                className="ghost"
                disabled={loading || page === 0}
                onClick={() => setPage(0)}
              >
                {t("首页", "First")}
              </button>
              <button
                type="button"
                className="ghost"
                disabled={loading || page === 0}
                onClick={() => setPage((p) => Math.max(0, p - 1))}
              >
                {t("上一页", "Prev")}
              </button>
              <form
                style={{ display: "inline-flex", alignItems: "center", gap: 4 }}
                onSubmit={(e) => {
                  e.preventDefault();
                  handleJump();
                }}
              >
                <span>{t("跳至", "Go to")}</span>
                <input
                  type="number"
                  min={1}
                  max={totalPages}
                  value={jumpInput}
                  placeholder={String(page + 1)}
                  onChange={(e) => setJumpInput(e.target.value)}
                  className="analyticsUsageJumpInput"
                  aria-label={t("跳转页码", "Jump to page")}
                />
                <button type="submit" className="ghost" disabled={loading}>
                  {t("跳转", "Go")}
                </button>
              </form>
              <button
                type="button"
                className="ghost"
                disabled={loading || page + 1 >= totalPages}
                onClick={() => setPage((p) => p + 1)}
              >
                {t("下一页", "Next")}
              </button>
              <button
                type="button"
                className="ghost"
                disabled={loading || page + 1 >= totalPages}
                onClick={() => setPage(totalPages - 1)}
              >
                {t("末页", "Last")}
              </button>
            </div>
          </div>
        </>
      ) : !loading && !error ? (
        <p className="analyticsNoResults">
          {t("暂无请求明细", "No request logs yet")}
        </p>
      ) : null}

      {selected ? (
        <div
          className="analyticsUsageModalBackdrop"
          role="dialog"
          aria-modal="true"
          aria-label={t("请求详情", "Request details")}
          onClick={() => setSelected(null)}
        >
          <div
            className="analyticsUsageModal"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="analyticsUsageModalHead">
              <h4>{t("请求详情", "Request details")}</h4>
              <button
                type="button"
                className="ghost"
                onClick={() => setSelected(null)}
                aria-label={t("关闭", "Close")}
              >
                ×
              </button>
            </div>
            <div className="analyticsUsageModalSection">
              <h5>{t("基本信息", "Basic info")}</h5>
              <div className="analyticsUsageDetailBox">
                <div>
                  <span>{t("时间", "Time")}</span>
                  <b>{formatTime(selected.timestamp, locale, true)}</b>
                </div>
                <div>
                  <span>{t("应用", "App")}</span>
                  <b>Codex</b>
                </div>
                <div>
                  <span>{t("来源", "Source")}</span>
                  <b>
                    {selected.source === "cc_switch" || selected.source === "cc_archive"
                      ? t("cc-switch 历史", "cc-switch")
                      : t("本地会话日志", "Local session")}
                  </b>
                </div>
                <div>
                  <span>{t("模型", "Model")}</span>
                  <b>
                    {selected.requestModel && selected.requestModel !== selected.model
                      ? `${selected.model} (${selected.requestModel})`
                      : selected.model}
                  </b>
                </div>
                {selected.cwd ? (
                  <div>
                    <span>{t("项目路径", "Project")}</span>
                    <b title={selected.cwd}>
                      {selected.cwd.split(/[\\/]/).filter(Boolean).pop() ?? selected.cwd}
                    </b>
                  </div>
                ) : null}
                {selected.serviceTier || selected.reasoningEffort ? (
                  <div>
                    <span>{t("档位 / 推理", "Tier / Effort")}</span>
                    <b>
                      {[selected.serviceTier, selected.reasoningEffort]
                        .filter(Boolean)
                        .join(" · ")}
                    </b>
                  </div>
                ) : null}
                {selected.statusCode != null ? (
                  <div>
                    <span>{t("状态码", "Status")}</span>
                    <b>{selected.statusCode}</b>
                  </div>
                ) : null}
                <div>
                  <span>{t("会话 / 请求 Key", "Session / Key")}</span>
                  <b style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
                    <code style={{ fontSize: 11 }}>{selected.sessionId}</code>
                    <button
                      type="button"
                      className="ghost"
                      style={{ minHeight: 22, padding: "2px 6px", fontSize: 11 }}
                      onClick={() => {
                        void navigator.clipboard?.writeText(selected.eventKey);
                        setCopied(true);
                      }}
                    >
                      {copied ? t("已复制", "Copied") : t("复制", "Copy")}
                    </button>
                  </b>
                </div>
              </div>
            </div>
            <div className="analyticsUsageModalSection">
              <h5>{t("Tokens 用量", "Tokens usage")}</h5>
              <div className="analyticsUsageDetailBox">
                <div>
                  <span>{t("新增输入", "Fresh input")}</span>
                  <b>
                    {new Intl.NumberFormat(locale).format(selected.freshInputTokens)}
                    {" ("}
                    {t("原始", "raw")}:{" "}
                    {new Intl.NumberFormat(locale).format(
                      selected.freshInputTokens + selected.cacheReadTokens,
                    )}
                    {")"}
                  </b>
                </div>
                <div>
                  <span>{t("输出", "Output")}</span>
                  <b>
                    {new Intl.NumberFormat(locale).format(selected.outputTokens)}
                    {selected.reasoningTokens && selected.reasoningTokens > 0
                      ? ` (${t("含推理", "incl. reasoning")}: ${new Intl.NumberFormat(locale).format(selected.reasoningTokens)})`
                      : ""}
                  </b>
                </div>
                <div>
                  <span>{t("缓存命中", "Cache read")}</span>
                  <b>{new Intl.NumberFormat(locale).format(selected.cacheReadTokens)}</b>
                </div>
                <div>
                  <span>{t("缓存写入", "Cache creation")}</span>
                  <b>0</b>
                </div>
              </div>
            </div>
            <div className="analyticsUsageModalSection">
              <h5>{t("成本明细 (USD)", "Cost (USD)")}</h5>
              <div className="analyticsUsageDetailBox">
                {(() => {
                  const rates = estimateUnitRates(selected.model);
                  const inCost =
                    selected.inputCostUsd != null
                      ? selected.inputCostUsd
                      : (selected.freshInputTokens * rates.input) / 1_000_000;
                  const outCost =
                    selected.outputCostUsd != null
                      ? selected.outputCostUsd
                      : (selected.outputTokens * rates.output) / 1_000_000;
                  const crCost =
                    selected.cacheReadCostUsd != null
                      ? selected.cacheReadCostUsd
                      : (selected.cacheReadTokens * rates.cached) / 1_000_000;
                  const ccCost = selected.cacheCreationCostUsd ?? 0;
                  return (
                    <>
                      <div>
                        <span>{t("新增输入", "Fresh input")}</span>
                        <b>${inCost.toFixed(4)}</b>
                      </div>
                      <div>
                        <span>{t("输出", "Output")}</span>
                        <b>${outCost.toFixed(4)}</b>
                      </div>
                      <div>
                        <span>{t("缓存命中", "Cache read")}</span>
                        <b>${crCost.toFixed(4)}</b>
                      </div>
                      <div>
                        <span>{t("缓存写入", "Cache creation")}</span>
                        <b>${ccCost.toFixed(4)}</b>
                      </div>
                      <div>
                        <span>{t("成本倍率", "Multiplier")}</span>
                        <b>×{selected.costMultiplier ?? 1}</b>
                      </div>
                      <div>
                        <span>{t("合计（含倍率）", "Total (with multiplier)")}</span>
                        <b>${selected.costUsd.toFixed(4)}</b>
                      </div>
                    </>
                  );
                })()}
              </div>
            </div>
            <div className="analyticsUsageModalSection">
              <h5>{t("性能", "Performance")}</h5>
              <div className="analyticsUsageDetailBox">
                <div>
                  <span>{t("速度", "Speed")}</span>
                  <b>{formatSpeed(selected.outputTokens, selected.durationMs)}</b>
                </div>
                <div>
                  <span>{t("首字（估算）", "TTFT (est.)")}</span>
                  <b>{formatSeconds(selected.firstTokenMs)}</b>
                </div>
                <div>
                  <span>{t("耗时（估算）", "Duration (est.)")}</span>
                  <b>{formatSeconds(selected.durationMs)}</b>
                </div>
              </div>
            </div>
          </div>
        </div>
      ) : null}
    </section>
  );
}
