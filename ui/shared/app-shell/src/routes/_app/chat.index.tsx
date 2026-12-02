import { createFileRoute, redirect } from '@tanstack/react-router'
import { prefetchChat } from '@nasiko/features/chat/api'
import { ChatPage } from '@nasiko/features/chat/ChatPage'
import { agentParamText, chatSearchSchema } from '@nasiko/features/chat/search'

/** A new chat: `?agent=` picks the agent (a UUID or a name, plan §6.11). */
export const Route = createFileRoute('/_app/chat/')({
  validateSearch: chatSearchSchema,
  // Coding sessions start in Code: `/chat?harness=<id>` (an older link) opens its launcher on that harness. `?agent=`
  // decides first, as it does on this page.
  beforeLoad: ({ search }) => {
    if (search.agent === undefined && search.harness !== undefined)
      throw redirect({
        to: '/code',
        search: { harness: agentParamText(search.harness), mock: search.mock, debug: search.debug },
        replace: true,
      })
  },
  // Hover or touch intent on a link starts the page's first requests; a direct load fetches from the page (plan §8 Phase 3).
  loader: ({ context, preload }) => {
    if (preload) prefetchChat(context.queryClient)
  },
  component: NewChatRoute,
})

function NewChatRoute() {
  return <ChatPage search={Route.useSearch()} />
}
