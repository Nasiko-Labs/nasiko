/**
 * The Files panel's wire types, from nasiko-cloud-rs `oss/server/src/sessions/routes/workspace.rs` (`list_files`,
 * `read_file`, `save_file`, `download_file`) and `routes.rs` `wake_session` (oss/docs/HARNESS_SESSIONS.md, the
 * sessions table and "The control API"): `{data}` envelopes, `{error, code, …}` refusals (`FilesError`: `409
 * sandbox_not_running` adds `runtime_state`, `409 file_changed` adds `current_version`). Loose objects: a server may add
 * fields, never remove or reshape them.
 */
import { z } from 'zod'

/** One entry of a directory. `target_inside`: a symlink a read follows (false: it leads out of the workspace). */
const fileEntrySchema = z.looseObject({
  name: z.string(),
  /** `file`, `dir`, `symlink` or `other` (a socket, a device); a string, so a newer kind reads as `other`. */
  kind: z.string(),
  size: z.number().nullish(),
  /** Milliseconds since the epoch. */
  modified: z.number().nullish(),
  target_inside: z.boolean().nullish(),
})
export type FileEntry = z.infer<typeof fileEntrySchema>

/** `GET /api/sessions/{id}/files?path=`: directories first, at most 2000 (`truncated` past that). */
export const listingSchema = z.looseObject({
  /** As the server normalized it; `""` is the workspace, whose listing leaves out the harness's `home`. */
  path: z.string(),
  entries: z.array(fileEntrySchema),
  truncated: z.boolean(),
})
export type Listing = z.infer<typeof listingSchema>

/**
 * `GET /api/sessions/{id}/files/content?path=`: the text and its version (the SHA-256 of its bytes, what a save is made
 * against), or no text: not UTF-8 (`binary`) or over 1 MiB (`too_large`).
 */
export const fileContentSchema = z.discriminatedUnion('kind', [
  z.looseObject({ kind: z.literal('text'), content: z.string(), version: z.string() }),
  z.looseObject({ kind: z.literal('binary'), size: z.number() }),
  z.looseObject({ kind: z.literal('too_large'), size: z.number() }),
])
export type FileContent = z.infer<typeof fileContentSchema>

/** `PUT /api/sessions/{id}/files/content`: the file's new version. */
export const savedSchema = z.looseObject({ version: z.string() })

/** `PUT …/files/content` body. `version: ""` only creates a new file (with its directories). */
export interface SaveFile {
  path: string
  content: string
  version: string
}
