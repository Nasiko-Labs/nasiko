/** The Files panel's numbers. */
export const tuning = {
  /** A directory's entries stay fresh this long; a turn's end, Refresh and a change the agent made read them again. */
  LISTING_STALE_MS: 30_000,
  /** How long a click marks the read it causes as the person's (`asked.ts`). */
  ASKED_MS: 5_000,
  /** While the person types, the server hears of it at most this often (its own throttle on stamping use). */
  TYPING_NOTE_MS: 60_000,
  /** How often the session is read while its sandbox starts or stops (after Wake, or a `starting` refusal). */
  WAKE_POLL_MS: 1_500,
  /** The panel's width, px: its default, the narrowest it shrinks to, and the most of the workspace it may take. */
  PANEL_DEFAULT_PX: 480,
  PANEL_MIN_PX: 320,
  PANEL_MAX_SHARE: 0.6,
  /** A keyboard step on the resize handle, px (Shift: ×4). */
  RESIZE_STEP_PX: 16,
  /** From this viewport width the panel sits beside the conversation; below it, it is a sheet. */
  INLINE_FROM_PX: 1280,
  /** The tree's rows, px (32 px, DESIGN.md "Touch targets"; coarse pointers get 44). */
  ROW_PX: 28,
  ROW_COARSE_PX: 44,
  /** The tree's indent per level, px. */
  INDENT_PX: 14,
  /** The tree's height where nothing can be measured (jsdom, a hidden panel): rows still render. */
  TREE_FALLBACK_PX: 480,
  /** A path a request may name, in bytes (the server's `MAX_PATH_BYTES`, Linux's PATH_MAX). */
  MAX_PATH_BYTES: 4096,
  /** The largest file a save writes (the server's `MAX_SAVE_BYTES`, 8 MiB): bigger is refused before sending. */
  MAX_SAVE_BYTES: 8 * 1024 * 1024,
} as const
