import { createFileRoute } from '@tanstack/react-router'
import { NewEvalPage } from '@nasiko/features/evals/NewEvalPage'
import { newEvalSearchSchema } from '@nasiko/features/evals/search'

/** New eval: pick sessions, or (admins and team leads) choose a scope (docs/superpowers/specs/2026-11-27-evals-redesign.md). */
export const Route = createFileRoute('/_app/evals/new')({
  validateSearch: newEvalSearchSchema,
  component: NewEvalRoute,
})

function NewEvalRoute() {
  const { sessions } = Route.useSearch()
  return <NewEvalPage preset={sessions ? sessions.split(',').filter(Boolean) : []} />
}
