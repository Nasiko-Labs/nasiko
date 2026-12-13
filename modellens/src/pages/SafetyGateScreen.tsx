import {
  AlertTriangle,
  CheckCircle2,
  Info,
  ShieldAlert,
  ShieldCheck,
  SlidersHorizontal,
} from 'lucide-react';
import { useMemo, useState } from 'react';
import { InfoTooltip } from '../components/InfoTooltip';
import { evaluateSafetyGate } from '../services/analytics';
import type { ModelComparisonRow } from '../types/nasiko';

interface SafetyGateScreenProps {
  models: ModelComparisonRow[];
}

export function SafetyGateScreen({ models }: SafetyGateScreenProps) {
  const control = useMemo(() => models.find((m) => m.isControl) ?? models[0], [models]);
  const candidates = useMemo(
    () => models.filter((m) => m.modelId !== control?.modelId),
    [models, control]
  );

  const [selectedCandidateId, setSelectedCandidateId] = useState<string>(
    candidates[0]?.modelId ?? ''
  );
  const [maxDegradationPct, setMaxDegradationPct] = useState<number>(5);
  const [minSampleSize, setMinSampleSize] = useState<number>(15);

  const selectedCandidate =
    candidates.find((c) => c.modelId === selectedCandidateId) ?? candidates[0];

  const evaluation = useMemo(() => {
    if (!control || !selectedCandidate) return null;
    return evaluateSafetyGate(control, selectedCandidate, maxDegradationPct, minSampleSize);
  }, [control, selectedCandidate, maxDegradationPct, minSampleSize]);

  if (!control || !selectedCandidate || !evaluation) {
    return (
      <div className="card">
        At least two evaluated models (baseline + candidate) are required to run the Safety Gate.
      </div>
    );
  }

  const statusMeta = {
    approved: {
      label: 'Safe to switch',
      badgeClass: 'badge-green',
      bg: 'var(--green-bg)',
      border: 'var(--green-border)',
      color: 'var(--green-text)',
      icon: <ShieldCheck size={24} color="#065f46" />,
    },
    blocked: {
      label: 'Switching blocked',
      badgeClass: 'badge-red',
      bg: 'var(--red-bg)',
      border: 'var(--red-border)',
      color: 'var(--red-text)',
      icon: <ShieldAlert size={24} color="#991b1b" />,
    },
    insufficient_evidence: {
      label: 'Insufficient evidence',
      badgeClass: 'badge-amber',
      bg: 'var(--amber-bg)',
      border: 'var(--amber-border)',
      color: 'var(--amber-text)',
      icon: <AlertTriangle size={24} color="#92400e" />,
    },
  }[evaluation.status];

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 24 }}>
      <div className="page-header">
        <div>
          <h1 className="page-title">Model-Switching Safety Gate</h1>
          <p className="page-subtitle">
            Configure acceptable quality degradation to evaluate whether switching to a cheaper model is statistically safe.
          </p>
        </div>
        <span className={`badge ${statusMeta.badgeClass}`} style={{ fontSize: 12.5, padding: '5px 12px' }}>
          {statusMeta.label}
        </span>
      </div>

      {/* Controls & Verdict */}
      <div className="grid-2">
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 18 }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8, fontWeight: 600 }}>
            <SlidersHorizontal size={16} />
            Safety Threshold Configuration
          </div>

          <div>
            <label
              htmlFor="safety-candidate-select"
              style={{ display: 'block', fontSize: 12.5, fontWeight: 500, marginBottom: 6 }}
            >
              Candidate Model (compared against <span className="mono">{control.modelName}</span>)
            </label>
            <select
              id="safety-candidate-select"
              className="select"
              style={{ width: '100%' }}
              value={selectedCandidate.modelId}
              onChange={(e) => setSelectedCandidateId(e.target.value)}
            >
              {candidates.map((c) => (
                <option key={c.modelId} value={c.modelId}>
                  {c.modelName} ({(c.resolvedRate * 100).toFixed(1)}% resolved, n={c.attempts})
                </option>
              ))}
            </select>
          </div>

          <div>
            <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 12.5, marginBottom: 6 }}>
              <span style={{ fontWeight: 500, display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                Acceptable Performance Degradation
                <InfoTooltip text="Maximum percentage-point drop in resolved rate you are willing to trade for lower model cost." />
              </span>
              <span className="mono" style={{ fontWeight: 700 }}>{maxDegradationPct.toFixed(1)}%</span>
            </div>
            <input
              type="range"
              min={0}
              max={30}
              step={0.5}
              value={maxDegradationPct}
              onChange={(e) => setMaxDegradationPct(Number(e.target.value))}
              aria-label="Acceptable performance degradation percentage"
              style={{ width: '100%', accentColor: '#09090b' }}
            />
            <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 11, color: 'var(--text-muted)' }}>
              <span>0% (Strict parity)</span>
              <span>5% (Balanced)</span>
              <span>30% (Aggressive savings)</span>
            </div>
          </div>

          <div>
            <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 12.5, marginBottom: 6 }}>
              <span style={{ fontWeight: 500, display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                Minimum Sample Size
                <InfoTooltip text="Minimum graded attempts required before trusting a model switch decision." />
              </span>
              <span className="mono" style={{ fontWeight: 700 }}>{minSampleSize} attempts</span>
            </div>
            <input
              type="range"
              min={3}
              max={24}
              step={1}
              value={minSampleSize}
              onChange={(e) => setMinSampleSize(Number(e.target.value))}
              aria-label="Minimum required attempts"
              style={{ width: '100%', accentColor: '#09090b' }}
            />
          </div>
        </div>

        {/* Verdict Card */}
        <div
          className="card"
          style={{
            background: statusMeta.bg,
            borderColor: statusMeta.border,
            color: statusMeta.color,
            display: 'flex',
            flexDirection: 'column',
            justifyContent: 'space-between',
            gap: 16,
          }}
        >
          <div>
            <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
              {statusMeta.icon}
              <h2 style={{ margin: 0, fontSize: 19, fontWeight: 700 }}>{statusMeta.label}</h2>
            </div>

            <div className="grid-3" style={{ marginTop: 18 }}>
              <div style={{ background: 'rgba(255,255,255,0.8)', padding: 12, borderRadius: 8 }}>
                <div style={{ fontSize: 11.5, opacity: 0.85 }}>Observed Drop</div>
                <div style={{ fontSize: 20, fontWeight: 700 }}>
                  {evaluation.degradationPct > 0
                    ? `-${evaluation.degradationPct.toFixed(1)}%`
                    : `+${Math.abs(evaluation.degradationPct).toFixed(1)}%`}
                </div>
              </div>
              <div style={{ background: 'rgba(255,255,255,0.8)', padding: 12, borderRadius: 8 }}>
                <div style={{ fontSize: 11.5, opacity: 0.85 }}>Sample Size</div>
                <div style={{ fontSize: 20, fontWeight: 700 }}>
                  {evaluation.sampleSize} / {evaluation.minRequiredSamples}
                </div>
              </div>
              <div style={{ background: 'rgba(255,255,255,0.8)', padding: 12, borderRadius: 8 }}>
                <div style={{ fontSize: 11.5, opacity: 0.85 }}>95% CI Span</div>
                <div style={{ fontSize: 20, fontWeight: 700 }}>
                  ±{(evaluation.confidenceWidth / 2).toFixed(1)}%
                </div>
              </div>
            </div>
          </div>

          <div style={{ background: 'rgba(255,255,255,0.9)', padding: 14, borderRadius: 8, color: '#09090b' }}>
            <div style={{ fontWeight: 600, fontSize: 13, marginBottom: 6 }}>
              Evidence &amp; statistical reasoning:
            </div>
            <ul style={{ margin: 0, paddingLeft: 18, fontSize: 12.5, display: 'flex', flexDirection: 'column', gap: 5 }}>
              {evaluation.reasons.map((r, i) => (
                <li key={i}>{r}</li>
              ))}
            </ul>
          </div>
        </div>
      </div>

      {/* Honest Policy Notice */}
      <div className="card-subtle" style={{ display: 'flex', alignItems: 'flex-start', gap: 10, fontSize: 12.5, color: 'var(--text-secondary)' }}>
        <Info size={16} style={{ marginTop: 2, flexShrink: 0 }} />
        <div>
          <strong>Advisory Policy Gate:</strong> ModelLens computes this safety decision from Nasiko&apos;s evaluation outcomes and 95% confidence bounds. Updating production agent routing remains an explicit operator action in Nasiko&apos;s LLM Configs (<span className="mono">/api/llm-configs</span>); ModelLens does not claim automatic deployment-level blocking without an active router policy rule.
        </div>
      </div>

      {/* Policy Matrix across all candidates */}
      <div className="card" style={{ padding: 0, overflow: 'hidden' }}>
        <div style={{ padding: '16px 20px', borderBottom: '1px solid var(--border)' }}>
          <h2 className="card-title">Gate Outcomes Across All Candidate Models</h2>
        </div>
        <div className="table-wrap">
          <table>
            <thead>
              <tr>
                <th>Candidate Model</th>
                <th>Resolved vs Baseline</th>
                <th>Degradation</th>
                <th>95% CI Width</th>
                <th>Attempts</th>
                <th>Gate Decision</th>
              </tr>
            </thead>
            <tbody>
              {candidates.map((cand) => {
                const ev = evaluateSafetyGate(control, cand, maxDegradationPct, minSampleSize);
                return (
                  <tr key={cand.modelId}>
                    <td className="mono" style={{ fontWeight: 600 }}>{cand.modelName}</td>
                    <td>
                      {(cand.resolvedRate * 100).toFixed(1)}% vs {(control.resolvedRate * 100).toFixed(1)}%
                    </td>
                    <td>{ev.degradationPct.toFixed(1)}%</td>
                    <td>{ev.confidenceWidth.toFixed(1)} pts</td>
                    <td>{cand.attempts}</td>
                    <td>
                      {ev.status === 'approved' && (
                        <span className="badge badge-green">
                          <CheckCircle2 size={12} /> Safe to switch
                        </span>
                      )}
                      {ev.status === 'blocked' && (
                        <span className="badge badge-red">
                          <ShieldAlert size={12} /> Switching blocked
                        </span>
                      )}
                      {ev.status === 'insufficient_evidence' && (
                        <span className="badge badge-amber">
                          <AlertTriangle size={12} /> Insufficient evidence
                        </span>
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </div>
    </div>
  );
}
