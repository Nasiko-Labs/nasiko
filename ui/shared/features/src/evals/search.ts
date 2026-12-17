/** Evals URL state (docs/superpowers/specs/2026-11-27-evals-redesign.md). Junk falls back instead of throwing. */
import { z } from 'zod/mini'
import { opt, text } from '@nasiko/ui/lib/search'

/** `/evals/new?sessions=a,b`: the sessions picked in Observe › Sessions, ticked on arrival. */
export const newEvalSearchSchema = z.object({ sessions: opt(text) })
export type NewEvalSearch = z.infer<typeof newEvalSearchSchema>

/** `/evals/$id`: the run shown (`run`), the task drawer (`task` + `model`), and "test another model" (`step`). */
export const evalSearchSchema = z.object({
  run: opt(text),
  task: opt(text),
  model: opt(text),
  step: opt(z.enum(['models'])),
})
export type EvalSearch = z.infer<typeof evalSearchSchema>

/** `/evals`: All evals' sort and filters. Absent is newest first, everything; a value no eval has falls back to all. */
export const evalsHomeSearchSchema = z.object({
  sort: opt(z.enum(['new', 'old'])),
  repo: opt(text),
  model: opt(text),
  team: opt(text),
})
export type EvalsHomeSearch = z.infer<typeof evalsHomeSearchSchema>
