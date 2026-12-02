/**
 * The design system's focus ring: 2 px, drawn outside the shape so nothing moves (an outline, not a border), in the
 * focus colour (`--nds-focus`, nasiko-ds.css). `outline-solid` because `outline-none` also clears the style the
 * width utility reads (Tailwind 4).
 */
export const NDS_FOCUS =
  'outline-none focus-visible:outline-2 focus-visible:outline-offset-0 focus-visible:outline-solid focus-visible:outline-nds-focus'

/** The same ring on a container whose control inside has keyboard focus (a choice whose radio is visually hidden). */
export const NDS_FOCUS_WITHIN =
  'has-focus-visible:outline-2 has-focus-visible:outline-offset-0 has-focus-visible:outline-solid has-focus-visible:outline-nds-focus'
