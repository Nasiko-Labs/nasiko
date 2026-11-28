import {
  AlertCircle,
  ArrowLeft,
  ArrowRight,
  CheckCircle2,
  GitBranch,
  Layers,
  Play,
  X,
} from 'lucide-react';
import { useEffect, useMemo, useState } from 'react';
import {
  fetchGitHubRepositories,
  pollEvaluationRun,
  startEvaluationRun,
} from '../services/nasikoApi';
import type {
  DatasetView,
  DataSourceMode,
  GitHubRepository,
  RunView,
} from '../types/nasiko';

interface NewEvaluationWizardProps {
  open: boolean;
  mode: DataSourceMode;
  dataset: DatasetView;
  onClose: () => void;
  onRunCompleted: (run: RunView) => void;
}

export function NewEvaluationWizard({
  open,
  mode,
  dataset,
  onClose,
  onRunCompleted,
}: NewEvaluationWizardProps) {
  const [step, setStep] = useState<1 | 2 | 3 | 4>(1);
  const [repos, setRepos] = useState<GitHubRepository[]>([]);
  const [selectedRepo, setSelectedRepo] = useState<string>(dataset.repos[0] ?? '');
  const [selectedTaskIds, setSelectedTaskIds] = useState<string[]>(() =>
    dataset.tasks
      .filter((t) => t.status === 'verified' && (!dataset.repos[0] || t.repo === dataset.repos[0]))
      .map((t) => t.id)
  );
  const [baselineModelId, setBaselineModelId] = useState<string>(
    dataset.models.find((m) => m.used)?.id ?? dataset.models[0]?.id ?? ''
  );
  const [candidateModelIds, setCandidateModelIds] = useState<string[]>(
    dataset.models.filter((m) => !m.used).slice(0, 2).map((m) => m.id)
  );
  const [attempts, setAttempts] = useState<number>(1);
  const [activeRun, setActiveRun] = useState<RunView | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (!open) return;
    fetchGitHubRepositories(mode)
      .then((list) => {
        setRepos(list);
        if (!selectedRepo && list.length > 0) {
          setSelectedRepo(list[0].full_name);
        }
      })
      .catch(() => {
        setRepos(
          dataset.repos.map((r) => ({
            name: r.split('/')[1] ?? r,
            full_name: r,
          }))
        );
      });
  }, [open, mode, dataset.repos, selectedRepo]);

  const verifiedTasksForRepo = useMemo(() => {
    return dataset.tasks.filter(
      (t) =>
        t.status === 'verified' &&
        (!selectedRepo || t.repo === selectedRepo)
    );
  }, [dataset.tasks, selectedRepo]);

  const handleSelectRepo = (repoFullName: string) => {
    setSelectedRepo(repoFullName);
    setSelectedTaskIds(
      dataset.tasks
        .filter((t) => t.status === 'verified' && t.repo === repoFullName)
        .map((t) => t.id)
    );
  };

  // Progress simulation in mock mode / polling in live mode
  useEffect(() => {
    if (!activeRun || activeRun.status === 'done' || activeRun.status === 'failed') {
      return;
    }

    const timer = setInterval(() => {
      if (mode === 'mock') {
        setActiveRun((prev) => {
          if (!prev) return null;
          const nextDone = Math.min(prev.progress.total, prev.progress.done + 1);
          const finished = nextDone >= prev.progress.total;
          const updated: RunView = {
            ...prev,
            status: finished ? 'done' : 'running',
            progress: { ...prev.progress, done: nextDone },
            finished_at: finished ? new Date().toISOString() : null,
          };
          if (finished) {
            onRunCompleted(updated);
          }
          return updated;
        });
      } else {
        pollEvaluationRun('live', activeRun.id)
          .then((polled) => {
            setActiveRun(polled);
            if (polled.status === 'done') {
              onRunCompleted(polled);
            }
          })
          .catch((err) => {
            setError(err instanceof Error ? err.message : 'Failed to poll run status.');
          });
      }
    }, 650);

    return () => clearInterval(timer);
  }, [activeRun, mode, onRunCompleted]);

  if (!open) return null;

  const toggleTask = (id: string) => {
    setSelectedTaskIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id]
    );
  };

  const toggleCandidate = (id: string) => {
    if (id === baselineModelId) return;
    setCandidateModelIds((prev) =>
      prev.includes(id) ? prev.filter((x) => x !== id) : [...prev, id]
    );
  };

  const handleStart = async () => {
    setSubmitting(true);
    setError(null);
    try {
      const modelIds = Array.from(new Set([baselineModelId, ...candidateModelIds])).filter(
        Boolean
      );
      const run = await startEvaluationRun(mode, dataset.id, {
        task_ids: selectedTaskIds,
        model_ids: modelIds,
        attempts,
      });
      setActiveRun(run);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to start evaluation.');
    } finally {
      setSubmitting(false);
    }
  };

  const pendingCount = activeRun
    ? Math.max(0, activeRun.progress.total - activeRun.progress.done)
    : 0;
  const failedAttemptCount = activeRun
    ? activeRun.results.filter((r) => r.status === 'failed' || r.error !== null).length
    : 0;

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-label="New Evaluation Wizard">
      <div className="modal-panel">
        <div className="modal-header">
          <div>
            <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <h2 style={{ margin: 0, fontSize: 17, fontWeight: 700 }}>New Evaluation</h2>
              {mode === 'mock' && <span className="badge badge-amber">Demo Mode</span>}
            </div>
            <div style={{ fontSize: 12.5, color: 'var(--text-muted)' }}>
              Step {step} of 4 · Replay tasks through Nasiko&apos;s LLM Router
            </div>
          </div>
          <button className="btn-secondary" style={{ padding: '6px 8px' }} onClick={onClose} aria-label="Close wizard">
            <X size={16} />
          </button>
        </div>

        <div className="modal-body">
          {/* Step indicators */}
          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            {[
              { n: 1, title: '1. Repository' },
              { n: 2, title: '2. Verified Tasks' },
              { n: 3, title: '3. Models' },
              { n: 4, title: '4. Review & Run' },
            ].map((item) => (
              <span
                key={item.n}
                className={`badge ${step === item.n ? 'badge-dark' : step > item.n ? 'badge-green' : ''}`}
              >
                {item.title}
              </span>
            ))}
          </div>

          {error && (
            <div className="offline-banner">
              <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                <AlertCircle size={15} />
                <span>{error}</span>
              </div>
            </div>
          )}

          {/* Step 1: Select Repository */}
          {step === 1 && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
              <div style={{ fontWeight: 600 }}>Select a GitHub repository</div>
              <div style={{ fontSize: 13, color: 'var(--text-secondary)' }}>
                Choose a repository from your connected GitHub account and dataset to evaluate.
              </div>
              <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                {repos.map((r) => {
                  const active = selectedRepo === r.full_name;
                  return (
                    <button
                      key={r.full_name}
                      type="button"
                      onClick={() => handleSelectRepo(r.full_name)}
                      style={{
                        textAlign: 'left',
                        padding: '12px 14px',
                        borderRadius: 'var(--radius-sm)',
                        border: active ? '1.5px solid #09090b' : '1px solid var(--border)',
                        background: active ? 'var(--bg-subtle)' : 'var(--bg)',
                        cursor: 'pointer',
                        display: 'flex',
                        justifyContent: 'space-between',
                        alignItems: 'center',
                      }}
                    >
                      <div>
                        <div className="mono" style={{ fontWeight: 600, fontSize: 13.5 }}>
                          <GitBranch size={13} style={{ marginRight: 6, verticalAlign: '-2px' }} />
                          {r.full_name}
                        </div>
                        {r.description && (
                          <div style={{ fontSize: 12, color: 'var(--text-muted)', marginTop: 3 }}>
                            {r.description}
                          </div>
                        )}
                      </div>
                      {active && <CheckCircle2 size={16} color="#09090b" />}
                    </button>
                  );
                })}
              </div>
            </div>
          )}

          {/* Step 2: Select Verified Tasks */}
          {step === 2 && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
              <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                <div style={{ fontWeight: 600 }}>
                  Select verified evaluation tasks ({selectedTaskIds.length} selected)
                </div>
                <button
                  type="button"
                  className="btn-secondary"
                  style={{ padding: '4px 10px', fontSize: 12 }}
                  onClick={() =>
                    setSelectedTaskIds(
                      selectedTaskIds.length === verifiedTasksForRepo.length
                        ? []
                        : verifiedTasksForRepo.map((t) => t.id)
                    )
                  }
                >
                  {selectedTaskIds.length === verifiedTasksForRepo.length ? 'Clear All' : 'Select All'}
                </button>
              </div>
              {verifiedTasksForRepo.length === 0 ? (
                <div className="card-subtle" style={{ textAlign: 'center', color: 'var(--text-muted)' }}>
                  No verified tasks found for <span className="mono">{selectedRepo}</span> in this dataset.
                </div>
              ) : (
                <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                  {verifiedTasksForRepo.map((t) => {
                    const checked = selectedTaskIds.includes(t.id);
                    return (
                      <label
                        key={t.id}
                        style={{
                          display: 'flex',
                          alignItems: 'flex-start',
                          gap: 10,
                          padding: '10px 12px',
                          border: '1px solid var(--border)',
                          borderRadius: 'var(--radius-sm)',
                          cursor: 'pointer',
                          background: checked ? 'var(--bg-subtle)' : 'var(--bg)',
                        }}
                      >
                        <input
                          type="checkbox"
                          checked={checked}
                          onChange={() => toggleTask(t.id)}
                          style={{ marginTop: 3, accentColor: '#09090b' }}
                        />
                        <div style={{ flex: 1 }}>
                          <div style={{ fontWeight: 500, fontSize: 13 }}>{t.title}</div>
                          <div style={{ fontSize: 11.5, color: 'var(--text-muted)', marginTop: 2 }}>
                            {t.difficulty ?? 'medium'} · {t.fail_to_pass} FAIL_TO_PASS · {t.pass_to_pass} PASS_TO_PASS
                          </div>
                        </div>
                      </label>
                    );
                  })}
                </div>
              )}
            </div>
          )}

          {/* Step 3: Select Baseline and Candidate Models */}
          {step === 3 && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
              <div>
                <label style={{ display: 'block', fontWeight: 600, marginBottom: 6 }}>
                  Baseline (Control) Model
                </label>
                <select
                  className="select"
                  style={{ width: '100%' }}
                  value={baselineModelId}
                  onChange={(e) => {
                    const nextBase = e.target.value;
                    setBaselineModelId(nextBase);
                    setCandidateModelIds((prev) => prev.filter((id) => id !== nextBase));
                  }}
                >
                  {dataset.models.map((m) => (
                    <option key={m.id} value={m.id}>
                      {m.name} ({m.provider})
                    </option>
                  ))}
                </select>
              </div>

              <div>
                <div style={{ fontWeight: 600, marginBottom: 6 }}>Candidate Models to Compare</div>
                <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
                  {dataset.models
                    .filter((m) => m.id !== baselineModelId)
                    .map((m) => {
                      const checked = candidateModelIds.includes(m.id);
                      return (
                        <label
                          key={m.id}
                          style={{
                            display: 'flex',
                            alignItems: 'center',
                            gap: 10,
                            padding: '10px 12px',
                            border: '1px solid var(--border)',
                            borderRadius: 'var(--radius-sm)',
                            cursor: 'pointer',
                            background: checked ? 'var(--bg-subtle)' : 'var(--bg)',
                          }}
                        >
                          <input
                            type="checkbox"
                            checked={checked}
                            onChange={() => toggleCandidate(m.id)}
                            style={{ accentColor: '#09090b' }}
                          />
                          <span className="mono" style={{ fontWeight: 600 }}>{m.name}</span>
                          <span className="badge">{m.provider}</span>
                        </label>
                      );
                    })}
                </div>
              </div>

              <div>
                <label style={{ display: 'block', fontWeight: 600, marginBottom: 6 }}>
                  Attempts per Task &amp; Model (1–5)
                </label>
                <input
                  type="number"
                  min={1}
                  max={5}
                  value={attempts}
                  onChange={(e) => setAttempts(Math.max(1, Math.min(5, Number(e.target.value) || 1)))}
                  className="input"
                  style={{ width: 100 }}
                />
              </div>
            </div>
          )}

          {/* Step 4: Review and Start / Live Progress */}
          {step === 4 && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>
              {!activeRun ? (
                <>
                  <div style={{ fontWeight: 600 }}>Review Evaluation Plan</div>
                  <div className="grid-3">
                    <div className="card-subtle">
                      <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>Repository</div>
                      <div className="mono" style={{ fontWeight: 600, marginTop: 4 }}>{selectedRepo}</div>
                    </div>
                    <div className="card-subtle">
                      <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>Verified Tasks</div>
                      <div style={{ fontWeight: 700, fontSize: 20, marginTop: 4 }}>{selectedTaskIds.length}</div>
                    </div>
                    <div className="card-subtle">
                      <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>Total Attempts</div>
                      <div style={{ fontWeight: 700, fontSize: 20, marginTop: 4 }}>
                        {selectedTaskIds.length * (1 + candidateModelIds.length) * attempts}
                      </div>
                    </div>
                  </div>
                  <div style={{ fontSize: 13, color: 'var(--text-secondary)' }}>
                    Submits <span className="mono">POST /api/evals/datasets/{dataset.id}/runs</span>.
                    Every model call is pinned and priced by Nasiko&apos;s LLM Router.
                  </div>
                </>
              ) : (
                <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
                  <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                    <div style={{ fontWeight: 600, display: 'flex', alignItems: 'center', gap: 8 }}>
                      <Layers size={16} />
                      Run <span className="mono">{activeRun.id}</span>
                    </div>
                    <span
                      className={`badge ${
                        activeRun.status === 'done'
                          ? 'badge-green'
                          : activeRun.status === 'failed'
                            ? 'badge-red'
                            : 'badge-blue'
                      }`}
                    >
                      {activeRun.status.toUpperCase()}
                    </span>
                  </div>

                  <div className="bar-track">
                    <div
                      className="bar-fill"
                      style={{
                        width: `${
                          activeRun.progress.total > 0
                            ? (activeRun.progress.done / activeRun.progress.total) * 100
                            : 0
                        }%`,
                      }}
                    />
                  </div>

                  <div className="grid-3">
                    <div className="card-subtle">
                      <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>Completed Tasks</div>
                      <div style={{ fontSize: 20, fontWeight: 700, color: '#065f46' }}>
                        {activeRun.progress.done}
                      </div>
                    </div>
                    <div className="card-subtle">
                      <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>Pending Tasks</div>
                      <div style={{ fontSize: 20, fontWeight: 700 }}>{pendingCount}</div>
                    </div>
                    <div className="card-subtle">
                      <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>Errors</div>
                      <div style={{ fontSize: 20, fontWeight: 700, color: failedAttemptCount > 0 ? '#991b1b' : 'inherit' }}>
                        {activeRun.error ? 1 : failedAttemptCount}
                      </div>
                    </div>
                  </div>

                  {activeRun.error && (
                    <div className="offline-banner">Error: {activeRun.error}</div>
                  )}
                </div>
              )}
            </div>
          )}
        </div>

        <div className="modal-footer">
          <button
            className="btn-secondary"
            onClick={() => {
              if (activeRun) {
                onClose();
              } else if (step > 1) {
                setStep((s) => (s - 1) as 1 | 2 | 3 | 4);
              } else {
                onClose();
              }
            }}
          >
            <ArrowLeft size={14} />
            {activeRun ? 'Close' : step === 1 ? 'Cancel' : 'Back'}
          </button>

          {!activeRun ? (
            step < 4 ? (
              <button
                className="btn-primary"
                disabled={
                  (step === 1 && !selectedRepo) ||
                  (step === 2 && selectedTaskIds.length === 0) ||
                  (step === 3 && candidateModelIds.length === 0)
                }
                onClick={() => setStep((s) => (s + 1) as 1 | 2 | 3 | 4)}
              >
                Next
                <ArrowRight size={14} />
              </button>
            ) : (
              <button
                className="btn-primary"
                onClick={() => void handleStart()}
                disabled={submitting}
              >
                <Play size={14} />
                {submitting ? 'Queuing Evaluation...' : 'Start Evaluation'}
              </button>
            )
          ) : (
            <button
              className="btn-primary"
              disabled={activeRun.status !== 'done'}
              onClick={onClose}
            >
              <CheckCircle2 size={14} />
              {activeRun.status === 'done' ? 'View Results' : 'Running...'}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
