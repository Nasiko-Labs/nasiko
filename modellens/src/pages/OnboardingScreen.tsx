import {
  AlertCircle,
  ArrowRight,
  CheckCircle2,
  GitBranch,
  KeyRound,
  Play,
  RefreshCw,
  Server,
} from 'lucide-react';
import { useState } from 'react';
import {
  checkLiveIntegrationHealth,
  startGitHubOAuthLogin,
} from '../services/nasikoApi';
import type {
  DataSourceMode,
  IntegrationHealth,
  OpenAiProviderStatus,
} from '../types/nasiko';

interface OnboardingScreenProps {
  mode: DataSourceMode;
  integration: IntegrationHealth;
  openAiStatus: OpenAiProviderStatus;
  hasRuns: boolean;
  onRetryConnection: () => Promise<void>;
  onOpenSettings: () => void;
  onStartEvaluation: () => void;
  onSwitchToOverview: () => void;
}

export function OnboardingScreen({
  mode,
  integration,
  openAiStatus,
  hasRuns,
  onRetryConnection,
  onOpenSettings,
  onStartEvaluation,
  onSwitchToOverview,
}: OnboardingScreenProps) {
  const [checkingStep, setCheckingStep] = useState<number | null>(null);
  const [stepError, setStepError] = useState<string | null>(null);
  const [liveProbe, setLiveProbe] = useState<IntegrationHealth | null>(null);

  const effective = liveProbe ?? integration;

  const step1Done = effective.nasikoServerConnected && effective.authenticated;
  const step2Done = openAiStatus.secretStored || openAiStatus.activeConfig !== null;
  const step3Done = effective.githubConnected;
  const step4Done = hasRuns;

  const completedCount = [step1Done, step2Done, step3Done, step4Done].filter(Boolean).length;

  const handleRetryServer = async () => {
    setCheckingStep(1);
    setStepError(null);
    try {
      const h = await checkLiveIntegrationHealth();
      setLiveProbe(h);
      await onRetryConnection();
      if (!h.nasikoServerConnected) {
        setStepError('Nasiko server at http://localhost:8080 is still offline or compiling.');
      } else if (!h.authenticated) {
        setStepError('Nasiko server is reachable, but you need to sign in on Settings.');
      }
    } catch (err) {
      setStepError(err instanceof Error ? err.message : 'Failed to reach Nasiko server.');
    } finally {
      setCheckingStep(null);
    }
  };

  const handleConnectGitHub = async () => {
    setCheckingStep(3);
    setStepError(null);
    try {
      if (mode === 'mock' && !effective.nasikoServerConnected) {
        setStepError(
          'Nasiko server is currently offline. Once Docker finishes, click Connect GitHub to open the OAuth flow.'
        );
        return;
      }
      const authUrl = await startGitHubOAuthLogin();
      window.open(authUrl, '_blank', 'noopener,noreferrer');
    } catch (err) {
      setStepError(
        err instanceof Error
          ? err.message
          : 'Could not start GitHub OAuth flow. Ensure you are signed in to Nasiko.'
      );
    } finally {
      setCheckingStep(null);
    }
  };

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 24 }}>
      <div className="page-header">
        <div>
          <h1 className="page-title">Guided Setup</h1>
          <p className="page-subtitle">
            Connect Nasiko, configure your OpenAI key through the encrypted router, link GitHub, and run your first evaluation.
          </p>
        </div>
        <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
          <span className="badge badge-dark">{completedCount} of 4 completed</span>
          <button className="btn-secondary" onClick={onSwitchToOverview}>
            Go to Dashboard
          </button>
        </div>
      </div>

      {/* Progress Bar */}
      <div className="card">
        <div style={{ display: 'flex', justifyContent: 'space-between', fontSize: 13, marginBottom: 10 }}>
          <span style={{ fontWeight: 600 }}>Pipeline Readiness</span>
          <span className="mono">{Math.round((completedCount / 4) * 100)}%</span>
        </div>
        <div className="bar-track">
          <div className="bar-fill" style={{ width: `${(completedCount / 4) * 100}%` }} />
        </div>
      </div>

      {stepError && (
        <div className="offline-banner">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <AlertCircle size={15} />
            <span>{stepError}</span>
          </div>
          <button className="btn-secondary" style={{ padding: '4px 10px' }} onClick={() => setStepError(null)}>
            Dismiss
          </button>
        </div>
      )}

      <div className="grid-2">
        {/* Step 1 */}
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
              <span className="badge badge-dark">Step 1</span>
              <span style={{ fontWeight: 600, fontSize: 15 }}>Connect Nasiko Server</span>
            </div>
            {step1Done ? (
              <span className="badge badge-green">
                <CheckCircle2 size={12} /> Connected
              </span>
            ) : effective.nasikoServerConnected ? (
              <span className="badge badge-amber">Sign-in Required</span>
            ) : (
              <span className="badge badge-red">Offline</span>
            )}
          </div>

          <p style={{ margin: 0, fontSize: 13, color: 'var(--text-secondary)' }}>
            Verifies <span className="mono">GET /health</span> at{' '}
            <span className="mono">http://localhost:8080</span> and checks your active Nasiko session cookie.
          </p>

          <div style={{ display: 'flex', gap: 8, marginTop: 'auto', flexWrap: 'wrap' }}>
            <button
              className="btn-primary"
              onClick={() => void handleRetryServer()}
              disabled={checkingStep === 1}
            >
              <RefreshCw size={14} />
              {checkingStep === 1 ? 'Checking...' : 'Retry Connection'}
            </button>
            {effective.nasikoServerConnected && !effective.authenticated && (
              <button className="btn-secondary" onClick={onOpenSettings}>
                <Server size={14} />
                Sign In to Nasiko
              </button>
            )}
          </div>
        </div>

        {/* Step 2 */}
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
              <span className="badge badge-dark">Step 2</span>
              <span style={{ fontWeight: 600, fontSize: 15 }}>Configure OpenAI API Key</span>
            </div>
            {step2Done ? (
              <span className="badge badge-green">
                <CheckCircle2 size={12} /> {mode === 'mock' ? 'Demo Ready' : 'Encrypted'}
              </span>
            ) : (
              <span className="badge badge-amber">Not Configured</span>
            )}
          </div>

          <p style={{ margin: 0, fontSize: 13, color: 'var(--text-secondary)' }}>
            Stores your key encrypted in Nasiko&apos;s <span className="mono">user_secrets</span> and binds it to the LLM Router. Keys are never stored in browser storage.
          </p>

          <div style={{ display: 'flex', gap: 8, marginTop: 'auto', flexWrap: 'wrap' }}>
            <button className="btn-primary" onClick={onOpenSettings}>
              <KeyRound size={14} />
              Configure in Settings
            </button>
            <button className="btn-secondary" onClick={() => void onRetryConnection()}>
              <RefreshCw size={14} />
              Refresh Status
            </button>
          </div>
        </div>

        {/* Step 3 */}
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
              <span className="badge badge-dark">Step 3</span>
              <span style={{ fontWeight: 600, fontSize: 15 }}>Connect GitHub Repository</span>
            </div>
            {step3Done ? (
              <span className="badge badge-green">
                <CheckCircle2 size={12} /> {effective.githubLogin ?? 'Connected'}
              </span>
            ) : effective.githubConfigured ? (
              <span className="badge badge-amber">OAuth Needed</span>
            ) : (
              <span className="badge badge-amber">Pending Server</span>
            )}
          </div>

          <p style={{ margin: 0, fontSize: 13, color: 'var(--text-secondary)' }}>
            Authorizes Nasiko to read commits and build isolated test containers via{' '}
            <span className="mono">/api/github/login</span>.
          </p>

          <div style={{ display: 'flex', gap: 8, marginTop: 'auto', flexWrap: 'wrap' }}>
            <button
              className="btn-primary"
              onClick={() => void handleConnectGitHub()}
              disabled={checkingStep === 3}
            >
              <GitBranch size={14} />
              {step3Done ? 'Reconnect GitHub' : 'Connect GitHub'}
            </button>
            <button className="btn-secondary" onClick={() => void handleRetryServer()}>
              <RefreshCw size={14} />
              Retry Check
            </button>
          </div>
        </div>

        {/* Step 4 */}
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
              <span className="badge badge-dark">Step 4</span>
              <span style={{ fontWeight: 600, fontSize: 15 }}>Select Models &amp; Run Evaluation</span>
            </div>
            {step4Done ? (
              <span className="badge badge-green">
                <CheckCircle2 size={12} /> Run Available
              </span>
            ) : (
              <span className="badge">Ready to Run</span>
            )}
          </div>

          <p style={{ margin: 0, fontSize: 13, color: 'var(--text-secondary)' }}>
            Pick a repository, verified coding tasks, baseline model, and cheaper candidates to benchmark cost vs quality.
          </p>

          <div style={{ display: 'flex', gap: 8, marginTop: 'auto', flexWrap: 'wrap' }}>
            <button className="btn-primary" onClick={onStartEvaluation}>
              <Play size={14} />
              Launch Evaluation Wizard
              <ArrowRight size={14} />
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
