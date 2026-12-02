import { createFileRoute } from '@tanstack/react-router'
import { prefetchChat } from '@nasiko/features/chat/api'
import { prefetchCode } from '@nasiko/features/chat/coding/api'
import { CodeSessionPage } from '@nasiko/features/code/CodeSessionPage'
import { codeSessionSearchSchema } from '@nasiko/features/code/search'

/**
 * A coding session's workspace, the one home of coding sessions (`/chat/<id>` of one moves here). A sibling of /code
 * (not nested), so the page owns its full-height layout. Like Chat's, it doesn't remount per session: the rail stays
 * put and the conversation is keyed by the session.
 */
export const Route = createFileRoute('/_app/code/$sessionId')({
  validateSearch: codeSessionSearchSchema,
  // Hover or touch intent on a link starts the page's first requests: the rail's list, the chat's row and history.
  loader: ({ context, params, preload }) => {
    if (!preload) return
    prefetchCode(context.queryClient)
    prefetchChat(context.queryClient, params.sessionId)
  },
  component: CodeSessionRoute,
})

function CodeSessionRoute() {
  const { sessionId } = Route.useParams()
  return <CodeSessionPage sessionId={sessionId} search={Route.useSearch()} />
}
