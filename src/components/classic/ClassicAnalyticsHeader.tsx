import { ActionMenu } from "../ui/ActionMenu";
import { useI18n } from "../../i18n/I18nProvider";
import { getPageLayoutCopy } from "../../i18n/pageLayoutCopy";
import { PageHeader } from "../ui/PageFrame";
import type { AnalyticsCopy } from "../analytics/types";
export function ClassicAnalyticsHeader({
  text,
  loading,
  importingCcSwitch = false,
  exporting,
  onImportCcSwitch,
  onRefresh,
  onExport,
}: {
  text: AnalyticsCopy;
  loading: boolean;
  importingCcSwitch?: boolean;
  exporting: "csv" | "json" | null;
  onImportCcSwitch?: () => void;
  onRefresh?: () => void;
  onExport: (format: "csv" | "json") => void;
}) {
  const { locale } = useI18n();
  const layout = getPageLayoutCopy(locale);
  const zh = (locale ?? "").toLowerCase().startsWith("zh");
  return (
    <PageHeader title={text.title} actions={<>
        {onImportCcSwitch ? (
          <button
            type="button"
            className="ghost"
            disabled={loading || importingCcSwitch}
            onClick={onImportCcSwitch}
          >
            {importingCcSwitch
              ? zh ? "导入中..." : "Importing..."
              : zh ? "导入 cc-switch" : "Import cc-switch"}
          </button>
        ) : null}
        {onRefresh ? (
          <button
            type="button"
            className="ghost"
            disabled={loading || importingCcSwitch}
            onClick={onRefresh}
          >
            {text.refresh}
          </button>
        ) : null}
        <ActionMenu label={layout.export} triggerLabel={exporting ? text.exporting : layout.export} disabled={exporting !== null}
          items={[{label: text.exportCsv, action: () => onExport("csv")}, {label: text.exportJson, action: () => onExport("json")}]} />
      </>} />
  );
}
