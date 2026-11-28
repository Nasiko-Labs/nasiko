import { AlertTriangle, CheckCircle2, Info, Sparkles, TrendingDown } from 'lucide-react';
import { MIN_RECOMMENDED_SAMPLES } from '../services/analytics';
import type { RecommendationResult } from '../types/nasiko';

interface SmartRecommendationScreenProps {
  recommendation: RecommendationResult;
  onOpenSafetyGate: () => void;
}

export function SmartRecommendationScreen({
  recommendation,
  onOpenSafetyGate,
}: SmartRecommendationScreenProps) {
  const { recommendedModel, controlModel, confidenceLevel, confidenceScorePct, warnings, candidates } =
    recommendation;

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 24 }}>
      <div className="page-header">
        <div>
          <h1 className="page-title">Smart Recommendation</h1>
          <p className="page-subtitle">
            Statistically grounded model selection balancing router cost savings against verified SWE-bench pass rates.
          </p>
        </div>
        <button className="btn-primary" onClick={onOpenSafetyGate}>
          Verify in Safety Gate
        </button>
      </div>

      {/* Primary Recommendation Hero Card */}
      <div className="card" style={{ borderColor: '#09090b', borderWidth: 1.5 }}>
        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'flex-start', flexWrap: 'wrap', gap: 16 }}>
          <div style={{ display: 'flex', gap: 14, alignItems: 'flex-start' }}>
            <div className="brand-icon" style={{ width: 42, height: 42 }}>
              <Sparkles size={20} />
            </div>
            <div>
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                <span className="badge badge-dark">Optimal Cost-Performance Pick</span>
                <span
                  className={`badge ${
                    confidenceLevel === 'high'
                      ? 'badge-green'
                      : confidenceLevel === 'moderate'
                        ? 'badge-blue'
                        : 'badge-amber'
                  }`}
                >
                  {confidenceLevel.toUpperCase()} CONFIDENCE ({confidenceScorePct}%)
                </span>
              </div>
              <h2 style={{ margin: '10px 0 4px', fontSize: 22, letterSpacing: '-0.02em' }} className="mono">
                {recommendedModel ? recommendedModel.modelName : 'No Safe Recommendation Available'}
              </h2>
              <p style={{ margin: 0, color: 'var(--text-secondary)', fontSize: 13.5 }}>
                {recommendedModel && controlModel ? (
                  <>
                    Retains{' '}
                    <strong>{(recommendedModel.resolvedRate * 100).toFixed(1)}%</strong> resolved rate
                    (vs <strong>{(controlModel.resolvedRate * 100).toFixed(1)}%</strong> on{' '}
                    <span className="mono">{controlModel.modelName}</span>) while reducing router cost by{' '}
                    <strong style={{ color: '#065f46' }}>
                      {(recommendedModel.savingVsControlPct ?? 0).toFixed(1)}%
                    </strong>
                    .
                  </>
                ) : (
                  'Collect more verified evaluation attempts before switching from your control baseline.'
                )}
              </p>
            </div>
          </div>

          {recommendedModel && (
            <div style={{ textAlign: 'right' }}>
              <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>Projected Savings (2.5k tasks/mo)</div>
              <div style={{ fontSize: 26, fontWeight: 700, color: '#065f46' }}>
                ${recommendation.projectedMonthlySavingsUsd.toFixed(0)}/mo
              </div>
            </div>
          )}
        </div>

        {/* Confidence Indicator Bar */}
        {recommendedModel && (
          <div style={{ marginTop: 20, paddingTop: 18, borderTop: '1px solid var(--border)' }}>
            <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 12.5, marginBottom: 8 }}>
              <span style={{ fontWeight: 500 }}>
                Statistical Confidence (95% Bootstrap CI: {(recommendedModel.low95 * 100).toFixed(1)}% –{' '}
                {(recommendedModel.high95 * 100).toFixed(1)}%)
              </span>
              <span className="mono" style={{ fontWeight: 600 }}>
                n = {recommendedModel.attempts} attempts
              </span>
            </div>
            <div className="bar-track">
              <div className="bar-fill" style={{ width: `${confidenceScorePct}%` }} />
            </div>
          </div>
        )}
      </div>

      {/* Insufficient-Data Warnings */}
      {warnings.length > 0 && (
        <div
          className="card"
          style={{
            background: 'var(--amber-bg)',
            borderColor: 'var(--amber-border)',
            color: 'var(--amber-text)',
          }}
        >
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, fontWeight: 600, marginBottom: 8 }}>
            <AlertTriangle size={16} />
            Insufficient-Data &amp; Reliability Warnings
          </div>
          <ul style={{ margin: 0, paddingLeft: 20, display: 'flex', flexDirection: 'column', gap: 6, fontSize: 13 }}>
            {warnings.map((w, idx) => (
              <li key={idx}>{w}</li>
            ))}
          </ul>
        </div>
      )}

      {/* Candidate Breakdown */}
      <div className="card">
        <div className="card-header">
          <div>
            <h2 className="card-title">All Evaluated Candidates</h2>
            <p className="card-desc">
              Minimum {MIN_RECOMMENDED_SAMPLES} attempts required for high-confidence automated switching.
            </p>
          </div>
        </div>
        <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          {candidates.map(({ model, confidenceLabel, insufficientData, warning }) => {
            const isTop = recommendedModel?.modelId === model.modelId;
            return (
              <div
                key={model.modelId}
                style={{
                  border: '1px solid var(--border)',
                  borderRadius: 'var(--radius-sm)',
                  padding: 16,
                  background: isTop ? 'var(--bg-subtle)' : 'var(--bg)',
                }}
              >
                <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap', gap: 10 }}>
                  <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
                    {isTop ? (
                      <CheckCircle2 size={17} color="#065f46" />
                    ) : insufficientData ? (
                      <AlertTriangle size={17} color="#92400e" />
                    ) : (
                      <Info size={17} color="#71717a" />
                    )}
                    <span className="mono" style={{ fontWeight: 600, fontSize: 14 }}>
                      {model.modelName}
                    </span>
                    {isTop && <span className="badge badge-green">Recommended</span>}
                    {insufficientData && <span className="badge badge-amber">Insufficient Data (n={model.attempts})</span>}
                    {!insufficientData && (
                      <span className="badge">Confidence: {confidenceLabel}</span>
                    )}
                  </div>

                  <div style={{ display: 'flex', alignItems: 'center', gap: 16, fontSize: 13 }}>
                    <span>
                      Resolved: <strong>{(model.resolvedRate * 100).toFixed(1)}%</strong>
                    </span>
                    <span>
                      Cost/Task: <strong>${model.costPerTaskUsd.toFixed(3)}</strong>
                    </span>
                    {model.savingVsControlPct !== null && (
                      <span className="badge badge-green">
                        <TrendingDown size={12} />
                        {model.savingVsControlPct.toFixed(1)}% savings
                      </span>
                    )}
                  </div>
                </div>

                {warning && (
                  <div style={{ marginTop: 10, fontSize: 12.5, color: 'var(--text-secondary)' }}>
                    {warning}
                  </div>
                )}
              </div>
            );
          })}
        </div>
      </div>
    </div>
  );
}
