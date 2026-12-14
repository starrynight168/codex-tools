import { useState } from "react";
import { PageFrame } from "./ui/PageFrame";
import { ClassicAnalyticsHeader } from "./classic/ClassicAnalyticsHeader";
import { useI18n } from "../i18n/I18nProvider";
import { SectionTabs } from "./ui/SectionTabs";
import { UsageMetricsPanel, type DateRangeFilter } from "./analytics/UsageMetricsPanel";
import { RequestLogsTable } from "./analytics/RequestLogsTable";
import { ModelBreakdownTable } from "./analytics/ModelBreakdownTable";
import type { CodexModelUsage } from "../types/app";
import {
  formatDateTime,
  formatNumber,
  progressStageLabel,
} from "./analytics/formatting";
import type { AnalyticsPanelProps } from "./analytics/types";

export function AnalyticsPanel({
  analytics,
  error,
  loading,
  exporting,
  progress,
  tokenUsage,
  tokenUsageError,
  onExport,
  onRefresh,
}: AnalyticsPanelProps) {
  const { copy, locale } = useI18n();
  const text = copy.analytics;
  const [appliedDateFilter, setAppliedDateFilter] =
    useState<DateRangeFilter>(null);
  const [activeModels, setActiveModels] = useState<CodexModelUsage[]>([]);
  const percent = Math.max(
    0,
    Math.min(100, Math.round(progress?.percent ?? (loading ? 6 : 0))),
  );

  return (
    <PageFrame kind="analysis" className="analyticsPage classicAnalyticsPage">
      <div className="analyticsShell">
        <ClassicAnalyticsHeader
          text={text}
          loading={loading}
          exporting={exporting}
          onRefresh={onRefresh}
          onExport={onExport}
        />
        {error ? (
          <div className="analyticsNotice tone-danger" role="alert">
            <strong>{text.errorTitle}</strong>
            <span>{error}</span>
          </div>
        ) : null}
        {loading || progress ? (
          <div className="analyticsProgress" aria-live="polite">
            <div>
              <strong>{progressStageLabel(progress, text)}</strong>
              <span>
                {progress && progress.totalFiles > 0
                  ? `${formatNumber(progress.processedFiles, locale)} / ${formatNumber(progress.totalFiles, locale)} ${text.sourceFiles}`
                  : text.loadingDescription}
              </span>
            </div>
            <div className="analyticsProgressMeter" aria-label={`${percent}%`}>
              <i style={{ width: `${percent}%` }} />
            </div>
            <b>{percent}%</b>
            {progress?.currentPath ? (
              <code title={progress.currentPath}>{progress.currentPath}</code>
            ) : null}
          </div>
        ) : null}
        <UsageMetricsPanel
          snapshot={tokenUsage ?? null}
          error={tokenUsageError ?? null}
          locale={locale}
          appliedFilter={appliedDateFilter}
          onApplyFilter={setAppliedDateFilter}
          onModelsChange={setActiveModels}
        />
        <SectionTabs
          label={text.title}
          initial="requestLogs"
          sections={[
            {
              id: "requestLogs",
              label: (locale ?? "").toLowerCase().startsWith("zh")
                ? "请求日志"
                : "Request logs",
              count:
                tokenUsage?.eventLogCount ??
                tokenUsage?.ranges?.allTime.requests,
              content: (
                <RequestLogsTable
                  locale={locale}
                  refreshKey={tokenUsage?.updatedAt}
                  dateFilter={appliedDateFilter}
                />
              ),
            },
            {
              id: "modelBreakdown",
              label: (locale ?? "").toLowerCase().startsWith("zh")
                ? "模型"
                : "Models",
              count: activeModels.length,
              content: (
                <ModelBreakdownTable models={activeModels} locale={locale} />
              ),
            },
          ]}
        />
        {!loading && (!analytics || analytics.eventCount === 0) ? (
          <p className="analyticsNoResults">{text.emptyDescription}</p>
        ) : null}
        {analytics ? (
          <footer className="analyticsFoot">
            <span>
              {text.updated}: {formatDateTime(analytics.updatedAt, locale)}
            </span>
            <span>
              {text.sourceFiles}: {analytics.sourcePathCount}
            </span>
            {analytics.failedPathCount > 0 ? (
              <span>
                {text.failedSources}: {analytics.failedPathCount}
              </span>
            ) : null}
            {analytics.unresolvedForkCount > 0 ? (
              <span>
                {text.unresolvedForks}: {analytics.unresolvedForkCount}
              </span>
            ) : null}
            {analytics.unresolvedUsageEventCount > 0 ? (
              <span>
                {text.usageAnomalies}: {analytics.unresolvedUsageEventCount}
              </span>
            ) : null}
            <span title={analytics.pricingSource}>{text.pricingEstimate}</span>
          </footer>
        ) : null}
      </div>
    </PageFrame>
  );
}
