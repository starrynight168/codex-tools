import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { PageFrame } from "./ui/PageFrame";
import { ClassicAnalyticsHeader } from "./classic/ClassicAnalyticsHeader";
import { useI18n } from "../i18n/I18nProvider";
import { SectionTabs } from "./ui/SectionTabs";
import { UsageMetricsPanel, type DateRangeFilter } from "./analytics/UsageMetricsPanel";
import { RequestLogsTable } from "./analytics/RequestLogsTable";
import { ModelBreakdownTable } from "./analytics/ModelBreakdownTable";
import type { CcSwitchImportResult, CodexModelUsage } from "../types/app";
import {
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
  const [importingCcSwitch, setImportingCcSwitch] = useState(false);
  const [ccImportNotice, setCcImportNotice] = useState<{
    tone: "ok" | "danger";
    title: string;
    detail: string;
  } | null>(null);
  const zh = (locale ?? "").toLowerCase().startsWith("zh");

  const handleImportCcSwitch = async () => {
    if (importingCcSwitch) {
      return;
    }
    setImportingCcSwitch(true);
    setCcImportNotice(null);
    try {
      const result = await invoke<CcSwitchImportResult>("import_cc_switch_usage");
      const baseText = result.alreadyUpToDate
        ? zh
          ? "cc-switch 历史数据已是最新，无需重复导入。"
          : "cc-switch history is already up to date."
        : zh
          ? `已导入 ${result.importedEvents} 条请求明细、${result.importedRollups} 条日汇总。`
          : `Imported ${result.importedEvents} events and ${result.importedRollups} daily rollups.`;
      const detail = result.warning ? `${baseText} ${result.warning}` : baseText;
      setCcImportNotice({
        tone: "ok",
        title: zh ? "cc-switch 导入完成" : "cc-switch import complete",
        detail,
      });
      onRefresh?.();
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      setCcImportNotice({
        tone: "danger",
        title: zh ? "cc-switch 导入失败" : "cc-switch import failed",
        detail: message,
      });
    } finally {
      setImportingCcSwitch(false);
    }
  };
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
          importingCcSwitch={importingCcSwitch}
          exporting={exporting}
          onImportCcSwitch={() => void handleImportCcSwitch()}
          onRefresh={onRefresh}
          onExport={onExport}
        />
        {ccImportNotice ? (
          <div
            className={`analyticsNotice tone-${ccImportNotice.tone}`}
            role={ccImportNotice.tone === "danger" ? "alert" : "status"}
          >
            <strong>{ccImportNotice.title}</strong>
            <span>{ccImportNotice.detail}</span>
          </div>
        ) : null}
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
                  key={
                    appliedDateFilter
                      ? `${appliedDateFilter.startDate}-${appliedDateFilter.endDate}`
                      : "all"
                  }
                  locale={locale}
                  refreshKey={tokenUsage?.updatedAt}
                  dateFilter={appliedDateFilter}
                  updatedAt={tokenUsage?.updatedAt ?? analytics?.updatedAt}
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
      </div>
    </PageFrame>
  );
}
