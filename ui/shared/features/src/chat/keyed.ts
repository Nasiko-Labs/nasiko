/**
 * `items` each carrying a `key` made from a running count, for a list that is only ever shown, never
 * reordered or edited (a diff's lines, a plan's entries): the stable key a list needs without an
 * index in `key=` (`react/no-array-index-key`).
 */
export function keyed<T extends object>(
  items: readonly T[],
  prefix: string,
): (T & { key: string })[] {
  const out: (T & { key: string })[] = []
  let n = 0
  for (const item of items) out.push({ ...item, key: `${prefix}${n++}` })
  return out
}
