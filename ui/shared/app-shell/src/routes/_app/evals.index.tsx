import { createFileRoute } from '@tanstack/react-router'
import { EvalsHome } from '@nasiko/features/evals/EvalsHome'

/** Every eval, cost first (docs/superpowers/specs/2026-11-27-evals-redesign.md). */
export const Route = createFileRoute('/_app/evals/')({ component: EvalsHome })
