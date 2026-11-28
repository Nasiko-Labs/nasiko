import {
  Activity,
  Compass,
  Database,
  GitCompare,
  LayoutDashboard,
  ListChecks,
  Menu,
  Plug,
  Plus,
  RefreshCw,
  Settings,
  ShieldCheck,
  Sparkles,
  X,
} from 'lucide-react';
import { useCallback, useEffect, useMemo, useState } from 'react';
import { NewEvaluationWizard } from './components/NewEvaluationWizard';
import { EvaluationExplorerScreen } from './pages/EvaluationExplorerScreen';
import { IntegrationsScreen } from './pages/IntegrationsScreen';
import { ModelComparisonScreen } from './pages/ModelComparisonScreen';
import { OnboardingScreen } from './pages/OnboardingScreen';
import { OverviewScreen } from './pages/OverviewScreen';
import { SafetyGateScreen } from './pages/SafetyGateScreen';
import { SettingsScreen } from './pages/SettingsScreen';
import { SmartRecommendationScreen } from './pages/SmartRecommendationScreen';
import {
  buildExplorerRows,
  buildModelComparisonRows,
  computeRecommendation,
} from './services/analytics';
import {
  getOpenAiProviderStatus,
  loadNasikoData,
  type NasikoDataBundle,
} from './services/nasikoApi';
import type { DataSourceMode, OpenAiProviderStatus, RunView } from './types/nasiko';

type TabId =
  | 'overview'
  | 'onboarding'
  | 'comparison'
  | 'explorer'
  | 'recommendation'
  | 'safety'
  | 'settings'
  | 'integrations';

const DEFAULT_OPENAI_STATUS: OpenAiProviderStatus = {
  secretStored: false,
  secretName: 'OPENAI_API_KEY',
  secretUpdatedAt: null,
  activeConfig: null,
  selectedModel: 'gpt-4o-mini',
  availableModels: [],
  connectionTested: false,
  connectionOk: null,
  connectionMessage: null,
};

export function App() {
  const [activeTab, setActiveTab] = useState<TabId>('overview');
  const [mode, setMode] = useState<DataSourceMode>('mock');
  const [bundle, setBundle] = useState<NasikoDataBundle | null>(null);
  const [openAiStatus, setOpenAiStatus] = useState<OpenAiProviderStatus>(DEFAULT_OPENAI_STATUS);
  const [loading, setLoading] = useState<boolean>(true);
  const [error, setError] = useState<string | null>(null);
  const [mobileMenuOpen, setMobileMenuOpen] = useState<boolean>(false);
  const [wizardOpen, setWizardOpen] = useState<boolean>(false);

  const fetchData = useCallback(async (targetMode: DataSourceMode) => {
    setLoading(true);
    setError(null);
    try {
      const [data, oai] = await Promise.all([
        loadNasikoData(targetMode),
        getOpenAiProviderStatus(targetMode).catch(() => DEFAULT_OPENAI_STATUS),
      ]);
      setBundle(data);
      setOpenAiStatus(oai);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to load evaluation data');
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    let active = true;
    Promise.all([
      loadNasikoData(mode),
      getOpenAiProviderStatus(mode).catch(() => DEFAULT_OPENAI_STATUS),
    ])
      .then(([data, oai]) => {
        if (active) {
          setBundle(data);
          setOpenAiStatus(oai);
          setError(null);
          setLoading(false);
        }
      })
      .catch((err) => {
        if (active) {
          setError(err instanceof Error ? err.message : 'Failed to load evaluation data');
          setLoading(false);
        }
      });
    return () => {
      active = false;
    };
  }, [mode]);

  const modelRows = useMemo(
    () => (bundle ? buildModelComparisonRows(bundle.run) : []),
    [bundle]
  );

  const explorerRows = useMemo(
    () => (bundle ? buildExplorerRows(bundle.dataset, bundle.run) : []),
    [bundle]
  );

  const recommendation = useMemo(() => computeRecommendation(modelRows, 10), [modelRows]);

  const handleTabSelect = (id: TabId) => {
    setActiveTab(id);
    setMobileMenuOpen(false);
  };

  const handleRunCompleted = useCallback((completedRun: RunView) => {
    setBundle((prev) => {
      if (!prev) return prev;
      return {
        ...prev,
        run: completedRun.results.length > 0 ? completedRun : prev.run,
      };
    });
  }, []);

  return (
    <div className="app-shell">
      {/* Sidebar */}
      <aside className={`sidebar ${mobileMenuOpen ? 'open' : ''}`}>
        <div className="sidebar-brand">
          <div className="brand-icon">
            <Activity size={18} />
          </div>
          <div>
            <div className="brand-name">ModelLens</div>
            <span className="brand-sub">Nasiko · Direction 3</span>
          </div>
          <button
            className="btn-secondary mobile-menu-btn"
            style={{ marginLeft: 'auto', padding: '4px 6px' }}
            onClick={() => setMobileMenuOpen(false)}
            aria-label="Close navigation"
          >
            <X size={15} />
          </button>
        </div>

        <nav className="sidebar-nav" aria-label="Primary navigation">
          <div className="nav-section-label">Getting Started</div>
          <button
            className={`nav-item ${activeTab === 'onboarding' ? 'active' : ''}`}
            onClick={() => handleTabSelect('onboarding')}
          >
            <span className="nav-item-left">
              <Compass size={16} />
              <span>Onboarding</span>
            </span>
          </button>

          <div className="nav-section-label">Evaluation Pipeline</div>
          <button
            className={`nav-item ${activeTab === 'overview' ? 'active' : ''}`}
            onClick={() => handleTabSelect('overview')}
          >
            <span className="nav-item-left">
              <LayoutDashboard size={16} />
              <span>Overview Dashboard</span>
            </span>
          </button>
          <button
            className={`nav-item ${activeTab === 'comparison' ? 'active' : ''}`}
            onClick={() => handleTabSelect('comparison')}
          >
            <span className="nav-item-left">
              <GitCompare size={16} />
              <span>Model Comparison</span>
            </span>
          </button>
          <button
            className={`nav-item ${activeTab === 'explorer' ? 'active' : ''}`}
            onClick={() => handleTabSelect('explorer')}
          >
            <span className="nav-item-left">
              <ListChecks size={16} />
              <span>Evaluation Explorer</span>
            </span>
          </button>

          <div className="nav-section-label">Decision Intelligence</div>
          <button
            className={`nav-item ${activeTab === 'recommendation' ? 'active' : ''}`}
            onClick={() => handleTabSelect('recommendation')}
          >
            <span className="nav-item-left">
              <Sparkles size={16} />
              <span>Smart Recommendation</span>
            </span>
          </button>
          <button
            className={`nav-item ${activeTab === 'safety' ? 'active' : ''}`}
            onClick={() => handleTabSelect('safety')}
          >
            <span className="nav-item-left">
              <ShieldCheck size={16} />
              <span>Switching Safety Gate</span>
            </span>
          </button>

          <div className="nav-section-label">Configuration</div>
          <button
            className={`nav-item ${activeTab === 'settings' ? 'active' : ''}`}
            onClick={() => handleTabSelect('settings')}
          >
            <span className="nav-item-left">
              <Settings size={16} />
              <span>Settings &amp; AI Keys</span>
            </span>
          </button>
          <button
            className={`nav-item ${activeTab === 'integrations' ? 'active' : ''}`}
            onClick={() => handleTabSelect('integrations')}
          >
            <span className="nav-item-left">
              <Plug size={16} />
              <span>Integrations</span>
            </span>
          </button>
        </nav>

        <div className="sidebar-footer">
          <div style={{ fontWeight: 600, color: 'var(--text)' }}>TALK-N-OPS AI-BUILDATHON</div>
          <div style={{ marginTop: 2 }}>Direction 3 · Pipeline &amp; Reports</div>
        </div>
      </aside>

      {/* Main Content */}
      <div className="main-area">
        <header className="topbar">
          <div className="topbar-left">
            <button
              className="btn-secondary mobile-menu-btn"
              style={{ padding: '6px 8px' }}
              onClick={() => setMobileMenuOpen(true)}
              aria-label="Open navigation"
            >
              <Menu size={16} />
            </button>
            {bundle && (
              <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                <span className="badge">
                  <Database size={12} />
                  <span className="mono">{bundle.dataset.id}</span>
                </span>
                <span className="badge">
                  Run: <span className="mono">{bundle.run.id}</span>
                </span>
              </div>
            )}
          </div>

          <div className="topbar-right">
            <button
              className="btn-primary"
              onClick={() => setWizardOpen(true)}
              disabled={!bundle}
            >
              <Plus size={15} />
              New Evaluation
            </button>

            <button
              className={`badge ${mode === 'mock' ? 'badge-amber' : 'badge-green'}`}
              style={{ cursor: 'pointer', padding: '5px 10px' }}
              onClick={() => setMode((m) => (m === 'mock' ? 'live' : 'mock'))}
              title="Toggle between Demo Mode and Live Nasiko Server (http://localhost:8080)"
            >
              <span
                style={{
                  width: 7,
                  height: 7,
                  borderRadius: '50%',
                  background: mode === 'mock' ? '#d97706' : '#059669',
                }}
              />
              {mode === 'mock' ? 'DEMO DATA' : 'LIVE NASIKO'}
            </button>

            <button
              className="btn-secondary"
              onClick={() => void fetchData(mode)}
              disabled={loading}
              style={{ padding: '6px 10px' }}
              aria-label="Refresh evaluation data"
            >
              <RefreshCw size={14} />
              Refresh
            </button>
          </div>
        </header>

        <main className="page-content">
          {mode === 'mock' && (
            <div className="mock-banner">
              <div>
                <strong>Demo Data Mode:</strong> Displaying clearly labelled sample data matching
                Nasiko&apos;s <span className="mono">/api/evals/*</span> schema while{' '}
                <span className="mono">http://localhost:8080</span> is offline or building.
              </div>
              <div style={{ display: 'flex', gap: 8 }}>
                <button
                  className="btn-secondary"
                  style={{ padding: '4px 10px', fontSize: 12 }}
                  onClick={() => setActiveTab('onboarding')}
                >
                  Open Setup
                </button>
                <button
                  className="btn-secondary"
                  style={{ padding: '4px 10px', fontSize: 12 }}
                  onClick={() => setMode('live')}
                >
                  Connect Live Server
                </button>
              </div>
            </div>
          )}

          {mode === 'live' && bundle?.integration.nasikoServerConnected && !bundle.integration.authenticated && (
            <div className="mock-banner">
              <div>
                <strong>Nasiko Server Online (Sign-In Needed):</strong> Connected to{' '}
                <span className="mono">http://localhost:8080</span>. Sign in on Settings to sync encrypted OpenAI keys and live evaluation runs.
              </div>
              <button
                className="btn-primary"
                style={{ padding: '4px 12px', fontSize: 12 }}
                onClick={() => setActiveTab('settings')}
              >
                Sign In on Settings
              </button>
            </div>
          )}

          {mode === 'live' && bundle?.integration.authenticated && bundle.runs.length === 0 && (
            <div className="mock-banner">
              <div>
                <strong>Connected as {bundle.integration.username}:</strong> No real evaluation runs exist on Nasiko yet. Launch an evaluation or preview sample metrics in Demo Data mode.
              </div>
              <div style={{ display: 'flex', gap: 8 }}>
                <button
                  className="btn-secondary"
                  style={{ padding: '4px 10px', fontSize: 12 }}
                  onClick={() => setMode('mock')}
                >
                  Preview Demo Data
                </button>
                <button
                  className="btn-primary"
                  style={{ padding: '4px 10px', fontSize: 12 }}
                  onClick={() => setWizardOpen(true)}
                >
                  New Evaluation
                </button>
              </div>
            </div>
          )}

          {error && (
            <div className="offline-banner">
              <div>
                <strong>Nasiko Backend Unavailable:</strong> {error}
              </div>
              <div style={{ display: 'flex', gap: 8 }}>
                <button className="btn-secondary" onClick={() => setActiveTab('settings')}>
                  Open Settings
                </button>
                <button className="btn-secondary" onClick={() => void fetchData('live')}>
                  Retry
                </button>
                <button className="btn-primary" onClick={() => setMode('mock')}>
                  Switch to Demo Data
                </button>
              </div>
            </div>
          )}

          {loading && !bundle ? (
            <div className="card" style={{ padding: 48, textAlign: 'center', color: 'var(--text-muted)' }}>
              Loading ModelLens evaluation telemetry...
            </div>
          ) : (
            bundle && (
              <>
                {activeTab === 'onboarding' && (
                  <OnboardingScreen
                    mode={mode}
                    integration={bundle.integration}
                    openAiStatus={openAiStatus}
                    hasRuns={bundle.runs.length > 0}
                    onRetryConnection={() => fetchData(mode)}
                    onOpenSettings={() => setActiveTab('settings')}
                    onStartEvaluation={() => setWizardOpen(true)}
                    onSwitchToOverview={() => setActiveTab('overview')}
                  />
                )}
                {activeTab === 'overview' && (
                  <OverviewScreen
                    dataset={bundle.dataset}
                    run={bundle.run}
                    models={modelRows}
                    recommendation={recommendation}
                    onNavigate={(tab) => setActiveTab(tab)}
                    onNewEvaluation={() => setWizardOpen(true)}
                  />
                )}
                {activeTab === 'comparison' && <ModelComparisonScreen models={modelRows} />}
                {activeTab === 'explorer' && <EvaluationExplorerScreen rows={explorerRows} />}
                {activeTab === 'recommendation' && (
                  <SmartRecommendationScreen
                    recommendation={recommendation}
                    onOpenSafetyGate={() => setActiveTab('safety')}
                  />
                )}
                {activeTab === 'safety' && <SafetyGateScreen models={modelRows} />}
                {activeTab === 'settings' && (
                  <SettingsScreen
                    mode={mode}
                    integration={bundle.integration}
                    openAiStatus={openAiStatus}
                    onStatusUpdated={setOpenAiStatus}
                    onAuthSuccess={() => fetchData('live')}
                  />
                )}
                {activeTab === 'integrations' && (
                  <IntegrationsScreen
                    integration={bundle.integration}
                    mode={mode}
                    onModeChange={setMode}
                    onRefresh={() => void fetchData(mode)}
                  />
                )}
              </>
            )
          )}
        </main>
      </div>

      {bundle && (
        <NewEvaluationWizard
          open={wizardOpen}
          mode={mode}
          dataset={bundle.dataset}
          onClose={() => setWizardOpen(false)}
          onRunCompleted={handleRunCompleted}
        />
      )}
    </div>
  );
}

export default App;
