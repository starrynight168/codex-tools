import type { useI18n } from "../../i18n/I18nProvider";
import type {
  CodexCostAnalyticsSnapshot,
  CodexCostAnalyticsProgress,
  CodexSessionCostBreakdown,
  CodexTokenUsageSnapshot,
} from "../../types/app";

export type AnalyticsPanelProps = {
  analytics: CodexCostAnalyticsSnapshot | null;
  error: string | null;
  loading: boolean;
  exporting: "csv" | "json" | null;
  progress: CodexCostAnalyticsProgress | null;
  weeklyBudgetUsd: number | null;
  savingSettings: boolean;
  /** cc-switch 口径的本地 Token 用量快照（与成本分析同页展示）。 */
  tokenUsage?: CodexTokenUsageSnapshot | null;
  tokenUsageError?: string | null;
  onRefresh?: () => void;
  onExport: (format: "csv" | "json") => void;
  onDeleteSession: (session: CodexSessionCostBreakdown) => Promise<void> | void;
  onUpdateWeeklyBudget: (value: number | null) => Promise<void>;
};

export type AnalyticsCopy = ReturnType<typeof useI18n>["copy"]["analytics"];
