import type {
  DatasetView,
  ExplorerRow,
  ModelComparisonRow,
  RecommendationResult,
  RunView,
  SafetyGateEvaluation,
} from '../types/nasiko';

export const MIN_RECOMMENDED_SAMPLES = 15;

export function buildModelComparisonRows(run: RunView): ModelComparisonRow[] {
  const report = run.report ?? [];

  return run.models.map((rm) => {
    const summary = report.find((s) => s.model === rm.name || s.model === rm.model);
    const modelResults = run.results.filter((r) => r.model_id === rm.id);

    const doneResults = modelResults.filter((r) => r.status === 'done');
    const resolvedFromResults = doneResults.filter((r) => r.resolved === true).length;
    const attempts = summary?.attempts ?? doneResults.length;
    const resolvedRate =
      summary?.resolved.value ?? (attempts > 0 ? resolvedFromResults / attempts : 0);
    const resolvedCount = Math.round(resolvedRate * attempts);
    const failedCount = Math.max(0, attempts - resolvedCount);

    const low95 = summary?.resolved.low95 ?? Math.max(0, resolvedRate - 0.15);
    const high95 = summary?.resolved.high95 ?? Math.min(1, resolvedRate + 0.15);
    const ciWidth = high95 - low95;
    const confidenceLabel: 'high' | 'moderate' | 'low' =
      attempts >= 20 && ciWidth < 0.35
        ? 'high'
        : attempts >= MIN_RECOMMENDED_SAMPLES
          ? 'moderate'
          : 'low';

    const totalCostUsd =
      summary?.cost_usd ?? doneResults.reduce((acc, r) => acc + (r.cost_usd ?? 0), 0);
    const costPerTaskUsd = attempts > 0 ? totalCostUsd / attempts : 0;
    const costPerResolvedUsd =
      summary?.cost_per_resolved ?? (resolvedCount > 0 ? totalCostUsd / resolvedCount : null);

    const latencies = doneResults
      .map((r) => r.latency_ms)
      .filter((v): v is number => typeof v === 'number');
    const avgExecutionTimeSec =
      latencies.length > 0
        ? latencies.reduce((a, b) => a + b, 0) / latencies.length / 1000
        : 0;

    return {
      modelId: rm.id,
      modelName: rm.name,
      provider: rm.provider,
      isControl: summary?.is_control ?? rm.is_control ?? false,
      attempts,
      resolvedCount,
      failedCount,
      resolvedRate,
      low95,
      high95,
      confidenceLabel,
      totalCostUsd,
      costPerTaskUsd,
      costPerResolvedUsd,
      avgExecutionTimeSec,
      savingVsControlPct:
        summary?.saving_vs_control !== null && summary?.saving_vs_control !== undefined
          ? summary.saving_vs_control * 100
          : null,
      matchRate: summary?.match_rate?.value ?? null,
      failures: summary?.failures ?? {},
      insufficientData: attempts < MIN_RECOMMENDED_SAMPLES,
    };
  });
}

export function buildExplorerRows(dataset: DatasetView, run: RunView): ExplorerRow[] {
  const taskMap = new Map(dataset.tasks.map((t) => [t.id, t]));
  const modelMap = new Map(run.models.map((m) => [m.id, m]));

  return run.results.map((res) => {
    const task = taskMap.get(res.task_id);
    const model = modelMap.get(res.model_id);

    return {
      attemptId: res.attempt_id,
      taskId: res.task_id,
      taskName: task?.title ?? res.task_id,
      repository: task?.repo ?? 'unknown/repo',
      difficulty: task?.difficulty ?? 'medium',
      modelName: model?.name ?? res.model_id,
      provider: model?.provider ?? 'unknown',
      status: res.status,
      resolved: res.resolved,
      score: res.score,
      failToPass: task?.fail_to_pass ?? 0,
      passToPass: task?.pass_to_pass ?? 0,
      failureReason: res.failure,
      actualRouterCostUsd: res.cost_usd,
      latencySec: res.latency_ms !== null ? res.latency_ms / 1000 : null,
      isControl: model?.is_control ?? false,
    };
  });
}

export function computeRecommendation(
  rows: ModelComparisonRow[],
  maxDegradationPct = 10
): RecommendationResult {
  const control = rows.find((r) => r.isControl) ?? rows[0] ?? null;
  const warnings: string[] = [];

  const candidates = rows
    .filter((r) => !control || r.modelId !== control.modelId)
    .map((m) => {
      const ciWidth = m.high95 - m.low95;
      const degradationPct = control ? (control.resolvedRate - m.resolvedRate) * 100 : 0;
      const savingsPct = m.savingVsControlPct ?? 0;

      const score =
        (m.insufficientData ? -100 : 0) +
        savingsPct * 0.6 -
        Math.max(0, degradationPct) * 3.5;

      let warning: string | null = null;
      if (m.insufficientData) {
        warning = `Only ${m.attempts} attempts recorded (minimum ${MIN_RECOMMENDED_SAMPLES} required for statistical confidence; 95% CI width is ${(ciWidth * 100).toFixed(0)}%).`;
      } else if (degradationPct > maxDegradationPct) {
        warning = `Performance drops ${degradationPct.toFixed(1)}% below baseline (${control?.modelName}), exceeding production tolerance.`;
      }

      return {
        model: m,
        score,
        confidenceLabel: m.confidenceLabel,
        insufficientData: m.insufficientData,
        warning,
      };
    })
    .sort((a, b) => b.score - a.score);

  const eligible = candidates.filter(
    (c) =>
      !c.insufficientData &&
      (!control || (control.resolvedRate - c.model.resolvedRate) * 100 <= maxDegradationPct)
  );

  const best = eligible[0] ?? null;

  for (const c of candidates) {
    if (c.insufficientData && c.warning) {
      warnings.push(`${c.model.modelName}: ${c.warning}`);
    }
  }

  const confidenceScorePct = best
    ? Math.round(Math.max(0, Math.min(99, (1 - (best.model.high95 - best.model.low95)) * 115)))
    : 0;

  const projectedMonthlySavingsUsd =
    best && control
      ? Math.max(0, (control.costPerTaskUsd - best.model.costPerTaskUsd) * 2500)
      : 0;

  let summaryText =
    'Collect at least 15 graded tasks per candidate model to verify whether a cheaper model is suitable for your workload.';
  if (best && control) {
    const drop = Math.max(0, (control.resolvedRate - best.model.resolvedRate) * 100);
    summaryText = `Yes — ${best.model.modelName} is suitable for your workload. Across ${best.model.attempts} verified tasks, it solves ${(best.model.resolvedRate * 100).toFixed(1)}% (within ${drop.toFixed(1)}% of ${control.modelName}) while cutting router cost by ${(best.model.savingVsControlPct ?? 0).toFixed(0)}%.`;
  }

  return {
    recommendedModel: best?.model ?? null,
    controlModel: control,
    confidenceLevel: best?.confidenceLabel ?? 'low',
    confidenceScorePct,
    projectedMonthlySavingsUsd,
    warnings,
    summaryText,
    candidates,
  };
}

export function evaluateSafetyGate(
  control: ModelComparisonRow,
  candidate: ModelComparisonRow,
  maxAllowedDegradationPct: number,
  minRequiredSamples = MIN_RECOMMENDED_SAMPLES
): SafetyGateEvaluation {
  const degradationPct = (control.resolvedRate - candidate.resolvedRate) * 100;
  const confidenceWidth = (candidate.high95 - candidate.low95) * 100;
  const costSavingsPct = candidate.savingVsControlPct;
  const reasons: string[] = [];

  if (candidate.attempts < minRequiredSamples) {
    reasons.push(
      `Insufficient sample size: ${candidate.modelName} has only ${candidate.attempts} evaluated attempts (minimum required: ${minRequiredSamples}).`
    );
    reasons.push(
      `95% confidence interval spans ${confidenceWidth.toFixed(1)} percentage points (${(candidate.low95 * 100).toFixed(1)}% – ${(candidate.high95 * 100).toFixed(1)}%), making true reliability too uncertain to recommend switching.`
    );
    return {
      status: 'insufficient_evidence',
      controlModel: control.modelName,
      candidateModel: candidate.modelName,
      controlResolvedRate: control.resolvedRate,
      candidateResolvedRate: candidate.resolvedRate,
      degradationPct,
      maxAllowedDegradationPct,
      costSavingsPct,
      sampleSize: candidate.attempts,
      minRequiredSamples,
      confidenceWidth,
      reasons,
    };
  }

  if (degradationPct > maxAllowedDegradationPct) {
    reasons.push(
      `Performance degradation (${degradationPct.toFixed(1)}%) exceeds your acceptable limit of ${maxAllowedDegradationPct.toFixed(1)}%.`
    );
    reasons.push(
      `${candidate.modelName} resolved ${(candidate.resolvedRate * 100).toFixed(1)}% of tasks (${candidate.resolvedCount}/${candidate.attempts}) compared to ${(control.resolvedRate * 100).toFixed(1)}% (${control.resolvedCount}/${control.attempts}) for ${control.modelName}.`
    );
    const topFailures = Object.entries(candidate.failures)
      .sort((a, b) => b[1] - a[1])
      .slice(0, 2)
      .map(([k, v]) => `${k} (${v})`)
      .join(', ');
    if (topFailures) {
      reasons.push(`Primary failure causes observed: ${topFailures}.`);
    }
    return {
      status: 'blocked',
      controlModel: control.modelName,
      candidateModel: candidate.modelName,
      controlResolvedRate: control.resolvedRate,
      candidateResolvedRate: candidate.resolvedRate,
      degradationPct,
      maxAllowedDegradationPct,
      costSavingsPct,
      sampleSize: candidate.attempts,
      minRequiredSamples,
      confidenceWidth,
      reasons,
    };
  }

  reasons.push(
    `Degradation (${Math.max(0, degradationPct).toFixed(1)}%) stays within your ${maxAllowedDegradationPct.toFixed(1)}% acceptable threshold.`
  );
  reasons.push(
    `Sample coverage meets threshold (${candidate.attempts} attempts, 95% CI ${(candidate.low95 * 100).toFixed(1)}%–${(candidate.high95 * 100).toFixed(1)}%) with ${((candidate.matchRate ?? 0) * 100).toFixed(0)}% task parity vs ${control.modelName}.`
  );
  if (costSavingsPct !== null) {
    reasons.push(
      `Switching saves ${costSavingsPct.toFixed(1)}% per task ($${candidate.costPerTaskUsd.toFixed(3)} vs $${control.costPerTaskUsd.toFixed(3)}).`
    );
  }

  return {
    status: 'approved',
    controlModel: control.modelName,
    candidateModel: candidate.modelName,
    controlResolvedRate: control.resolvedRate,
    candidateResolvedRate: candidate.resolvedRate,
    degradationPct,
    maxAllowedDegradationPct,
    costSavingsPct,
    sampleSize: candidate.attempts,
    minRequiredSamples,
    confidenceWidth,
    reasons,
  };
}
