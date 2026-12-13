import {
  CheckCircle2,
  GitBranch,
  RefreshCw,
  Server,
  ShieldCheck,
  XCircle,
} from 'lucide-react';
import { useState } from 'react';
import { checkLiveIntegrationHealth } from '../services/nasikoApi';
import type { DataSourceMode, IntegrationHealth } from '../types/nasiko';

interface IntegrationsScreenProps {
  integration: IntegrationHealth;
  mode: DataSourceMode;
  onModeChange: (mode: DataSourceMode) => void;
  onRefresh: () => void;
}

export function IntegrationsScreen({
  integration,
  mode,
  onModeChange,
  onRefresh,
}: IntegrationsScreenProps) {
  const [probing, setProbing] = useState(false);
  const [liveProbe, setLiveProbe] = useState<IntegrationHealth | null>(null);

  const handleProbeLive = async () => {
    setProbing(true);
    try {
      const result = await checkLiveIntegrationHealth();
      setLiveProbe(result);
    } finally {
      setProbing(false);
    }
  };

  const active = liveProbe ?? integration;

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 24 }}>
      <div className="page-header">
        <div>
          <h1 className="page-title">Integrations</h1>
          <p className="page-subtitle">
            Connection status for Nasiko Server, GitHub OAuth, and coding harness evaluation synchronization.
          </p>
        </div>
        <div style={{ display: 'flex', gap: 10 }}>
          <button className="btn-secondary" onClick={handleProbeLive} disabled={probing}>
            <RefreshCw size={14} className={probing ? 'animate-spin' : ''} />
            {probing ? 'Checking localhost:8080...' : 'Probe Live Server'}
          </button>
          <button
            className="btn-primary"
            onClick={() => {
              onModeChange(mode === 'mock' ? 'live' : 'mock');
              onRefresh();
            }}
          >
            Switch to {mode === 'mock' ? 'Live Nasiko API' : 'Mock Data'}
          </button>
        </div>
      </div>

      {/* Three Integration Status Cards */}
      <div className="grid-3">
        {/* 1. Nasiko Server */}
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 8, fontWeight: 600 }}>
              <Server size={17} />
              Nasiko Server
            </div>
            {active.nasikoServerConnected ? (
              <span className="badge badge-green">
                <CheckCircle2 size={12} /> Connected
              </span>
            ) : (
              <span className="badge badge-amber">
                <XCircle size={12} /> Building / Offline
              </span>
            )}
          </div>
          <div style={{ fontSize: 12.5, color: 'var(--text-secondary)' }}>
            Endpoint: <span className="mono">{active.nasikoServerUrl}</span>
          </div>
          <div style={{ fontSize: 12.5, color: 'var(--text-secondary)' }}>
            Health check: <span className="mono">GET /health</span>{' '}
            {active.nasikoLatencyMs !== null ? `(${active.nasikoLatencyMs}ms)` : '(not reachable yet)'}
          </div>
          <div style={{ fontSize: 12, color: 'var(--text-muted)', marginTop: 'auto' }}>
            Docker container runner: {active.runnerAvailable ? 'Available' : 'Unavailable'}
          </div>
        </div>

        {/* 2. GitHub OAuth */}
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 8, fontWeight: 600 }}>
              <GitBranch size={17} />
              GitHub OAuth
            </div>
            {active.githubConnected ? (
              <span className="badge badge-green">
                <CheckCircle2 size={12} /> Connected
              </span>
            ) : active.githubConfigured ? (
              <span className="badge badge-blue">Configured (Sign-in needed)</span>
            ) : (
              <span className="badge badge-amber">Pending Server</span>
            )}
          </div>
          <div style={{ fontSize: 12.5, color: 'var(--text-secondary)' }}>
            Status API: <span className="mono">GET /api/auth/github/status</span>
          </div>
          <div style={{ fontSize: 12.5, color: 'var(--text-secondary)' }}>
            Callback URI: <span className="mono">http://localhost:8080/api/auth/github/callback</span>
          </div>
          <div style={{ fontSize: 12, color: 'var(--text-muted)', marginTop: 'auto' }}>
            Secrets remain strictly server-side (<span className="mono">GITHUB_CLIENT_SECRET</span> is never exposed to browser).
          </div>
        </div>

        {/* 3. Evaluation Synchronization */}
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 8, fontWeight: 600 }}>
              <RefreshCw size={17} />
              Evaluation Sync
            </div>
            <span className={`badge ${mode === 'mock' ? 'badge-amber' : 'badge-green'}`}>
              {mode === 'mock' ? 'Mock Mode Active' : 'Live Synced'}
            </span>
          </div>
          <div style={{ fontSize: 12.5, color: 'var(--text-secondary)' }}>
            Chat history capture: {active.chatHistoryEnabled ? 'Enabled' : 'Disabled'}
          </div>
          <div style={{ fontSize: 12.5, color: 'var(--text-secondary)' }}>
            Last sync: <span className="mono">{new Date(active.lastSyncAt).toLocaleString()}</span>
          </div>
          <div style={{ fontSize: 12, color: 'var(--text-muted)', marginTop: 'auto' }}>
            Harnesses detected: {active.harnesses.length}
          </div>
        </div>
      </div>

      {/* Verified Nasiko API Contract Reference */}
      <div className="card">
        <div className="card-header">
          <div>
            <h2 className="card-title">Verified Nasiko API Contracts</h2>
            <p className="card-desc">
              Directly mapped from <span className="mono">docs/EVALS.md</span> and{' '}
              <span className="mono">server/src/evals/mod.rs</span> — zero invented endpoints.
            </p>
          </div>
          <span className="badge">
            <ShieldCheck size={13} />
            No Client Secrets
          </span>
        </div>
        <div className="table-wrap">
          <table>
            <thead>
              <tr>
                <th>Endpoint</th>
                <th>Purpose</th>
                <th>Response Envelope</th>
              </tr>
            </thead>
            <tbody>
              <tr>
                <td className="mono">GET /health</td>
                <td>Nasiko control-plane liveness check</td>
                <td className="mono">200 OK</td>
              </tr>
              <tr>
                <td className="mono">GET /api/auth/github/status</td>
                <td>Reports whether GitHub OAuth is configured on server</td>
                <td className="mono">{`{ configured: boolean }`}</td>
              </tr>
              <tr>
                <td className="mono">GET /api/evals/harnesses</td>
                <td>Connected harnesses, GitHub connection &amp; runner availability</td>
                <td className="mono">{`{ data: HarnessList }`}</td>
              </tr>
              <tr>
                <td className="mono">GET /api/evals/datasets</td>
                <td>Lists evaluation datasets built from coding sessions</td>
                <td className="mono">{`{ data: DatasetSummary[] }`}</td>
              </tr>
              <tr>
                <td className="mono">GET /api/evals/datasets/{`{id}`}</td>
                <td>Dataset tasks, eligible models, and session outcomes</td>
                <td className="mono">{`{ data: DatasetView }`}</td>
              </tr>
              <tr>
                <td className="mono">GET /api/evals/runs</td>
                <td>Lists replay evaluation runs</td>
                <td className="mono">{`{ data: RunSummary[] }`}</td>
              </tr>
              <tr>
                <td className="mono">GET /api/evals/runs/{`{id}`}</td>
                <td>Full run results, router costs, failure reasons &amp; ModelSummary report</td>
                <td className="mono">{`{ data: RunView }`}</td>
              </tr>
              <tr>
                <td className="mono">GET /api/evals/usage?run={`{id}`}</td>
                <td>Router-verified trace_usage totals per attempt</td>
                <td className="mono">{`{ data: AttemptUsage[] }`}</td>
              </tr>
            </tbody>
          </table>
        </div>
      </div>
    </div>
  );
}
