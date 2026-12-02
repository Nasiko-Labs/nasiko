/**
 * The repository a new coding session clones into `/workspace`, checked as the server checks it before anything is
 * opened (pure): nasiko-cloud-rs eadcdae1c `oss/server/src/sessions/routes.rs` `valid_repo`. The host allowed-list
 * (`GIT_CLONE_ALLOWED_HOSTS`) is the server's own setting, so only the server checks it; its `invalid_repo` refusal
 * shows under the field in its own words (`openSessionFailure`, `field: 'repo'`).
 */

/** routes.rs `MAX_REPO_LEN`. */
export const MAX_REPO_LEN = 2048

export type RepoProblem =
  | { kind: 'tooLong' }
  /** Not a URL. */
  | { kind: 'notUrl' }
  /** `git@host:org/repo.git`, which the server reads as no URL: `fix` is the same repository as an ssh URL. */
  | { kind: 'scpLike'; fix: string }
  /** A scheme other than https or ssh. */
  | { kind: 'scheme' }
  /** A password, or any user name outside ssh (a token in the user part of an https URL is a credential too). */
  | { kind: 'credentials' }

/** `user@host:path`, the scp-like form git accepts and a URL parser doesn't. */
const SCP_LIKE = /^([^@\s/:]+)@([^@\s/:]+):(?!\/\/)\/?(\S+)$/

/**
 * What's wrong with `value` as the repository, in the server's order, or null when it is usable or blank (a blank
 * repository means none: the session starts in an empty workspace).
 */
export function repoProblem(value: string): RepoProblem | null {
  const repo = value.trim()
  if (!repo) return null
  if (repo.length > MAX_REPO_LEN) return { kind: 'tooLong' }
  let url: URL
  try {
    url = new URL(repo)
  } catch {
    const scp = SCP_LIKE.exec(repo)
    if (scp) return { kind: 'scpLike', fix: `ssh://${scp[1]}@${scp[2]}/${scp[3]}` }
    return { kind: 'notUrl' }
  }
  const scheme = url.protocol.replace(/:$/, '')
  if (scheme !== 'https' && scheme !== 'ssh') return { kind: 'scheme' }
  if (url.password || (url.username && scheme !== 'ssh')) return { kind: 'credentials' }
  return null
}
