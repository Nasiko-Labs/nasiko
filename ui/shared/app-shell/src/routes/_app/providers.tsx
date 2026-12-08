import { createFileRoute } from '@tanstack/react-router'
import { ProvidersPage } from '@nasiko/features/router/ProvidersPage'

export const Route = createFileRoute('/_app/providers')({ component: ProvidersPage })
