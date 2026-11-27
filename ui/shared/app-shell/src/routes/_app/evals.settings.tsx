import { createFileRoute } from '@tanstack/react-router'
import { EvalSettingsPage } from '@nasiko/features/evals/EvalSettingsPage'

/** Eval settings, admins only (docs/superpowers/specs/2026-11-27-evals-redesign.md). */
export const Route = createFileRoute('/_app/evals/settings')({ component: EvalSettingsPage })
