import { useState } from "react";
import type {
  CodexTokenUsageSnapshot,
  CodexUsageMetrics,
} from "../../types/app";
import { formatTokenCount } from "../../utils/usage";

type RangeKey = "today" | "last24h" | "last7d" | "last14d" | "last30d" | "all";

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

/**
 * 现代「分析」页中的用量区块：把本地 Codex 日志按 cc-switch 口径展示
 * （真实消耗 Tokens / 缓存命中率 / 估算费用 / 请求数 / 按模型）。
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
  const zh = (locale ?? "").toLowerCase().startsWith("zh");
  const t = (z: string, e: string) => (zh ? z : e);

  const metrics = pickMetrics(snapshot, rangeKey);
  const models = snapshot?.modelsByRange?.[rangeKey] ?? [];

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
          value: String(metrics.requests),
        },
      ]
    : [];

  return (
    <section className="analyticsBlock analyticsBlockUsage">
      <div
        style={{
          display: "flex",
          alignItems: "center",
          justifyContent: "space-between",
          gap: 12,
          flexWrap: "wrap",
        }}
      >
        <h3 style={{ margin: 0 }}>
          {t("用量统计（cc-switch 口径）", "Usage (cc-switch)")}
        </h3>
        <div style={{ display: "flex", gap: 4, flexWrap: "wrap" }}>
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

      {error ? <p className="analyticsNoResults">{error}</p> : null}

      {metrics ? (
        <>
          <div
            style={{
              display: "grid",
              gridTemplateColumns: "repeat(auto-fit, minmax(140px, 1fr))",
              gap: 12,
              marginTop: 12,
            }}
          >
            {cards.map((c) => (
              <div
                key={c.label}
                style={{
                  border: "1px solid rgba(127,127,127,0.25)",
                  borderRadius: 8,
                  padding: "10px 12px",
                }}
              >
                <div style={{ fontSize: 12, opacity: 0.7 }}>{c.label}</div>
                <div style={{ fontSize: 20, fontWeight: 600 }}>{c.value}</div>
              </div>
            ))}
          </div>
          <div
            style={{
              display: "flex",
              gap: 16,
              flexWrap: "wrap",
              marginTop: 8,
              fontSize: 12,
              opacity: 0.8,
            }}
          >
            <span>
              {t("新增输入", "Fresh input")}:{" "}
              {formatTokenCount(metrics.freshInputTokens, locale)}
            </span>
            <span>
              {t("输出", "Output")}: {formatTokenCount(metrics.outputTokens, locale)}
            </span>
            <span>
              {t("缓存命中", "Cache read")}:{" "}
              {formatTokenCount(metrics.cacheReadTokens, locale)}
            </span>
          </div>
          {models.length > 0 ? (
            <table style={{ marginTop: 12, width: "100%", fontSize: 12 }}>
              <thead>
                <tr style={{ textAlign: "left", opacity: 0.7 }}>
                  <th>{t("模型", "Model")}</th>
                  <th>{t("请求数", "Req")}</th>
                  <th>{t("真实消耗", "Real tokens")}</th>
                  <th>{t("命中率", "Hit")}</th>
                  <th>{t("费用", "Cost")}</th>
                </tr>
              </thead>
              <tbody>
                {models.map((m) => (
                  <tr key={m.model}>
                    <td>{m.model}</td>
                    <td>{m.requests}</td>
                    <td>{formatTokenCount(m.realTotalTokens, locale)}</td>
                    <td>{formatPercent(m.cacheHitRate)}</td>
                    <td>{formatCost(m.totalCostUsd)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          ) : null}
        </>
      ) : !error ? (
        <p className="analyticsNoResults">
          {t("暂无本地 Token 用量", "No local token usage yet")}
        </p>
      ) : null}
    </section>
  );
}
