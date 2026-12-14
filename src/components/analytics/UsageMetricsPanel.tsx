import { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type {
  CodexModelUsage,
  CodexTokenUsageSnapshot,
  CodexUsageMetrics,
  CodexUsageRangeDetail,
} from "../../types/app";
import { formatTokenCount } from "../../utils/usage";

const EMPTY_MODELS: CodexModelUsage[] = [];

type RangeKey = "today" | "last24h" | "last7d" | "last14d" | "last30d" | "all";

export type DateRangeFilter = {
  startDate: string;
  endDate: string;
} | null;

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
  return `$${cost.toFixed(2)}`;
}

function formatPercent(rate: number): string {
  return `${(rate * 100).toFixed(1)}%`;
}

function formatReqCount(count: number, locale: string): string {
  return new Intl.NumberFormat(locale).format(count);
}

function formatFullDateZh(dateStr: string, zh: boolean): string {
  const parts = dateStr.split("-").map(Number);
  if (parts.length !== 3 || parts.some(Number.isNaN)) {
    return dateStr;
  }
  const dt = new Date(parts[0], parts[1] - 1, parts[2]);
  if (!zh) {
    return dt.toDateString();
  }
  const weekdays = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];
  return `${parts[0]}年${parts[1]}月${parts[2]}日${weekdays[dt.getDay()]}`;
}

type CalendarCell = {
  date: string;
  requests: number;
  realTotalTokens: number;
  totalCostUsd: number;
  level: 0 | 1 | 2 | 3 | 4;
};

function buildCalendarWeeks(
  dailyTrend: {
    date: string;
    requests: number;
    realTotalTokens: number;
    totalCostUsd: number;
  }[],
): {
  weeks: CalendarCell[][];
  monthLabels: { weekIdx: number; label: string }[];
  startDate: string;
  endDate: string;
} {
  const byDate = new Map(dailyTrend.map((d) => [d.date, d]));
  const maxTokens = Math.max(...dailyTrend.map((d) => d.realTotalTokens), 1);

  const endDay = new Date();
  endDay.setHours(0, 0, 0, 0);
  const start = new Date(endDay);
  start.setDate(start.getDate() - 52 * 7);
  const dow = (start.getDay() + 6) % 7;
  start.setDate(start.getDate() - dow);

  const fmt = (dt: Date) =>
    `${dt.getFullYear()}-${String(dt.getMonth() + 1).padStart(2, "0")}-${String(dt.getDate()).padStart(2, "0")}`;

  const weeks: CalendarCell[][] = [];
  const monthLabels: { weekIdx: number; label: string }[] = [];
  let lastMonth = -1;

  const cursor = new Date(start);
  while (cursor <= endDay) {
    const week: CalendarCell[] = [];
    for (let r = 0; r < 7; r++) {
      const m = cursor.getMonth();
      const dateStr = fmt(cursor);
      if (r === 0 && m !== lastMonth && cursor <= endDay) {
        monthLabels.push({ weekIdx: weeks.length, label: `${m + 1}月` });
        lastMonth = m;
      }
      const rec = byDate.get(dateStr);
      const tokens = rec?.realTotalTokens ?? 0;
      let level: 0 | 1 | 2 | 3 | 4 = 0;
      if (tokens > 0) {
        const ratio = tokens / maxTokens;
        level = ratio > 0.65 ? 4 : ratio > 0.35 ? 3 : ratio > 0.12 ? 2 : 1;
      }
      week.push({
        date: dateStr,
        requests: rec?.requests ?? 0,
        realTotalTokens: tokens,
        totalCostUsd: rec?.totalCostUsd ?? 0,
        level,
      });
      cursor.setDate(cursor.getDate() + 1);
    }
    weeks.push(week);
  }
  return {
    weeks,
    monthLabels,
    startDate: fmt(start),
    endDate: fmt(endDay),
  };
}

type BarPoint = {
  key: string;
  label: string;
  requests: number;
  realTotalTokens: number;
  totalCostUsd: number;
};

/**
 * 仿照 cc-switch 的「用量统计」主面板：
 * 时间范围 / 自定义日期区间筛选 + 4 项 KPI + 53 周日历热力图（悬浮卡片 + 点击单日按小时详情 + 应用到主筛选）+ 柱状图 + 按模型明细。
 */
export function UsageMetricsPanel({
  snapshot,
  error,
  locale,
  appliedFilter,
  onApplyFilter,
  onModelsChange,
}: {
  snapshot: CodexTokenUsageSnapshot | null;
  error: string | null;
  locale: string;
  appliedFilter?: DateRangeFilter;
  onApplyFilter?: (filter: DateRangeFilter) => void;
  onModelsChange?: (models: CodexTokenUsageSnapshot["modelsByRange"] extends Record<string, infer T> | undefined ? T : never) => void;
}) {
  const [rangeKey, setRangeKey] = useState<RangeKey>("all");
  const [heatmapOpen, setHeatmapOpen] = useState(true);
  const [selStart, setSelStart] = useState<string | null>(null);
  const [selEnd, setSelEnd] = useState<string | null>(null);
  const [hoverCell, setHoverCell] = useState<{
    cell: CalendarCell;
    x: number;
    y: number;
    w: number;
  } | null>(null);
  const [hoverBar, setHoverBar] = useState<{
    point: BarPoint;
    x: number;
    y: number;
    w: number;
  } | null>(null);
  const [hoverDayBar, setHoverDayBar] = useState<{
    point: BarPoint;
    x: number;
    y: number;
    w: number;
  } | null>(null);
  const [selDetail, setSelDetail] = useState<{
    key: string;
    data: CodexUsageRangeDetail;
  } | null>(null);
  const [appliedDetail, setAppliedDetail] = useState<{
    key: string;
    data: CodexUsageRangeDetail;
  } | null>(null);
  const calScrollRef = useRef<HTMLDivElement | null>(null);

  const zh = (locale ?? "").toLowerCase().startsWith("zh");
  const t = (z: string, e: string) => (zh ? z : e);

  const [rangeLo, rangeHi] =
    selStart && selEnd
      ? selStart <= selEnd
        ? [selStart, selEnd]
        : [selEnd, selStart]
      : selStart
        ? [selStart, selStart]
        : [null, null];

  const selKey =
    rangeLo && rangeHi ? `${rangeLo}:${rangeHi}:${snapshot?.updatedAt ?? 0}` : null;
  const appliedKey = appliedFilter
    ? `${appliedFilter.startDate}:${appliedFilter.endDate}:${snapshot?.updatedAt ?? 0}`
    : null;

  useEffect(() => {
    if (!rangeLo || !rangeHi || !selKey) {
      return;
    }
    let cancelled = false;
    invoke<CodexUsageRangeDetail>("get_codex_usage_range_detail", {
      startDate: rangeLo,
      endDate: rangeHi,
    })
      .then((res) => {
        if (!cancelled) {
          setSelDetail({ key: selKey, data: res });
        }
      })
      .catch(() => {
        if (!cancelled) {
          setSelDetail(null);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [rangeLo, rangeHi, selKey]);

  useEffect(() => {
    if (!appliedFilter || !appliedKey) {
      return;
    }
    let cancelled = false;
    invoke<CodexUsageRangeDetail>("get_codex_usage_range_detail", {
      startDate: appliedFilter.startDate,
      endDate: appliedFilter.endDate,
    })
      .then((res) => {
        if (!cancelled) {
          setAppliedDetail({ key: appliedKey, data: res });
        }
      })
      .catch(() => {
        if (!cancelled) {
          setAppliedDetail(null);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [appliedFilter, appliedKey]);

  const activeSelDetail =
    selKey && selDetail?.key === selKey ? selDetail.data : null;
  const activeAppliedDetail =
    appliedKey && appliedDetail?.key === appliedKey ? appliedDetail.data : null;

  const metrics = appliedFilter
    ? activeAppliedDetail?.metrics
    : pickMetrics(snapshot, rangeKey);
  const models = useMemo(
    () =>
      appliedFilter
        ? (activeAppliedDetail?.models ?? EMPTY_MODELS)
        : (snapshot?.modelsByRange?.[rangeKey] ?? EMPTY_MODELS),
    [appliedFilter, activeAppliedDetail?.models, snapshot?.modelsByRange, rangeKey],
  );

  useEffect(() => {
    onModelsChange?.(models);
  }, [models, onModelsChange]);
  const allTrend = snapshot?.dailyTrend ?? [];

  let bars: BarPoint[] = [];
  let chartTitle = "";
  let chartSubtitle = "";

  if (appliedFilter && activeAppliedDetail && activeAppliedDetail.hourly.length > 0) {
    bars = activeAppliedDetail.hourly.map((h) => ({
      key: h.label,
      label: h.label,
      requests: h.requests,
      realTotalTokens: h.realTotalTokens,
      totalCostUsd: h.totalCostUsd,
    }));
    chartTitle = `${formatFullDateZh(appliedFilter.startDate, zh)} · ${t("按小时", "By hour")}`;
    chartSubtitle = "00:00 ~ 23:00";
  } else if (appliedFilter) {
    bars = allTrend
      .filter(
        (d) =>
          d.date >= appliedFilter.startDate && d.date <= appliedFilter.endDate,
      )
      .map((d) => ({
        key: d.date,
        label: d.date,
        requests: d.requests,
        realTotalTokens: d.realTotalTokens,
        totalCostUsd: d.totalCostUsd,
      }));
    chartTitle = t("选定区间趋势", "Selected range trend");
    chartSubtitle = `${appliedFilter.startDate} ~ ${appliedFilter.endDate}`;
  } else if (rangeKey === "today") {
    bars = (snapshot?.hourlyToday ?? []).map((h) => ({
      key: h.label,
      label: h.label,
      requests: h.requests,
      realTotalTokens: h.realTotalTokens,
      totalCostUsd: h.totalCostUsd,
    }));
    chartTitle = t("今日按小时分布", "Today by hour");
    chartSubtitle =
      bars.length > 0 ? `${bars[0].label} ~ ${bars[bars.length - 1].label}` : "";
  } else if (rangeKey === "last24h") {
    bars = (snapshot?.hourlyLast24h ?? []).map((h, i) => ({
      key: `${i}-${h.label}`,
      label: h.label,
      requests: h.requests,
      realTotalTokens: h.realTotalTokens,
      totalCostUsd: h.totalCostUsd,
    }));
    chartTitle = t("近 24 小时按小时分布", "Last 24H by hour");
    chartSubtitle =
      bars.length > 0 ? `${bars[0].label} ~ ${bars[bars.length - 1].label}` : "";
  } else if (rangeKey !== "all") {
    const sliced = allTrend.slice(
      -(rangeKey === "last7d" ? 7 : rangeKey === "last14d" ? 14 : 30),
    );
    bars = sliced.map((d) => ({
      key: d.date,
      label: d.date,
      requests: d.requests,
      realTotalTokens: d.realTotalTokens,
      totalCostUsd: d.totalCostUsd,
    }));
    chartTitle = t(
      `每日趋势（近 ${bars.length} 天）`,
      `Daily trend (last ${bars.length}d)`,
    );
    chartSubtitle =
      bars.length > 0 ? `${bars[0].label} ~ ${bars[bars.length - 1].label}` : "";
  }

  const maxBarValue = Math.max(...bars.map((b) => b.realTotalTokens), 1);
  const calendar =
    !appliedFilter && rangeKey === "all" && allTrend.length > 0
      ? buildCalendarWeeks(allTrend)
      : null;

  useEffect(() => {
    if (calendar && heatmapOpen && calScrollRef.current) {
      calScrollRef.current.scrollLeft = calScrollRef.current.scrollWidth;
    }
  }, [Boolean(calendar), heatmapOpen]);

  const selHourlyMax = Math.max(
    ...(activeSelDetail?.hourly.map((h) => h.realTotalTokens) ?? [1]),
    1,
  );

  const cards = metrics
    ? [
        {
          label: t("总成本", "Total cost"),
          value: formatCost(metrics.totalCostUsd),
        },
        {
          label: t("总请求数", "Requests"),
          value: formatReqCount(metrics.requests, locale),
        },
        {
          label: t("真实消耗 Tokens", "Real tokens"),
          value: formatTokenCount(metrics.realTotalTokens, locale),
        },
        {
          label: t("缓存命中率", "Cache hit rate"),
          value: formatPercent(metrics.cacheHitRate),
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
          <h3>
            {t("用量统计", "Usage statistics")}
            {appliedFilter ? (
              <span className="analyticsUsageFilterBadge">
                {appliedFilter.startDate === appliedFilter.endDate
                  ? appliedFilter.startDate
                  : `${appliedFilter.startDate} ~ ${appliedFilter.endDate}`}
                <button
                  type="button"
                  onClick={() => onApplyFilter?.(null)}
                  aria-label={t("清除筛选", "Clear filter")}
                >
                  ×
                </button>
              </span>
            ) : null}
          </h3>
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
          <div className="modeGroup" role="group" aria-label={t("时间范围", "Time range")}>
            {RANGES.map((r) => (
              <button
                key={r.key}
                type="button"
                className={!appliedFilter && rangeKey === r.key ? "primary" : "ghost"}
                onClick={() => {
                  onApplyFilter?.(null);
                  setRangeKey(r.key);
                }}
                aria-pressed={!appliedFilter && rangeKey === r.key}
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
      {snapshot?.ccSwitchSyncWarning ? (
        <p className="analyticsNoResults analyticsUsageEmpty" role="alert">{snapshot.ccSwitchSyncWarning}</p>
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

          {calendar ? (
            <div className="analyticsUsageCalendar">
              <div className="analyticsUsageTrendHead">
                <div>
                  <span style={{ fontWeight: 600, color: "var(--ink)", fontSize: 13 }}>
                    {t("用量热力图", "Usage heatmap")}
                  </span>
                  <div className="analyticsUsageCalSummary">
                    <strong>
                      {calendar.startDate} – {calendar.endDate}
                    </strong>
                    <span>
                      {formatTokenCount(snapshot?.ranges?.allTime.realTotalTokens ?? 0, locale)}{" "}
                      Token ·{" "}
                      {formatReqCount(snapshot?.ranges?.allTime.requests ?? 0, locale)}{" "}
                      {t("次请求", "req")} ·{" "}
                      {formatCost(snapshot?.ranges?.allTime.totalCostUsd ?? 0)}
                    </span>
                  </div>
                </div>
                <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
                  <small>{t("按住 Shift 点击可选择连续日期", "Shift+Click to select range")}</small>
                  <button
                    type="button"
                    className="ghost"
                    style={{ minHeight: 24, padding: "2px 8px", fontSize: 11 }}
                    onClick={() => setHeatmapOpen((v) => !v)}
                  >
                    {heatmapOpen ? t("收起", "Hide") : t("展开", "Show")}
                  </button>
                </div>
              </div>
              {heatmapOpen ? (
                <div className="analyticsUsageCalWrap">
                  {hoverCell ? (
                    <div
                      className="analyticsUsageCalPopover"
                      style={{
                        left:
                          hoverCell.x + 215 > hoverCell.w
                            ? Math.max(8, hoverCell.x - 204)
                            : hoverCell.x + 18,
                        top: Math.max(4, Math.min(hoverCell.y - 12, 56)),
                      }}
                    >
                      <strong>{formatFullDateZh(hoverCell.cell.date, zh)}</strong>
                      <div>
                        <span>Tokens</span>
                        <b>{formatTokenCount(hoverCell.cell.realTotalTokens, locale)}</b>
                      </div>
                      <div>
                        <span>{t("请求", "Requests")}</span>
                        <b>{formatReqCount(hoverCell.cell.requests, locale)}</b>
                      </div>
                      <div>
                        <span>{t("成本", "Cost")}</span>
                        <b>{formatCost(hoverCell.cell.totalCostUsd)}</b>
                      </div>
                    </div>
                  ) : null}
                  <div className="analyticsUsageCalBody">
                    <div className="analyticsUsageCalWeekdays">
                      <span>{t("周一", "Mon")}</span>
                      <span>{t("周三", "Wed")}</span>
                      <span>{t("周五", "Fri")}</span>
                      <span>{t("周日", "Sun")}</span>
                    </div>
                    <div className="analyticsUsageCalScroll" ref={calScrollRef}>
                      <div className="analyticsUsageCalMonths">
                        {calendar.weeks.map((_, idx) => {
                          const m = calendar.monthLabels.find((x) => x.weekIdx === idx);
                          return <span key={idx}>{m ? m.label : ""}</span>;
                        })}
                      </div>
                      <div
                        className="analyticsUsageCalGrid"
                        onMouseLeave={() => setHoverCell(null)}
                      >
                        {calendar.weeks.map((week, wIdx) => (
                          <div key={wIdx} className="analyticsUsageCalCol">
                            {week.map((cell) => {
                              const isSelected = Boolean(
                                rangeLo &&
                                  rangeHi &&
                                  cell.date >= rangeLo &&
                                  cell.date <= rangeHi,
                              );
                              return (
                                <button
                                  key={cell.date}
                                  type="button"
                                  className={`analyticsUsageCalCell lvl-${cell.level}${isSelected ? " is-selected" : ""}`}
                                  aria-label={cell.date}
                                  onMouseEnter={(e) => {
                                    const wrap = e.currentTarget.closest(
                                      ".analyticsUsageCalWrap",
                                    ) as HTMLElement | null;
                                    if (!wrap) return;
                                    const wr = wrap.getBoundingClientRect();
                                    const cr = e.currentTarget.getBoundingClientRect();
                                    setHoverCell({
                                      cell,
                                      x: cr.left - wr.left,
                                      y: cr.top - wr.top,
                                      w: wr.width,
                                    });
                                  }}
                                  onClick={(e) => {
                                    if (e.shiftKey && selStart) {
                                      setSelEnd(cell.date);
                                    } else {
                                      setSelStart(cell.date);
                                      setSelEnd(null);
                                    }
                                  }}
                                />
                              );
                            })}
                          </div>
                        ))}
                      </div>
                    </div>
                  </div>
                  <div className="analyticsUsageCalFooter">
                    <small className="analyticsUsageCalLegend">
                      <span>{t("少", "Less")}</span>
                      <i className="lvl-0" />
                      <i className="lvl-1" />
                      <i className="lvl-2" />
                      <i className="lvl-3" />
                      <i className="lvl-4" />
                      <span>{t("多", "More")}</span>
                    </small>
                  </div>

                  {rangeLo && rangeHi && activeSelDetail ? (
                    <div className="analyticsUsageDayDetail">
                      <div className="analyticsUsageDayDetailHead">
                        <strong>
                          {rangeLo === rangeHi
                            ? formatFullDateZh(rangeLo, zh)
                            : `${rangeLo} ~ ${rangeHi}`}
                        </strong>
                        <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
                          {onApplyFilter ? (
                            <button
                              type="button"
                              className="ghost"
                              style={{ minHeight: 28, padding: "4px 10px", fontSize: 12 }}
                              onClick={() =>
                                onApplyFilter({
                                  startDate: rangeLo,
                                  endDate: rangeHi,
                                })
                              }
                            >
                              {t("应用到主筛选", "Apply to main filter")}
                            </button>
                          ) : null}
                          <button
                            type="button"
                            className="ghost"
                            style={{ minHeight: 28, padding: "4px 8px", fontSize: 13 }}
                            aria-label={t("关闭", "Close")}
                            onClick={() => {
                              setSelStart(null);
                              setSelEnd(null);
                            }}
                          >
                            ×
                          </button>
                        </div>
                      </div>
                      <div className="analyticsUsageDayStats">
                        <div>
                          <span>Tokens</span>
                          <strong style={{ color: "#c2511b" }}>
                            {formatTokenCount(activeSelDetail.metrics.realTotalTokens, locale)}
                          </strong>
                        </div>
                        <div>
                          <span>{t("请求数", "Requests")}</span>
                          <strong>{formatReqCount(activeSelDetail.metrics.requests, locale)}</strong>
                        </div>
                        <div>
                          <span>{t("成本", "Cost")}</span>
                          <strong>{formatCost(activeSelDetail.metrics.totalCostUsd)}</strong>
                        </div>
                        <div>
                          <span>{t("缓存命中率", "Cache hit")}</span>
                          <strong>{formatPercent(activeSelDetail.metrics.cacheHitRate)}</strong>
                        </div>
                      </div>
                      {activeSelDetail.hourly.some((h) => h.requests > 0) ? (
                        <div className="analyticsUsageDayHourly">
                          <div className="analyticsUsageTrendHead">
                            <span>Tokens · {t("按小时", "By hour")}</span>
                            <small>00:00 ~ 23:00</small>
                          </div>
                          <div
                            className="analyticsUsageBarWrap"
                            onMouseLeave={() => setHoverDayBar(null)}
                          >
                            {hoverDayBar ? (
                              <div
                                className="analyticsUsageCalPopover"
                                style={{
                                  left:
                                    hoverDayBar.x + 215 > hoverDayBar.w
                                      ? Math.max(8, hoverDayBar.x - 204)
                                      : hoverDayBar.x + 14,
                                  top: Math.max(4, Math.min(hoverDayBar.y - 10, 24)),
                                }}
                              >
                                <strong>{`${rangeLo} ${hoverDayBar.point.label}`}</strong>
                                <div>
                                  <span>
                                    <i className="analyticsUsageDot" /> Tokens
                                  </span>
                                  <b>
                                    {new Intl.NumberFormat(locale).format(
                                      hoverDayBar.point.realTotalTokens,
                                    )}
                                  </b>
                                </div>
                                <div>
                                  <span>{t("请求", "Requests")}</span>
                                  <b>{formatReqCount(hoverDayBar.point.requests, locale)}</b>
                                </div>
                                <div>
                                  <span>{t("成本", "Cost")}</span>
                                  <b>{formatCost(hoverDayBar.point.totalCostUsd)}</b>
                                </div>
                              </div>
                            ) : null}
                            <div className="analyticsUsageTrendBars" style={{ height: 108 }}>
                              {activeSelDetail.hourly.map((h) => {
                                const pct =
                                  h.realTotalTokens > 0
                                    ? Math.max(
                                        4,
                                        Math.round((h.realTotalTokens / selHourlyMax) * 100),
                                      )
                                    : 0;
                                const pt: BarPoint = {
                                  key: h.label,
                                  label: h.label,
                                  requests: h.requests,
                                  realTotalTokens: h.realTotalTokens,
                                  totalCostUsd: h.totalCostUsd,
                                };
                                return (
                                  <div
                                    key={h.label}
                                    className={`analyticsUsageTrendCol${hoverDayBar?.point.key === h.label ? " is-hovered" : ""}`}
                                    onMouseEnter={(e) => {
                                      const wrap = e.currentTarget.closest(
                                        ".analyticsUsageBarWrap",
                                      ) as HTMLElement | null;
                                      if (!wrap) return;
                                      const wr = wrap.getBoundingClientRect();
                                      const cr = e.currentTarget.getBoundingClientRect();
                                      setHoverDayBar({
                                        point: pt,
                                        x: cr.left - wr.left + cr.width / 2,
                                        y: cr.top - wr.top,
                                        w: wr.width,
                                      });
                                    }}
                                  >
                                    {pct > 0 ? <i style={{ height: `${pct}%` }} /> : null}
                                  </div>
                                );
                              })}
                            </div>
                          </div>
                          <div className="analyticsUsageTrendAxis">
                            <span>01:00</span>
                            <span>05:00</span>
                            <span>09:00</span>
                            <span>13:00</span>
                            <span>17:00</span>
                            <span>21:00</span>
                            <span>23:00</span>
                          </div>
                        </div>
                      ) : rangeLo === rangeHi && activeSelDetail.metrics.requests > 0 ? (
                        <div className="analyticsUsageRollupNote">
                          <span>ⓘ</span>
                          <div>
                            <strong>{t("仅保留每日汇总", "Daily summary only")}</strong>
                            <span>
                              {t(
                                "超过 30 天的原始请求已归档为按天汇总，暂不支持按小时曲线；按住 Shift 点击另一天可查看多日趋势。",
                                "Requests older than 30 days are archived as daily summaries; Shift+Click another day to view multi-day trends.",
                              )}
                            </span>
                          </div>
                        </div>
                      ) : null}
                    </div>
                  ) : null}
                </div>
              ) : null}
            </div>
          ) : null}

          {bars.length > 0 ? (
            <div className="analyticsUsageTrend">
              <div className="analyticsUsageTrendHead">
                <span>{chartTitle}</span>
                <small>{chartSubtitle}</small>
              </div>
              <div
                className="analyticsUsageBarWrap"
                onMouseLeave={() => setHoverBar(null)}
              >
                {hoverBar ? (
                  <div
                    className="analyticsUsageCalPopover"
                    style={{
                      left:
                        hoverBar.x + 215 > hoverBar.w
                          ? Math.max(8, hoverBar.x - 204)
                          : hoverBar.x + 14,
                      top: Math.max(4, Math.min(hoverBar.y - 10, 36)),
                    }}
                  >
                    <strong>{hoverBar.point.label}</strong>
                    <div>
                      <span>
                        <i className="analyticsUsageDot" /> Tokens
                      </span>
                      <b>
                        {new Intl.NumberFormat(locale).format(
                          hoverBar.point.realTotalTokens,
                        )}
                      </b>
                    </div>
                    <div>
                      <span>{t("请求", "Requests")}</span>
                      <b>{formatReqCount(hoverBar.point.requests, locale)}</b>
                    </div>
                    <div>
                      <span>{t("成本", "Cost")}</span>
                      <b>{formatCost(hoverBar.point.totalCostUsd)}</b>
                    </div>
                  </div>
                ) : null}
                <div
                  className="analyticsUsageTrendBars"
                  role="img"
                  aria-label={chartTitle}
                >
                  {bars.map((b) => {
                    const val = b.realTotalTokens;
                    const pct =
                      val > 0 ? Math.max(4, Math.round((val / maxBarValue) * 100)) : 0;
                    return (
                      <div
                        key={b.key}
                        className={`analyticsUsageTrendCol${hoverBar?.point.key === b.key ? " is-hovered" : ""}`}
                        onMouseEnter={(e) => {
                          const wrap = e.currentTarget.closest(
                            ".analyticsUsageBarWrap",
                          ) as HTMLElement | null;
                          if (!wrap) return;
                          const wr = wrap.getBoundingClientRect();
                          const cr = e.currentTarget.getBoundingClientRect();
                          setHoverBar({
                            point: b,
                            x: cr.left - wr.left + cr.width / 2,
                            y: cr.top - wr.top,
                            w: wr.width,
                          });
                        }}
                      >
                        {pct > 0 ? <i style={{ height: `${pct}%` }} /> : null}
                      </div>
                    );
                  })}
                </div>
              </div>
              {bars.length <= 24 && (rangeKey === "today" || rangeKey === "last24h" || (appliedFilter && appliedFilter.startDate === appliedFilter.endDate)) ? (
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
        </>
      ) : !error ? (
        <p className="analyticsNoResults analyticsUsageEmpty">
          {t("暂无本地 Token 用量", "No local token usage yet")}
        </p>
      ) : null}
    </section>
  );
}
