import {
  Activity,
  ArrowUpRight,
  CheckCircle2,
  DollarSign,
  Layers,
  Plus,
  ShieldCheck,
  Sparkles,
  Target,
  TrendingDown,
} from 'lucide-react';
import {
  Bar,
  BarChart,
  CartesianGrid,
  Cell,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from 'recharts';
import { InfoTooltip } from '../components/InfoTooltip';
import type {
  DatasetView,
  ModelComparisonRow,
  RecommendationResult,
  RunView,
} from '../types/nasiko';

interface OverviewScreenProps {
  dataset: DatasetView;
  run: RunView;
  models: ModelComparisonRow[];
  recommendation: RecommendationResult;
  onNavigate: (tab: 'comparison' | 'explorer' | 'recommendation' | 'safety') => void;
  onNewEvaluation: () => void;
}

export function OverviewScreen({
  dataset,
  run,
  models,
  recommendation,
  onNavigate,
  onNewEvaluation,
}: OverviewScreenProps) {
  const totalTasks = dataset.tasks.length;
  const totalExpenditure = models.reduce((sum, m) => sum + m.totalCostUsd, 0);
  const doneResults = run.results.filter((r) => r.status === 'done');
  const totalResolved = doneResults.filter((r) => r.resolved === true).length;
  const overallSuccessRate =
    doneResults.length > 0 ? (totalResolved / doneResults.length) * 100 : 0;
  const avgCostPerResolved = totalResolved > 0 ? totalExpenditure / totalResolved : null;

  const rec = recommendation.recommendedModel;
  const ctrl = recommendation.controlModel;
  const savingsPct = rec?.savingVsControlPct ?? 0;

  const chartData = models.map((m) => ({
    name: m.modelName,
    resolvedPct: Number((m.resolvedRate * 100).toFixed(1)),
    costUsd: Number(m.totalCostUsd.toFixed(2)),
    isRecommended: rec?.modelId === m.modelId,
  }));

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 24 }}>
      <div className="page-header">
        <div>
          <h1 className="page-title">Overview Dashboard</h1>
          <p className="page-subtitle">
            Replay evaluation summary across {dataset.repos.length} repositories and{' '}
            {run.attempts} graded attempts.
          </p>
        </div>
        <div style={{ display: 'flex', gap: 10, flexWrap: 'wrap' }}>
          <button className="btn-secondary" onClick={() => onNavigate('safety')}>
            <ShieldCheck size={15} />
            Safety Gate
          </button>
          <button className="btn-primary" onClick={onNewEvaluation}>
            <Plus size={15} />
            New Evaluation
          </button>
        </div>
      </div>

      {/* 6 Required KPI Cards */}
      <div className="kpi-grid-6">
        <div className="kpi-card">
          <div className="kpi-label">
            <span className="kpi-label-left">
              Total Evaluated Tasks
              <InfoTooltip text="Number of verified coding tasks from your repositories replayed across models." />
            </span>
            <Layers size={15} />
          </div>
          <div className="kpi-value">{totalTasks}</div>
          <div className="kpi-foot">{run.attempts} graded model attempts</div>
        </div>

        <div className="kpi-card">
          <div className="kpi-label">
            <span className="kpi-label-left">
              Total Evaluation Cost
              <InfoTooltip text="Exact USD spent across all evaluation runs, metered by Nasiko's LLM Router trace_usage." />
            </span>
            <DollarSign size={15} />
          </div>
          <div className="kpi-value">${totalExpenditure.toFixed(2)}</div>
          <div className="kpi-foot">Router-verified expenditure</div>
        </div>

        <div className="kpi-card">
          <div className="kpi-label">
            <span className="kpi-label-left">
              Potential Cost Savings
              <InfoTooltip text="Percentage reduction in AI spend if you switch from your expensive baseline model to the recommended candidate." />
            </span>
            <TrendingDown size={15} color="#065f46" />
          </div>
          <div className="kpi-value" style={{ color: '#065f46' }}>
            {savingsPct > 0 ? `${savingsPct.toFixed(0)}%` : '—'}
          </div>
          <div className="kpi-foot">
            {ctrl && rec
              ? `~$${recommendation.projectedMonthlySavingsUsd.toFixed(0)}/mo est. vs ${ctrl.modelName}`
              : 'Requires eligible candidate'}
          </div>
        </div>

        <div className="kpi-card">
          <div className="kpi-label">
            <span className="kpi-label-left">
              Recommended Model
              <InfoTooltip text="The lowest-cost model that preserves baseline accuracy with sufficient statistical sample size." />
            </span>
            <Sparkles size={15} />
          </div>
          <div className="kpi-value" style={{ fontSize: 19, paddingTop: 4 }}>
            <span className="mono">{rec ? rec.modelName : 'No safe switch'}</span>
          </div>
          <div className="kpi-foot">
            {rec
              ? `${(rec.resolvedRate * 100).toFixed(1)}% resolved · $${rec.costPerTaskUsd.toFixed(3)}/task`
              : 'Insufficient verified evidence'}
          </div>
        </div>

        <div className="kpi-card">
          <div className="kpi-label">
            <span className="kpi-label-left">
              Resolved Rate
              <InfoTooltip text="Share of attempts where the AI patch fixed all FAIL_TO_PASS tests without breaking any PASS_TO_PASS tests." />
            </span>
            <Activity size={15} />
          </div>
          <div className="kpi-value">{overallSuccessRate.toFixed(1)}%</div>
          <div className="kpi-foot">
            {totalResolved} of {doneResults.length} attempts passed
          </div>
        </div>

        <div className="kpi-card">
          <div className="kpi-label">
            <span className="kpi-label-left">
              Cost / Resolved Task
              <InfoTooltip text="Total router spend divided by the number of tasks actually solved—reveals the true cost of working code." />
            </span>
            <Target size={15} />
          </div>
          <div className="kpi-value">
            {avgCostPerResolved !== null ? `$${avgCostPerResolved.toFixed(3)}` : '—'}
          </div>
          <div className="kpi-foot">
            {rec && rec.costPerResolvedUsd !== null
              ? `${rec.modelName}: $${rec.costPerResolvedUsd.toFixed(3)}/solved`
              : 'Across all evaluated models'}
          </div>
        </div>
      </div>

      {/* Clear Plain-Language Recommendation Card */}
      <div
        className="card-subtle"
        style={{
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'space-between',
          flexWrap: 'wrap',
          gap: 16,
          borderColor: rec ? 'var(--green-border)' : 'var(--amber-border)',
          background: rec ? 'var(--green-bg)' : 'var(--amber-bg)',
        }}
      >
        <div style={{ display: 'flex', alignItems: 'flex-start', gap: 14, flex: '1 1 440px' }}>
          <div style={{ marginTop: 2 }}>
            <CheckCircle2 size={20} color={rec ? '#065f46' : '#92400e'} />
          </div>
          <div>
            <div style={{ fontWeight: 700, fontSize: 14.5, color: rec ? '#065f46' : '#92400e' }}>
              Is a cheaper model suitable for your work?
            </div>
            <div style={{ fontSize: 13.5, color: '#09090b', marginTop: 4 }}>
              {recommendation.summaryText}
            </div>
          </div>
        </div>
        <div style={{ display: 'flex', gap: 8 }}>
          <button className="btn-secondary" onClick={() => onNavigate('recommendation')}>
            Confidence Details
          </button>
          <button className="btn-primary" onClick={() => onNavigate('safety')}>
            Inspect Safety Gate
          </button>
        </div>
      </div>

      {/* Charts Row */}
      <div className="grid-2">
        <div className="card">
          <div className="card-header">
            <div>
              <h2 className="card-title">Resolved Rate by Model (%)</h2>
              <p className="card-desc">
                SWE-bench grading: all FAIL_TO_PASS &amp; PASS_TO_PASS tests must pass
              </p>
            </div>
            <button className="btn-secondary" onClick={() => onNavigate('comparison')}>
              Compare <ArrowUpRight size={14} />
            </button>
          </div>
          <div style={{ width: '100%', height: 260 }}>
            <ResponsiveContainer width="100%" height="100%">
              <BarChart data={chartData} margin={{ top: 10, right: 16, left: -12, bottom: 0 }}>
                <CartesianGrid strokeDasharray="3 3" stroke="#f4f4f5" vertical={false} />
                <XAxis dataKey="name" tick={{ fontSize: 12, fill: '#52525b' }} axisLine={{ stroke: '#e4e4e7' }} tickLine={false} />
                <YAxis domain={[0, 100]} tick={{ fontSize: 12, fill: '#71717a' }} axisLine={false} tickLine={false} unit="%" />
                <Tooltip
                  cursor={{ fill: '#fafafa' }}
                  contentStyle={{
                    borderRadius: 8,
                    border: '1px solid #e4e4e7',
                    fontSize: 12,
                    boxShadow: '0 4px 12px rgba(0,0,0,0.06)',
                  }}
                />
                <Bar dataKey="resolvedPct" name="Resolved Rate (%)" radius={[6, 6, 0, 0]} maxBarSize={52}>
                  {chartData.map((entry, index) => (
                    <Cell
                      key={`cell-${index}`}
                      fill={entry.isRecommended ? '#09090b' : '#a1a1aa'}
                    />
                  ))}
                </Bar>
              </BarChart>
            </ResponsiveContainer>
          </div>
        </div>

        <div className="card">
          <div className="card-header">
            <div>
              <h2 className="card-title">Actual Router Cost by Model ($)</h2>
              <p className="card-desc">Total USD recorded by Nasiko LLM Router</p>
            </div>
            <button className="btn-secondary" onClick={() => onNavigate('explorer')}>
              View Tasks <ArrowUpRight size={14} />
            </button>
          </div>
          <div style={{ width: '100%', height: 260 }}>
            <ResponsiveContainer width="100%" height="100%">
              <BarChart data={chartData} margin={{ top: 10, right: 16, left: -12, bottom: 0 }}>
                <CartesianGrid strokeDasharray="3 3" stroke="#f4f4f5" vertical={false} />
                <XAxis dataKey="name" tick={{ fontSize: 12, fill: '#52525b' }} axisLine={{ stroke: '#e4e4e7' }} tickLine={false} />
                <YAxis tick={{ fontSize: 12, fill: '#71717a' }} axisLine={false} tickLine={false} unit="$" />
                <Tooltip
                  cursor={{ fill: '#fafafa' }}
                  contentStyle={{
                    borderRadius: 8,
                    border: '1px solid #e4e4e7',
                    fontSize: 12,
                    boxShadow: '0 4px 12px rgba(0,0,0,0.06)',
                  }}
                />
                <Bar dataKey="costUsd" name="Router Cost ($)" radius={[6, 6, 0, 0]} maxBarSize={52}>
                  {chartData.map((entry, index) => (
                    <Cell
                      key={`cost-${index}`}
                      fill={entry.isRecommended ? '#065f46' : '#d4d4d8'}
                    />
                  ))}
                </Bar>
              </BarChart>
            </ResponsiveContainer>
          </div>
        </div>
      </div>
    </div>
  );
}
