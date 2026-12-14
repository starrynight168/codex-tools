import { useState } from "react";
import type {
  CodexTokenUsageSnapshot,
  CodexUsageMetrics,
} from "../../types/app";
import { formatTokenCount } from "../../utils/usage";

type RangeKey = "today" | "last24h" | "last7d" | "last14d" | "last30d" | "all";
type ChartMetric = "tokens" | "costUsd";

const RANGES: { key: RangeKey; zh: string; en: string }[] = [
  { key: "today", zh: "今日", en: "Today" },
  { key: "last24h", zh: "24 小时", en: "24H" },
  { key: "last7d", zh: "近 7 天", en: "7D" },
  { key: "last14d", zh: "近 14 天", en: "14D" },
  { key: "last30d", zh: "近 30 天", en: "30D" },
  { key: "all", zh: "全部", en: "All" },
];

function pickMetrics(
  snapshot: CodexTokenUsageSnapshot | null,
  key: RangeKey,
): CodexUsageMetrics | undefined {
  const ranges = snapshot?.ranges;
  if (!ranges) {
    return undefined;
  }
  switch (key) {
    case "today":
      return ranges.today;
    case "last24h":
      return ranges.last24h;
    case "last7d":
      return ranges.last7d;
    case "last14d":
      return ranges.last14d;
    case "last30d":
      return ranges.last30d;
    case "all":
      return ranges.allTime;
    default:
      return undefined;
  }
}

function formatCost(cost: number): string {
  return `$${cost.toFixed(4)}`;
}

function formatPercent(rate: number): string {
  return `${(rate * 100).toFixed(1)}%`;
}

function formatReqCount(count: number, locale: string): string {
  return new Intl.NumberFormat(locale).format(count);
}

type BarPoint = {
  key: string;
  label: string;
  requests: number;
  realTotalTokens: number;
  totalCostUsd: number;
};

/**
 * 现代「分析」页统一的用量概览区块：
 * 切换时间范围同步更新 4 项概览指标、柱状图（今日/24H 按小时，其余按天）以及按模型明细表。
 */
export function UsageMetricsPanel({
  snapshot,
  error,
  locale,
}: {
  snapshot: CodexTokenUsageSnapshot | null;
  error: string | null;
  locale: string;
}) {
  const [rangeKey, setRangeKey] = useState<RangeKey>("last7d");
  const [chartMetric, setChartMetric] = useState<ChartMetric>("tokens");
  const zh = (locale ?? "").toLowerCase().startsWith("zh");
  const t = (z: string, e: string) => (zh ? z : e);

  const metrics = pickMetrics(snapshot, rangeKey);
  const models = snapshot?.modelsByRange?.[rangeKey] ?? [];
  const allTrend = snapshot?.dailyTrend ?? [];

  let bars: BarPoint[] = [];
  let chartTitle = "";
  let chartSubtitle = "";

  if (rangeKey === "today") {
    bars = (snapshot?.hourlyToday ?? []).map((h) => ({
      key: h.label,
      label: h.label,
      requests: h.requests,
      realTotalTokens: h.realTotalTokens,
      totalCostUsd: h.totalCostUsd,
    }));
    chartTitle = t("今日按小时分布", "Today by hour");
    chartSubtitle = bars.length > 0 ? `${bars[0].label} ~ ${bars[bars.length - 1].label}` : "";
  } else if (rangeKey === "last24h") {
    bars = (snapshot?.hourlyLast24h ?? []).map((h, i) => ({
      key: `${i}-${h.label}`,
      label: h.label,
      requests: h.requests,
      realTotalTokens: h.realTotalTokens,
      totalCostUsd: h.totalCostUsd,
    }));
    chartTitle = t("近 24 小时按小时分布", "Last 24H by hour");
    chartSubtitle = bars.length > 0 ? `${bars[0].label} ~ ${bars[bars.length - 1].label}` : "";
  } else {
    const sliced =
      rangeKey === "all"
        ? allTrend
        : allTrend.slice(
            -(rangeKey === "last7d" ? 7 : rangeKey === "last14d" ? 14 : 30),
          );
    bars = sliced.map((d) => ({
      key: d.date,
      label: d.date,
      requests: d.requests,
      realTotalTokens: d.realTotalTokens,
      totalCostUsd: d.totalCostUsd,
    }));
    chartTitle =
      rangeKey === "all"
        ? t(`每日趋势（全部 ${bars.length} 天）`, `Daily trend (all ${bars.length}d)`)
        : t(`每日趋势（近 ${bars.length} 天）`, `Daily trend (last ${bars.length}d)`);
    chartSubtitle =
      bars.length > 0 ? `${bars[0].label} ~ ${bars[bars.length - 1].label}` : "";
  }

  const maxBarValue = Math.max(
    ...bars.map((b) =>
      chartMetric === "costUsd" ? b.totalCostUsd : b.realTotalTokens,
    ),
    chartMetric === "costUsd" ? 0.0001 : 1,
  );

  const cards = metrics
    ? [
        {
          label: t("真实消耗 Tokens", "Real tokens"),
          value: formatTokenCount(metrics.realTotalTokens, locale),
        },
        {
          label: t("缓存命中率", "Cache hit rate"),
          value: formatPercent(metrics.cacheHitRate),
        },
        {
          label: t("估算费用", "Est. cost"),
          value: formatCost(metrics.totalCostUsd),
        },
        {
          label: t("请求数", "Requests"),
          value: formatReqCount(metrics.requests, locale),
        },
      ]
    : [];

  return (
    <section
      className="analyticsOverview analyticsUsagePanel"
      aria-label={t("用量统计", "Usage metrics")}
    >
      <div className="analyticsChartToolbar analyticsUsageToolbar">
        <div>
          <h3>{t("用量概览", "Usage overview")}</h3>
          {metrics ? (
            <p className="analyticsUsageSub">
              {t("新增输入", "Fresh input")}{" "}
              {formatTokenCount(metrics.freshInputTokens, locale)} ·{" "}
              {t("输出", "Output")}{" "}
              {formatTokenCount(metrics.outputTokens, locale)} ·{" "}
              {t("缓存命中", "Cache read")}{" "}
              {formatTokenCount(metrics.cacheReadTokens, locale)}
            </p>
          ) : null}
        </div>
        <div className="analyticsChartControls">
          <div className="modeGroup" role="group" aria-label={t("图表指标", "Chart metric")}>
            <button
              type="button"
              className={chartMetric === "tokens" ? "primary" : "ghost"}
              aria-pressed={chartMetric === "tokens"}
              onClick={() => setChartMetric("tokens")}
            >
              Token
            </button>
            <button
              type="button"
              className={chartMetric === "costUsd" ? "primary" : "ghost"}
              aria-pressed={chartMetric === "costUsd"}
              onClick={() => setChartMetric("costUsd")}
            >
              {t("估算费用", "Est. cost")}
            </button>
          </div>
          <div className="modeGroup" role="group" aria-label={t("时间范围", "Time range")}>
            {RANGES.map((r) => (
              <button
                key={r.key}
                type="button"
                className={rangeKey === r.key ? "primary" : "ghost"}
                onClick={() => setRangeKey(r.key)}
                aria-pressed={rangeKey === r.key}
              >
                {zh ? r.zh : r.en}
              </button>
            ))}
          </div>
        </div>
      </div>

      {error ? (
        <p className="analyticsNoResults analyticsUsageEmpty">{error}</p>
      ) : null}

      {metrics ? (
        <>
          <div className="analyticsMetrics analyticsUsageMetrics">
            {cards.map((c) => (
              <div key={c.label} className="analyticsMetric analyticsMetricStatic">
                <span>{c.label}</span>
                <strong>{c.value}</strong>
              </div>
            ))}
          </div>

          {bars.length > 0 ? (
            <div className="analyticsUsageTrend">
              <div className="analyticsUsageTrendHead">
                <span>{chartTitle}</span>
                <small>{chartSubtitle}</small>
              </div>
              <div
                className="analyticsUsageTrendBars"
                role="img"
                aria-label={chartTitle}
              >
                {bars.map((b) => {
                  const val =
                    chartMetric === "costUsd" ? b.totalCostUsd : b.realTotalTokens;
                  const pct = val > 0 ? Math.max(4, Math.round((val / maxBarValue) * 100)) : 0;
                  const tip = `${b.label} · ${formatReqCount(b.requests, locale)} ${t("次", "req")} · ${formatTokenCount(b.realTotalTokens, locale)} · ${formatCost(b.totalCostUsd)}`;
                  return (
                    <div
                      key={b.key}
                      className="analyticsUsageTrendCol"
                      title={tip}
                    >
                      {pct > 0 ? <i style={{ height: `${pct}%` }} /> : null}
                    </div>
                  );
                })}
              </div>
              {rangeKey === "today" || rangeKey === "last24h" ? (
                <div className="analyticsUsageTrendAxis">
                  <span>{bars[0]?.label}</span>
                  <span>{bars[Math.floor(bars.length / 4)]?.label}</span>
                  <span>{bars[Math.floor(bars.length / 2)]?.label}</span>
                  <span>{bars[Math.floor((bars.length * 3) / 4)]?.label}</span>
                  <span>{bars[bars.length - 1]?.label}</span>
                </div>
              ) : null}
            </div>
          ) : null}

          {models.length > 0 ? (
            <div className="analyticsTableWrap analyticsUsageTableWrap">
              <table className="analyticsTable analyticsUsageTable">
                <thead>
                  <tr>
                    <th>{t("模型", "Model")}</th>
                    <th className="num">{t("请求数", "Requests")}</th>
                    <th className="num">{t("真实消耗", "Real tokens")}</th>
                    <th className="num">{t("命中率", "Cache hit")}</th>
                    <th className="num">{t("估算费用", "Est. cost")}</th>
                  </tr>
                </thead>
                <tbody>
                  {models.map((m) => (
                    <tr key={m.model}>
                      <td>
                        <strong>{m.model}</strong>
                      </td>
                      <td className="num">
                        {formatReqCount(m.requests, locale)}
                      </td>
                      <td className="num">
                        {formatTokenCount(m.realTotalTokens, locale)}
                      </td>
                      <td className="num">{formatPercent(m.cacheHitRate)}</td>
                      <td className="num">{formatCost(m.totalCostUsd)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          ) : (
            <p className="analyticsNoResults analyticsUsageEmpty">
              {t("该时间范围暂无请求", "No requests in this range")}
            </p>
          )}
        </>
      ) : !error ? (
        <p className="analyticsNoResults analyticsUsageEmpty">
          {t("暂无本地 Token 用量", "No local token usage yet")}
        </p>
      ) : null}
    </section>
  );
}
