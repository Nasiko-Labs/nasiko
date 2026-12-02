import { createFileRoute } from '@tanstack/react-router'
import { prefetchCode } from '@nasiko/features/chat/coding/api'
import { CodePage } from '@nasiko/features/code/CodePage'
import { codeSearchSchema } from '@nasiko/features/code/search'

/** Code: start a coding session (`?harness=` picks the harness) and find your sessions. */
export const Route = createFileRoute('/_app/code/')({
  validateSearch: codeSearchSchema,
  // Hover or touch intent on a link starts the page's first requests; a direct load fetches from the page (plan §8 Phase 3).
  loader: ({ context, preload }) => {
    if (preload) prefetchCode(context.queryClient)
  },
  component: CodeRoute,
})

function CodeRoute() {
  return <CodePage search={Route.useSearch()} />
}
