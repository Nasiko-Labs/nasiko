/**
 * A hunk's lines laid out side by side (the split view of a diff): context on both sides, and each run of removed
 * lines paired with the run of added lines that follows it, row by row; whichever run is longer leaves the other
 * side empty. Pure.
 */
export interface DiffLine {
  t: 'ctx' | 'add' | 'del'
  s: string
}

export interface SplitRow {
  left?: DiffLine
  right?: DiffLine
}

export function splitRows(lines: readonly DiffLine[]): SplitRow[] {
  const rows: SplitRow[] = []
  let removed: DiffLine[] = []
  let added: DiffLine[] = []
  const flush = () => {
    const n = Math.max(removed.length, added.length)
    for (let i = 0; i < n; i++) rows.push({ left: removed[i], right: added[i] })
    removed = []
    added = []
  }
  for (const line of lines) {
    if (line.t === 'ctx') {
      flush()
      rows.push({ left: line, right: line })
    } else if (line.t === 'del') {
      // An added line before a removed one starts a new change.
      if (added.length) flush()
      removed.push(line)
    } else added.push(line)
  }
  flush()
  return rows
}
