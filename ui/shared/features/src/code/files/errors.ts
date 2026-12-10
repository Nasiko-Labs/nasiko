/**
 * The Files panel's refusals, read from the server's codes (`sessions/routes/workspace.rs` `FilesError`,
 * `browse_error`, `routes.rs` `workspace_error`, `wake_session`): which ones are about the whole workspace (its sandbox
 * asleep, waking, stopping, unreachable or too old for the panel, or the session gone) and which about one path or one save.
 */
import { ApiError, isTimeoutError } from '@nasiko/data-access/client'

/** The workspace as a whole can't be read, and why. */
export type WorkspaceIssue =
  /** Its sandbox is suspended (`409 sandbox_not_running`, `parked`): Wake starts it. */
  | 'asleep'
  /** Its sandbox is starting (a Wake, an open or a turn): wait for it. */
  | 'starting'
  /** Its sandbox is going to sleep: wait, then Wake. */
  | 'stopping'
  /** The session is gone (`404 session_not_found`). */
  | 'gone'
  /** The sandbox didn't answer (`502 sandbox_error`) or the request didn't arrive. */
  | 'unreachable'
  /** The sandbox runs a shim from before the Files panel (`409 shim_outdated`): only a new sandbox has it. */
  | 'outdated'

const bodyField = (error: ApiError, field: string): unknown =>
  error.body && typeof error.body === 'object'
    ? (error.body as Record<string, unknown>)[field]
    : undefined

/** The sandbox's state a `409 sandbox_not_running` (or a wake's `409 session_busy`) names. */
const runtimeStateOf = (error: ApiError) => {
  const state = bodyField(error, 'runtime_state')
  return typeof state === 'string' ? state : null
}

/** What a refusal says about the workspace as a whole, or null when it is about one path (or not a refusal). */
export function workspaceIssue(error: unknown): WorkspaceIssue | null {
  if (isTimeoutError(error)) return 'unreachable'
  if (!(error instanceof ApiError)) return null
  if (error.code === 'sandbox_not_running') {
    const state = runtimeStateOf(error)
    return state === 'starting' ? 'starting' : state === 'stopping' ? 'stopping' : 'asleep'
  }
  if (error.code === 'session_not_found') return 'gone'
  if (error.code === 'shim_outdated') return 'outdated'
  if (error.code === 'sandbox_error' || error.status >= 500) return 'unreachable'
  return null
}

/** One path's refusal: gone (`not_found`), not a folder or not a file, forbidden (`home`), or anything else. */
export type PathIssue = 'notFound' | 'notADirectory' | 'notAFile' | 'forbidden' | 'failed'

export function pathIssue(error: unknown): PathIssue {
  if (!(error instanceof ApiError)) return 'failed'
  switch (error.code) {
    case 'not_found':
      return 'notFound'
    case 'not_a_directory':
      return 'notADirectory'
    case 'not_a_file':
      return 'notAFile'
    case 'path_forbidden':
      return 'forbidden'
    default:
      return 'failed'
  }
}

/** Why a save didn't write. */
export type SaveProblem =
  /**
   * The file changed since it was read (`409 file_changed`): `currentVersion` is the one to save against to write over
   * it, `""` when the file is gone, null when a folder now has its name.
   */
  | { kind: 'conflict'; currentVersion: string | null }
  | { kind: 'workspace'; issue: WorkspaceIssue }
  /** Over 8 MiB (`413 file_too_large`). */
  | { kind: 'tooLarge' }
  /** In the harness's `home` (`403 path_forbidden`), or a path the server won't take (`400 bad_path`). */
  | { kind: 'forbidden' }
  | { kind: 'failed' }

export function saveProblem(error: unknown): SaveProblem {
  if (error instanceof ApiError) {
    if (error.code === 'file_changed') {
      const v = bodyField(error, 'current_version')
      return { kind: 'conflict', currentVersion: typeof v === 'string' ? v : null }
    }
    if (error.code === 'file_too_large' || error.status === 413) return { kind: 'tooLarge' }
    if (error.code === 'path_forbidden' || error.code === 'bad_path') return { kind: 'forbidden' }
  }
  const issue = workspaceIssue(error)
  return issue ? { kind: 'workspace', issue } : { kind: 'failed' }
}

/** Why a Wake didn't start the sandbox. */
export type WakeProblem = 'starting' | 'stopping' | 'busy' | 'disabled' | 'gone' | 'failed'

export function wakeProblem(error: unknown): WakeProblem {
  if (!(error instanceof ApiError)) return 'failed'
  if (error.code === 'session_busy') {
    const state = runtimeStateOf(error)
    return state === 'starting' ? 'starting' : state === 'stopping' ? 'stopping' : 'busy'
  }
  if (error.code === 'harness_sessions_disabled') return 'disabled'
  if (error.code === 'session_not_found') return 'gone'
  return 'failed'
}
