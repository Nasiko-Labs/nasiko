import { AlertCircle, CheckCircle2, Filter, Search, XCircle } from 'lucide-react';
import { useMemo, useState } from 'react';
import type { ExplorerRow } from '../types/nasiko';

interface EvaluationExplorerScreenProps {
  rows: ExplorerRow[];
}

export function EvaluationExplorerScreen({ rows }: EvaluationExplorerScreenProps) {
  const [search, setSearch] = useState('');
  const [modelFilter, setModelFilter] = useState('all');
  const [repoFilter, setRepoFilter] = useState('all');
  const [statusFilter, setStatusFilter] = useState<'all' | 'resolved' | 'failed'>('all');

  const uniqueModels = useMemo(
    () => Array.from(new Set(rows.map((r) => r.modelName))),
    [rows]
  );
  const uniqueRepos = useMemo(
    () => Array.from(new Set(rows.map((r) => r.repository))),
    [rows]
  );

  const filtered = useMemo(() => {
    return rows.filter((r) => {
      if (modelFilter !== 'all' && r.modelName !== modelFilter) return false;
      if (repoFilter !== 'all' && r.repository !== repoFilter) return false;
      if (statusFilter === 'resolved' && r.resolved !== true) return false;
      if (statusFilter === 'failed' && r.resolved !== false) return false;
      if (search.trim()) {
        const q = search.toLowerCase();
        return (
          r.taskName.toLowerCase().includes(q) ||
          r.repository.toLowerCase().includes(q) ||
          r.modelName.toLowerCase().includes(q) ||
          (r.failureReason ?? '').toLowerCase().includes(q)
        );
      }
      return true;
    });
  }, [rows, modelFilter, repoFilter, statusFilter, search]);

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 20 }}>
      <div className="page-header">
        <div>
          <h1 className="page-title">Evaluation Explorer</h1>
          <p className="page-subtitle">
            Inspect every graded attempt, SWE-bench test outcome, failure classification, and actual router cost.
          </p>
        </div>
        <span className="badge">
          Showing {filtered.length} of {rows.length} attempts
        </span>
      </div>

      {/* Filter Bar */}
      <div className="card" style={{ padding: 14, display: 'flex', flexWrap: 'wrap', gap: 10, alignItems: 'center' }}>
        <div style={{ position: 'relative', flex: '1 1 240px' }}>
          <Search
            size={14}
            color="#71717a"
            style={{ position: 'absolute', left: 10, top: '50%', transform: 'translateY(-50%)' }}
          />
          <input
            className="input"
            style={{ width: '100%', paddingLeft: 32 }}
            placeholder="Search task name, repository, or failure reason..."
            value={search}
            onChange={(e) => setSearch(e.target.value)}
          />
        </div>

        <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
          <Filter size={14} color="#71717a" />
          <select
            className="select"
            value={modelFilter}
            onChange={(e) => setModelFilter(e.target.value)}
          >
            <option value="all">All Models</option>
            {uniqueModels.map((m) => (
              <option key={m} value={m}>
                {m}
              </option>
            ))}
          </select>

          <select
            className="select"
            value={repoFilter}
            onChange={(e) => setRepoFilter(e.target.value)}
          >
            <option value="all">All Repositories</option>
            {uniqueRepos.map((repo) => (
              <option key={repo} value={repo}>
                {repo}
              </option>
            ))}
          </select>

          <select
            className="select"
            value={statusFilter}
            onChange={(e) => setStatusFilter(e.target.value as 'all' | 'resolved' | 'failed')}
          >
            <option value="all">All Outcomes</option>
            <option value="resolved">Passed (Resolved)</option>
            <option value="failed">Failed</option>
          </select>
        </div>
      </div>

      {/* Table */}
      <div className="card" style={{ padding: 0, overflow: 'hidden' }}>
        <div className="table-wrap">
          <table>
            <thead>
              <tr>
                <th>Task Name</th>
                <th>Repository</th>
                <th>Model</th>
                <th>Test Results</th>
                <th>Failure Reason</th>
                <th>Actual Router Cost</th>
              </tr>
            </thead>
            <tbody>
              {filtered.map((row) => (
                <tr key={row.attemptId}>
                  <td style={{ maxWidth: 320 }}>
                    <div style={{ fontWeight: 500 }}>{row.taskName}</div>
                    <div style={{ fontSize: 11.5, color: 'var(--text-muted)' }}>
                      {row.taskId} · {row.difficulty} · {row.latencySec !== null ? `${row.latencySec.toFixed(1)}s` : '—'}
                    </div>
                  </td>
                  <td>
                    <span className="mono" style={{ fontSize: 12.5 }}>{row.repository}</span>
                  </td>
                  <td>
                    <span className="mono" style={{ fontWeight: 500 }}>{row.modelName}</span>
                  </td>
                  <td>
                    {row.resolved ? (
                      <span className="badge badge-green">
                        <CheckCircle2 size={12} />
                        Passed ({row.failToPass} F2P, {row.passToPass} P2P)
                      </span>
                    ) : (
                      <span className="badge badge-red">
                        <XCircle size={12} />
                        Failed (Score {row.score ?? 0}%)
                      </span>
                    )}
                  </td>
                  <td>
                    {row.failureReason ? (
                      <span className="badge badge-amber">
                        <AlertCircle size={12} />
                        {row.failureReason}
                      </span>
                    ) : (
                      <span style={{ color: 'var(--text-muted)', fontSize: 12 }}>—</span>
                    )}
                  </td>
                  <td>
                    <span className="mono" style={{ fontWeight: 600 }}>
                      {row.actualRouterCostUsd !== null
                        ? `$${row.actualRouterCostUsd.toFixed(3)}`
                        : 'Unpriced'}
                    </span>
                  </td>
                </tr>
              ))}
              {filtered.length === 0 && (
                <tr>
                  <td colSpan={6} style={{ textAlign: 'center', padding: 36, color: 'var(--text-muted)' }}>
                    No evaluation attempts match your current filters.
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
      </div>
    </div>
  );
}
