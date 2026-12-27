import { queryOptions } from '@tanstack/react-query'
import { apiFetch } from './client'

/** The caller's claims from GET /api/me (nasiko-server `Claims`). App-wide, not feature-specific. */
export interface Me {
  sub: string
  username: string
  is_superuser: boolean
  /** The caller's workspace role (`users.role`). Absent on an older server. Not the dashboard's `role`, which means Nasiko staff. */
  role?: string
  /** Manages every user's agents, MCP servers and providers (a superuser, or an admin on a dedicated plane). Absent on an older server. */
  manages_all_resources?: boolean
}

/** Whether the caller is a workspace admin (the creator included), as `AuthService::can_manage_users` decides. An older server without `role`: superuser only. */
export const canManageUsers = (me: Me | undefined): boolean =>
  !!me && (me.is_superuser || me.role === 'admin')

/** Whether the caller manages other users' agents, MCP servers and providers. An older server without the field: superuser only. */
export const managesAllResources = (me: Me | undefined): boolean =>
  !!me && (me.manages_all_resources ?? me.is_superuser)

const authKeys = { me: ['me'] as const }

/** GET /api/me — returns the caller's claims ({sub, username, is_superuser, role}); 401 when not logged in. */
export const meQuery = queryOptions({
  queryKey: authKeys.me,
  queryFn: ({ signal }) => apiFetch<Me>('/api/me', { signal }),
  // The _app guard awaits it on every entry: a down server must show its page now, not after retries.
  retry: false,
  staleTime: 60_000,
})

export interface LoginResult {
  token: string
  user_id: string
  username: string
  is_superuser: boolean
  expires_in: number
}

/** POST /api/auth/login — sets the HttpOnly access_token cookie (same-origin via the proxy). */
export function login(username: string, password: string, timeout?: number): Promise<LoginResult> {
  return apiFetch<LoginResult>('/api/auth/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ username, password }),
    timeout,
  })
}

/**
 * Only same-app relative paths may be used as a post-login redirect target.
 * Rejects absolute URLs, protocol-relative `//host`, backslash tricks and any
 * /login variant (which would loop).
 */
export function safeRedirect(target: unknown, fallback = '/'): string {
  if (typeof target !== 'string') return fallback
  if (!target.startsWith('/') || target.startsWith('//') || target.includes('\\')) return fallback
  if (/^\/login(?=$|[/?#])/.test(target)) return fallback
  return target
}

/** POST /api/auth/logout — clears the login cookie (nasiko-server `auth/login.rs`). */
export function logout(timeout?: number): Promise<unknown> {
  return apiFetch<unknown>('/api/auth/logout', { method: 'POST', timeout })
}
