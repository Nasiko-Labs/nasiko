import { Clock, DollarSign, GitCompare, TrendingDown, XCircle } from 'lucide-react';
import {
  CartesianGrid,
  LabelList,
  ResponsiveContainer,
  Scatter,
  ScatterChart,
  Tooltip,
  XAxis,
  YAxis,
  ZAxis,
} from 'recharts';
import { InfoTooltip } from '../components/InfoTooltip';
import type { ModelComparisonRow } from '../types/nasiko';

interface ModelComparisonScreenProps {
  models: ModelComparisonRow[];
}

export function ModelComparisonScreen({ models }: ModelComparisonScreenProps) {
  const scatterData = models.map((m) => ({
    name: m.modelName,
    costPerTask: Number(m.costPerTaskUsd.toFixed(4)),
    resolvedPct: Number((m.resolvedRate * 100).toFixed(1)),
    attempts: m.attempts,
    isControl: m.isControl,
  }));

  const control = models.find((m) => m.isControl);
  const bestCandidate = models
    .filter((m) => !m.isControl && !m.insufficientData)
    .sort((a, b) => b.resolvedRate - a.resolvedRate)[0];

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 24 }}>
      <div className="page-header">
        <div>
          <h1 className="page-title">Model Comparison</h1>
          <p className="page-subtitle">
            Head-to-head cost, speed, failure rates, and statistical confidence across evaluated models.
          </p>
        </div>
        <span className="badge">
          <GitCompare size={13} />
          {models.length} Models Evaluated
        </span>
      </div>

      {/* Cost vs Performance Scatter Chart */}
      <div className="card">
        <div className="card-header">
          <div>
            <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
              <h2 className="card-title">Cost vs. Performance Frontier</h2>
              <InfoTooltip text="Models closer to the top-left achieve higher test pass rates at lower cost per task. Bubble size reflects sample count." />
            </div>
            <p className="card-desc">
              Top-left is optimal: higher resolved rate at lower average cost per task.
            </p>
          </div>
        </div>
        <div style={{ width: '100%', height: 320 }}>
          <ResponsiveContainer width="100%" height="100%">
            <ScatterChart margin={{ top: 20, right: 36, bottom: 16, left: 4 }}>
              <CartesianGrid strokeDasharray="3 3" stroke="#f4f4f5" />
              <XAxis
                type="number"
                dataKey="costPerTask"
                name="Cost per Task"
                unit="$"
                tick={{ fontSize: 12, fill: '#71717a' }}
                axisLine={{ stroke: '#e4e4e7' }}
                tickLine={false}
              />
              <YAxis
                type="number"
                dataKey="resolvedPct"
                name="Resolved Rate"
                unit="%"
                domain={[40, 100]}
                tick={{ fontSize: 12, fill: '#71717a' }}
                axisLine={false}
                tickLine={false}
              />
              <ZAxis type="number" dataKey="attempts" range={[140, 480]} name="Attempts" />
              <Tooltip
                cursor={{ strokeDasharray: '3 3' }}
                contentStyle={{
                  borderRadius: 8,
                  border: '1px solid #e4e4e7',
                  fontSize: 12,
                  boxShadow: '0 4px 12px rgba(0,0,0,0.06)',
                }}
                formatter={(value: unknown, name: unknown) => {
                  if (name === 'Cost per Task') return [`$${Number(value).toFixed(3)}`, 'Avg Cost / Task'];
                  if (name === 'Resolved Rate') return [`${value}%`, 'Resolved Rate'];
                  return [String(value), String(name)];
                }}
              />
              <Scatter name="Models" data={scatterData} fill="#09090b">
                <LabelList dataKey="name" position="top" style={{ fontSize: 11.5, fill: '#09090b', fontWeight: 500 }} />
              </Scatter>
            </ScatterChart>
          </ResponsiveContainer>
        </div>

        {control && bestCandidate && (
          <div
            className="card-subtle"
            style={{ marginTop: 14, padding: '12px 14px', fontSize: 13, color: 'var(--text-secondary)' }}
          >
            <strong>Key takeaway:</strong>{' '}
            <span className="mono" style={{ color: 'var(--text)' }}>{bestCandidate.modelName}</span>{' '}
            reaches {(bestCandidate.resolvedRate * 100).toFixed(1)}% accuracy (vs{' '}
            {(control.resolvedRate * 100).toFixed(1)}% for{' '}
            <span className="mono" style={{ color: 'var(--text)' }}>{control.modelName}</span>) at{' '}
            <strong>${bestCandidate.costPerTaskUsd.toFixed(3)}/task</strong> vs{' '}
            <strong>${control.costPerTaskUsd.toFixed(3)}/task</strong>.
          </div>
        )}
      </div>

      {/* Detailed Comparison Table */}
      <div className="card" style={{ padding: 0, overflow: 'hidden' }}>
        <div style={{ padding: '18px 20px', borderBottom: '1px solid var(--border)' }}>
          <h2 className="card-title">Complete Model Comparison Matrix</h2>
          <p className="card-desc">
            Every cost figure comes directly from Nasiko&apos;s router pricing engine (<span className="mono">trace_usage</span>).
          </p>
        </div>
        <div className="table-wrap">
          <table>
            <thead>
              <tr>
                <th>Model</th>
                <th>
                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                    Resolved Rate
                    <InfoTooltip text="Percentage of graded attempts that passed every test, plus the 95% confidence range." />
                  </span>
                </th>
                <th>
                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                    Router Cost
                    <InfoTooltip text="Actual total USD billed across all attempts for this model via Nasiko's router." />
                  </span>
                </th>
                <th>Avg Cost / Task</th>
                <th>Cost / Resolved Task</th>
                <th>Execution Time</th>
                <th>Failed Tasks</th>
                <th>
                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                    Confidence
                    <InfoTooltip text="Statistical reliability based on sample count (n) and width of the 95% confidence interval." />
                  </span>
                </th>
              </tr>
            </thead>
            <tbody>
              {models.map((m) => (
                <tr key={m.modelId}>
                  <td>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                      <span style={{ fontWeight: 600 }} className="mono">{m.modelName}</span>
                      {m.isControl && <span className="badge badge-dark">Baseline</span>}
                    </div>
                    <div style={{ fontSize: 11.5, color: 'var(--text-muted)' }}>
                      {m.provider} · {m.attempts} attempts
                    </div>
                  </td>
                  <td>
                    <div style={{ fontWeight: 600 }}>
                      {(m.resolvedRate * 100).toFixed(1)}%
                    </div>
                    <div style={{ fontSize: 11.5, color: 'var(--text-muted)' }}>
                      95% CI: [{(m.low95 * 100).toFixed(0)}%–{(m.high95 * 100).toFixed(0)}%]
                    </div>
                  </td>
                  <td>
                    <span className="mono" style={{ fontWeight: 600 }}>
                      ${m.totalCostUsd.toFixed(2)}
                    </span>
                    {m.savingVsControlPct !== null && (
                      <div style={{ marginTop: 2 }}>
                        <span className="badge badge-green">
                          <TrendingDown size={11} /> {m.savingVsControlPct.toFixed(0)}% saved
                        </span>
                      </div>
                    )}
                  </td>
                  <td>
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 3 }}>
                      <DollarSign size={12} color="#71717a" />
                      {m.costPerTaskUsd.toFixed(3)}
                    </span>
                  </td>
                  <td>
                    <span style={{ fontWeight: 600 }}>
                      {m.costPerResolvedUsd !== null
                        ? `$${m.costPerResolvedUsd.toFixed(3)}`
                        : '—'}
                    </span>
                  </td>
                  <td>
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                      <Clock size={13} color="#71717a" />
                      {m.avgExecutionTimeSec.toFixed(1)}s
                    </span>
                  </td>
                  <td>
                    <span className="badge badge-red">
                      <XCircle size={11} />
                      {m.failedCount} failed
                    </span>
                  </td>
                  <td>
                    {m.confidenceLabel === 'high' && (
                      <span className="badge badge-green">High (n={m.attempts})</span>
                    )}
                    {m.confidenceLabel === 'moderate' && (
                      <span className="badge badge-blue">Moderate (n={m.attempts})</span>
                    )}
                    {m.confidenceLabel === 'low' && (
                      <span className="badge badge-amber">Low (n={m.attempts})</span>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </div>
    </div>
  );
}
