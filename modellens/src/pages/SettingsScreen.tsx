import {
  AlertCircle,
  CheckCircle2,
  Eye,
  EyeOff,
  KeyRound,
  Lock,
  RefreshCw,
  ShieldCheck,
  Trash2,
} from 'lucide-react';
import { useState } from 'react';
import { InfoTooltip } from '../components/InfoTooltip';
import {
  loginToNasiko,
  removeOpenAiApiKey,
  saveOpenAiApiKey,
  testOpenAiConnection,
  updateOpenAiSelectedModel,
} from '../services/nasikoApi';
import type {
  DataSourceMode,
  IntegrationHealth,
  OpenAiProviderStatus,
} from '../types/nasiko';

interface SettingsScreenProps {
  mode: DataSourceMode;
  integration: IntegrationHealth;
  openAiStatus: OpenAiProviderStatus;
  onStatusUpdated: (status: OpenAiProviderStatus) => void;
  onAuthSuccess: () => Promise<void>;
}

export function SettingsScreen({
  mode,
  integration,
  openAiStatus,
  onStatusUpdated,
  onAuthSuccess,
}: SettingsScreenProps) {
  const [apiKeyInput, setApiKeyInput] = useState('');
  const [showKey, setShowKey] = useState(false);
  const [replacing, setReplacing] = useState(false);
  const [selectedModel, setSelectedModel] = useState(openAiStatus.selectedModel);
  const [busyAction, setBusyAction] = useState<'save' | 'test' | 'remove' | 'login' | null>(null);
  const [feedback, setFeedback] = useState<{ type: 'success' | 'error'; text: string } | null>(
    null
  );

  // Nasiko auth state (session cookie only — never persisted to localStorage)
  const [loginUser, setLoginUser] = useState('admin');
  const [loginPass, setLoginPass] = useState('');

  const showKeyEditor = !openAiStatus.secretStored || replacing;

  const handleSaveKey = async () => {
    setBusyAction('save');
    setFeedback(null);
    try {
      const updated = await saveOpenAiApiKey(
        mode,
        apiKeyInput,
        selectedModel,
        openAiStatus.activeConfig?.id
      );
      onStatusUpdated(updated);
      // Immediately wipe plaintext input from frontend component memory
      setApiKeyInput('');
      setShowKey(false);
      setReplacing(false);
      setFeedback({
        type: 'success',
        text:
          mode === 'live'
            ? 'OpenAI key encrypted in Nasiko user_secrets (OPENAI_API_KEY) and bound to LLM Router.'
            : '[Demo Mode] Key save simulated. Nothing stored in browser storage.',
      });
    } catch (err) {
      setFeedback({
        type: 'error',
        text: err instanceof Error ? err.message : 'Failed to save API key.',
      });
    } finally {
      setBusyAction(null);
    }
  };

  const handleTestConnection = async () => {
    setBusyAction('test');
    setFeedback(null);
    try {
      const result = await testOpenAiConnection(
        mode,
        selectedModel,
        apiKeyInput.trim() ? apiKeyInput : undefined
      );
      onStatusUpdated({
        ...openAiStatus,
        connectionTested: true,
        connectionOk: result.ok,
        connectionMessage: result.message,
      });
      setFeedback({
        type: result.ok ? 'success' : 'error',
        text: result.message,
      });
    } catch (err) {
      setFeedback({
        type: 'error',
        text: err instanceof Error ? err.message : 'Connection test failed.',
      });
    } finally {
      setBusyAction(null);
    }
  };

  const handleRemoveKey = async () => {
    setBusyAction('remove');
    setFeedback(null);
    try {
      const updated = await removeOpenAiApiKey(mode, openAiStatus.activeConfig?.id);
      onStatusUpdated(updated);
      setApiKeyInput('');
      setReplacing(false);
      setFeedback({
        type: 'success',
        text: 'OpenAI API key removed from Nasiko secret store.',
      });
    } catch (err) {
      setFeedback({
        type: 'error',
        text: err instanceof Error ? err.message : 'Failed to remove key.',
      });
    } finally {
      setBusyAction(null);
    }
  };

  const handleModelChange = async (newModel: string) => {
    setSelectedModel(newModel);
    if (openAiStatus.activeConfig?.id) {
      try {
        const updated = await updateOpenAiSelectedModel(
          mode,
          openAiStatus.activeConfig.id,
          newModel
        );
        onStatusUpdated(updated);
      } catch {
        // Keep UI responsive; user can save explicitly
      }
    }
  };

  const handleNasikoSignIn = async (e: React.FormEvent) => {
    e.preventDefault();
    setBusyAction('login');
    setFeedback(null);
    try {
      await loginToNasiko(loginUser, loginPass);
      setLoginPass('');
      await onAuthSuccess();
      setFeedback({
        type: 'success',
        text: `Signed in to Nasiko server as ${loginUser} (HttpOnly session cookie active).`,
      });
    } catch (err) {
      setFeedback({
        type: 'error',
        text: err instanceof Error ? err.message : 'Sign-in failed.',
      });
    } finally {
      setBusyAction(null);
    }
  };

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 24 }}>
      <div className="page-header">
        <div>
          <h1 className="page-title">Settings</h1>
          <p className="page-subtitle">
            Manage AI provider credentials via Nasiko&apos;s AES-256-GCM secret store and LLM Router.
          </p>
        </div>
        <span className="badge">
          <Lock size={12} />
          Zero Browser Secret Storage
        </span>
      </div>

      {/* Nasiko Server Session Card (when Live & not yet authenticated) */}
      {mode === 'live' && integration.nasikoServerConnected && !integration.authenticated && (
        <div className="card" style={{ borderColor: 'var(--amber-border)', background: 'var(--amber-bg)' }}>
          <div style={{ fontWeight: 600, marginBottom: 6, color: 'var(--amber-text)' }}>
            Sign in to Nasiko Server (http://localhost:8080)
          </div>
          <p style={{ margin: '0 0 12px', fontSize: 13, color: 'var(--amber-text)' }}>
            Authenticate with your Nasiko credentials so ModelLens can manage encrypted secrets and run evaluations via HttpOnly session cookies.
          </p>
          <form
            onSubmit={(e) => void handleNasikoSignIn(e)}
            style={{ display: 'flex', gap: 10, flexWrap: 'wrap', alignItems: 'center' }}
          >
            <input
              className="input"
              value={loginUser}
              onChange={(e) => setLoginUser(e.target.value)}
              placeholder="Username (e.g. admin)"
              aria-label="Nasiko username"
            />
            <input
              className="input"
              type="password"
              value={loginPass}
              onChange={(e) => setLoginPass(e.target.value)}
              placeholder="Password"
              aria-label="Nasiko password"
            />
            <button className="btn-primary" type="submit" disabled={busyAction === 'login' || !loginPass}>
              {busyAction === 'login' ? 'Signing in...' : 'Sign In'}
            </button>
          </form>
        </div>
      )}

      {feedback && (
        <div
          className="card"
          style={{
            padding: '12px 16px',
            background: feedback.type === 'success' ? 'var(--green-bg)' : 'var(--red-bg)',
            borderColor: feedback.type === 'success' ? 'var(--green-border)' : 'var(--red-border)',
            color: feedback.type === 'success' ? 'var(--green-text)' : 'var(--red-text)',
            display: 'flex',
            alignItems: 'center',
            gap: 10,
            fontSize: 13,
          }}
        >
          {feedback.type === 'success' ? <CheckCircle2 size={16} /> : <AlertCircle size={16} />}
          <span>{feedback.text}</span>
        </div>
      )}

      {/* AI Providers Section */}
      <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
        <div>
          <h2 style={{ margin: 0, fontSize: 16, fontWeight: 600 }}>AI Providers</h2>
          <p style={{ margin: '2px 0 0', fontSize: 13, color: 'var(--text-secondary)' }}>
            All evaluation calls pass through Nasiko&apos;s LLM Router (<span className="mono">/v1/*</span>) so token usage and costs are accurately attributed.
          </p>
        </div>

        {/* OpenAI Provider Card */}
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 20 }}>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'flex-start', flexWrap: 'wrap', gap: 12 }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 12 }}>
              <div className="brand-icon" style={{ width: 38, height: 38 }}>
                <KeyRound size={18} />
              </div>
              <div>
                <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                  <span style={{ fontWeight: 700, fontSize: 15 }}>OpenAI</span>
                  <InfoTooltip
                    label="About OpenAI key security"
                    text="Your OpenAI key is encrypted server-side in Nasiko's user_secrets table (POST /api/secrets) and never leaves the server or touches browser storage."
                  />
                </div>
                <div style={{ fontSize: 12.5, color: 'var(--text-muted)' }}>
                  Secret name: <span className="mono">{openAiStatus.secretName}</span> · Routed via Nasiko LLM Gateway
                </div>
              </div>
            </div>

            <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              {openAiStatus.connectionOk === true && (
                <span className="badge badge-green">
                  <CheckCircle2 size={12} /> Connected
                </span>
              )}
              {openAiStatus.connectionOk === false && (
                <span className="badge badge-red">
                  <AlertCircle size={12} /> Verification Failed
                </span>
              )}
              {openAiStatus.secretStored ? (
                <span className="badge badge-green">Key Stored</span>
              ) : (
                <span className="badge badge-amber">No User Key</span>
              )}
            </div>
          </div>

          {/* Supported Model Selection */}
          <div className="grid-2">
            <div>
              <label
                htmlFor="openai-model-select"
                style={{ display: 'block', fontSize: 12.5, fontWeight: 500, marginBottom: 6 }}
              >
                Supported OpenAI Model (Pinned for Evaluation)
              </label>
              <select
                id="openai-model-select"
                className="select"
                style={{ width: '100%' }}
                value={selectedModel}
                onChange={(e) => void handleModelChange(e.target.value)}
              >
                {openAiStatus.availableModels.map((m) => (
                  <option key={m.model} value={m.model}>
                    {m.model}
                    {m.pricing_available && m.input_price_per_1m !== null
                      ? ` ($${m.input_price_per_1m}/1M in · $${m.output_price_per_1m}/1M out)`
                      : ' (unpriced)'}
                  </option>
                ))}
              </select>
            </div>

            <div>
              <div style={{ fontSize: 12.5, fontWeight: 500, marginBottom: 6 }}>
                Active LLM Config &amp; Encryption Status
              </div>
              <div
                style={{
                  border: '1px solid var(--border)',
                  borderRadius: 'var(--radius-sm)',
                  padding: '8px 12px',
                  fontSize: 12.5,
                  background: 'var(--bg-subtle)',
                  color: 'var(--text-secondary)',
                }}
              >
                {openAiStatus.secretStored ? (
                  <span>
                    Encrypted in <span className="mono">user_secrets</span>
                    {openAiStatus.secretUpdatedAt
                      ? ` (updated ${new Date(openAiStatus.secretUpdatedAt).toLocaleString()})`
                      : ''}
                  </span>
                ) : (
                  <span>No user-level key saved yet. Platform <span className="mono">.env</span> fallback applies if configured.</span>
                )}
              </div>
            </div>
          </div>

          {/* Stored Key Actions OR Key Input */}
          {!showKeyEditor ? (
            <div
              style={{
                border: '1px solid var(--border)',
                borderRadius: 'var(--radius-sm)',
                padding: 14,
                background: 'var(--bg-subtle)',
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                flexWrap: 'wrap',
                gap: 12,
              }}
            >
              <div>
                <div style={{ fontWeight: 600, fontSize: 13 }}>OpenAI API Key</div>
                <div className="mono" style={{ fontSize: 12.5, color: 'var(--text-muted)', marginTop: 2 }}>
                  sk-•••••••••••••••••••••••••••••••••••• (stored encrypted on server)
                </div>
              </div>
              <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                <button
                  className="btn-secondary"
                  onClick={() => void handleTestConnection()}
                  disabled={busyAction !== null}
                >
                  <RefreshCw size={14} />
                  {busyAction === 'test' ? 'Testing...' : 'Test Connection'}
                </button>
                <button
                  className="btn-secondary"
                  onClick={() => setReplacing(true)}
                  disabled={busyAction !== null}
                >
                  Replace Key
                </button>
                <button
                  className="btn-danger-outline"
                  onClick={() => void handleRemoveKey()}
                  disabled={busyAction !== null}
                >
                  <Trash2 size={14} />
                  Remove Key
                </button>
              </div>
            </div>
          ) : (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
              <label
                htmlFor="openai-api-key-input"
                style={{ fontSize: 12.5, fontWeight: 500 }}
              >
                {replacing ? 'Replace OpenAI API Key' : 'Enter OpenAI API Key'}
              </label>
              <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                <div style={{ position: 'relative', flex: '1 1 320px' }}>
                  <input
                    id="openai-api-key-input"
                    className="input mono"
                    type={showKey ? 'text' : 'password'}
                    value={apiKeyInput}
                    onChange={(e) => setApiKeyInput(e.target.value)}
                    placeholder="sk-proj-..."
                    autoComplete="off"
                    spellCheck={false}
                    style={{ width: '100%', paddingRight: 40 }}
                  />
                  <button
                    type="button"
                    onClick={() => setShowKey((s) => !s)}
                    aria-label={showKey ? 'Hide API key' : 'Show API key'}
                    style={{
                      position: 'absolute',
                      right: 8,
                      top: '50%',
                      transform: 'translateY(-50%)',
                      background: 'transparent',
                      border: 'none',
                      cursor: 'pointer',
                      color: 'var(--text-muted)',
                      display: 'flex',
                    }}
                  >
                    {showKey ? <EyeOff size={15} /> : <Eye size={15} />}
                  </button>
                </div>

                <button
                  className="btn-primary"
                  onClick={() => void handleSaveKey()}
                  disabled={busyAction !== null || !apiKeyInput.trim()}
                >
                  {busyAction === 'save' ? 'Saving...' : 'Save API Key'}
                </button>

                <button
                  className="btn-secondary"
                  onClick={() => void handleTestConnection()}
                  disabled={busyAction !== null || !apiKeyInput.trim()}
                >
                  {busyAction === 'test' ? 'Testing...' : 'Test Connection'}
                </button>

                {replacing && (
                  <button
                    className="btn-secondary"
                    onClick={() => {
                      setReplacing(false);
                      setApiKeyInput('');
                    }}
                  >
                    Cancel
                  </button>
                )}
              </div>
              <div style={{ fontSize: 12, color: 'var(--text-muted)', display: 'flex', alignItems: 'center', gap: 6 }}>
                <ShieldCheck size={13} />
                <span>
                  Submitted directly to Nasiko (<span className="mono">POST /api/secrets</span> +{' '}
                  <span className="mono">POST /api/llm-configs</span>). Cleared from UI memory immediately after save.
                </span>
              </div>
            </div>
          )}

          {openAiStatus.connectionMessage && (
            <div style={{ fontSize: 12.5, color: 'var(--text-secondary)' }}>
              <strong>Status note:</strong> {openAiStatus.connectionMessage}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
