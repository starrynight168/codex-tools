import type { CodexModelUsage } from "../../types/app";
import { formatTokenCount } from "../../utils/usage";

export function ModelBreakdownTable({
  models,
  locale,
}: {
  models: CodexModelUsage[];
  locale: string;
}) {
  const zh = (locale ?? "").toLowerCase().startsWith("zh");
  const t = (z: string, e: string) => (zh ? z : e);
  const sorted = [...models].sort((a, b) => b.requests - a.requests);

  return (
    <section className="analyticsBlock">
      {sorted.length > 0 ? (
        <div className="analyticsTableWrap">
          <table className="analyticsTable analyticsUsageTable">
            <thead>
              <tr>
                <th>{t("模型", "Model")}</th>
                <th className="num">{t("请求数 ↓", "Requests ↓")}</th>
                <th className="num">{t("成本", "Cost")}</th>
                <th className="num">Tokens</th>
                <th className="num">{t("命中率", "Cache hit")}</th>
                <th className="num">{t("成功率", "Success")}</th>
                <th className="num">{t("速度", "Speed")}</th>
                <th className="num">{t("首字", "TTFT")}</th>
              </tr>
            </thead>
            <tbody>
              {sorted.map((m) => (
                <tr key={m.model}>
                  <td>
                    <strong>{m.model}</strong>
                  </td>
                  <td className="num">
                    {new Intl.NumberFormat(locale).format(m.requests)}
                  </td>
                  <td className="num">
                    <strong>${m.totalCostUsd.toFixed(2)}</strong>
                  </td>
                  <td className="num">
                    {formatTokenCount(m.realTotalTokens, locale)}
                  </td>
                  <td className="num">{`${(m.cacheHitRate * 100).toFixed(1)}%`}</td>
                  <td className="num">100%</td>
                  <td className="num">
                    {m.avgTokPerSec && m.avgTokPerSec > 0
                      ? `≈ ${Math.round(m.avgTokPerSec)} tok/s`
                      : "—"}
                  </td>
                  <td className="num">
                    {m.avgFirstTokenMs && m.avgFirstTokenMs > 0
                      ? `≈ ${(m.avgFirstTokenMs / 1000).toFixed(1)}s`
                      : "—"}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      ) : (
        <p className="analyticsNoResults">
          {t("该时间范围暂无模型用量", "No model usage in this range")}
        </p>
      )}
    </section>
  );
}
