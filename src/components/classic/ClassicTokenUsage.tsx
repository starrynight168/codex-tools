import { useState } from "react";
import type { CodexTokenUsageSnapshot, CodexUsageMetrics } from "../../types/app";
import type { UiCopy } from "../accounts/types";
import { formatTokenCount } from "../../utils/usage";
import { ActionIcon } from "./ClassicIcons";

type RangeKey = "today" | "last24h" | "last7d" | "last14d" | "last30d" | "all";

const RANGES: { key: RangeKey; zh: string; en: string }[] = [
  { key: "today", zh: "今日", en: "Today" },
  { key: "last24h", zh: "24小时", en: "24H" },
  { key: "last7d", zh: "7天", en: "7D" },
  { key: "last14d", zh: "14天", en: "14D" },
  { key: "last30d", zh: "30天", en: "30D" },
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

export function TokenUsageStrip({
  tokenUsage,
  tokenUsageError,
  locale,
  text,
  accountCount,
  exportingAccounts,
  onExportAll,
}: {
  tokenUsage: CodexTokenUsageSnapshot | null;
  tokenUsageError: string | null;
  locale: string;
  text: UiCopy;
  accountCount: number;
  exportingAccounts: boolean;
  onExportAll: () => void;
}) {
  const [rangeKey, setRangeKey] = useState<RangeKey>("last7d");
  const zh = (locale ?? "").toLowerCase().startsWith("zh");
  const t = (z: string, e: string) => (zh ? z : e);

  const metrics = pickMetrics(tokenUsage, rangeKey);
  const models = tokenUsage?.modelsByRange?.[rangeKey] ?? [];

  const cards = metrics
    ? [
        {
          label: t("真实消耗 Tokens", "Real tokens"),
          value: formatTokenCount(metrics.realTotalTokens, locale),
        },
        {
          label: t("缓存命中率", "Cache hit"),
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
    <section className="accountTokenUsageStrip" aria-label={text.tokenUsageTitle}>
      <div
        style={{
          display: "flex",
          alignItems: "center",
          gap: 8,
          flexWrap: "wrap",
        }}
      >
        <strong>{text.tokenUsageTitle}</strong>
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

      {metrics ? (
        <>
          <div
            className="accountTokenUsageItems"
            style={{
              display: "flex",
              gap: 16,
              flexWrap: "wrap",
              marginTop: 8,
            }}
          >
            {cards.map((c) => (
              <span key={c.label} className="accountTokenUsageItem">
                <em>{c.label}</em>
                <b>{c.value}</b>
              </span>
            ))}
          </div>
          <div
            style={{
              display: "flex",
              gap: 16,
              flexWrap: "wrap",
              marginTop: 4,
              fontSize: 12,
              opacity: 0.8,
            }}
          >
            <span>
              {t("新增输入", "Fresh input")}: {formatTokenCount(metrics.freshInputTokens, locale)}
            </span>
            <span>
              {t("输出", "Output")}: {formatTokenCount(metrics.outputTokens, locale)}
            </span>
            <span>
              {t("缓存命中", "Cache read")}: {formatTokenCount(metrics.cacheReadTokens, locale)}
            </span>
          </div>
          {models.length > 0 ? (
            <table
              style={{
                marginTop: 8,
                width: "100%",
                fontSize: 12,
                borderCollapse: "collapse",
              }}
            >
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
      ) : null}

      <div className="accountTokenUsageActions">
        {tokenUsageError ? (
          <span className="accountTokenUsageError">{tokenUsageError}</span>
        ) : null}
        <button
          className="ghost accountTokenExportButton"
          type="button"
          onClick={onExportAll}
          disabled={exportingAccounts || accountCount === 0}
          aria-label={text.exportAll}
        >
          <ActionIcon type="export" />
          <span>{text.exportAll}</span>
        </button>
      </div>
    </section>
  );
}
