import { clsx, type ClassValue } from 'clsx'
import { extendTailwindMerge } from 'tailwind-merge'

/** tailwind-merge only knows Tailwind's default scales: without our `@theme` names (index.css), `max-w-sheet` lost to
 *  the sheet primitive's `sm:max-w-sm`, and `text-code` / `text-lead` read as colours and dropped beside one. The
 *  design system's (nasiko-ds.css) are named here too: its type sizes, families, radii, shadows, tracking and easing,
 *  so an `Nds*` primitive's `rounded-nds-8` replaces a wrapped primitive's `rounded-md`, and `text-nds-body-secondary`
 *  (a size) never drops `text-nds-primary` (a colour). */
const NDS_TEXT = [
  'title-primary',
  'title-secondary',
  'button-primary',
  'button-secondary',
  'button-small',
]
  .concat(['body-primary', 'body-secondary', 'body-tertiary', 'caption', 'code'])
  .map((n) => `nds-${n}`)
const twMerge = extendTailwindMerge({
  extend: {
    theme: {
      container: ['page', 'sheet', 'sheet-sm', 'sheet-lg', 'nds-modal'],
      text: ['code', 'lead', ...NDS_TEXT],
      font: ['nds-display', 'nds-body', 'nds-mono'],
      radius: ['nds-4', 'nds-6', 'nds-8', 'nds-10', 'nds-12', 'nds-16', 'nds-40'],
      shadow: ['nds-card', 'nds-menu'],
      tracking: ['nds-title-primary', 'nds-title-secondary', 'nds-caption'],
      ease: ['nds-standard'],
    },
  },
})

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs))
}

/**
 * A v4 UUID. `crypto.randomUUID` exists only in secure contexts (HTTPS or localhost), and OSS nasiko-server
 * also serves plain HTTP (TODOS "chat ids over plain HTTP"); `getRandomValues` works everywhere.
 */
export function uuid(): string {
  if (typeof crypto.randomUUID === 'function') return crypto.randomUUID()
  const b = crypto.getRandomValues(new Uint8Array(16))
  b[6] = (b[6] & 0x0f) | 0x40
  b[8] = (b[8] & 0x3f) | 0x80
  const h = [...b].map((x) => x.toString(16).padStart(2, '0')).join('')
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`
}
