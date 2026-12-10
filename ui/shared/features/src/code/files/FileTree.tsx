/**
 * The workspace's tree (react-arborist: virtualized rows, the WAI-ARIA tree pattern's keys, type-ahead): ↑/↓ move,
 * →/← open and close a folder or step in and out, Enter or Space opens a file or toggles a folder, Home/End jump.
 * A folder's entries are read when it is opened (`FilesTab` turns the open folders into reads). Links that lead out of
 * the workspace and other non-files are listed, muted, and never opened. Files a turn changed carry a letter (A, M).
 */
import {
  ChevronRight,
  File,
  FileCode,
  FileJson,
  FileText,
  Folder,
  FolderOpen,
  Image,
  Link2,
  Link2Off,
  Loader2,
} from 'lucide-react'
import { createContext, use, useEffect, useRef, useState, type RefObject } from 'react'
import {
  Tree,
  type NodeApi,
  type NodeRendererProps,
  type RowRendererProps,
  type TreeApi,
} from 'react-arborist'
import { useMediaQuery } from '@nasiko/ui/lib/useMediaQuery'
import { cn } from '@nasiko/ui/lib/utils'
import type { FileDiff } from '@nasiko/features/chat/coding/changes'
import { copy } from './copy'
import type { TreeItem } from './logic'
import { tuning } from './tuning'

/** Each changed path's operation, for its row's letter. */
const MarksContext = createContext<ReadonlyMap<string, FileDiff['op']>>(new Map())

const CODE =
  /\.(c|cc|cpp|cs|css|go|h|hpp|html|java|js|jsx|kt|lua|mjs|cjs|php|py|rb|rs|scss|sh|sql|swift|ts|tsx|vue|ya?ml|toml)$/i
const TEXT = /\.(md|mdx|txt|rst|csv|log|ini|cfg|conf|env)$/i
const IMAGE = /\.(png|jpe?g|gif|webp|svg|ico|bmp|avif)$/i

/** A row's icon: a folder (open or closed), a link, or a file by its kind of content. */
function EntryIcon({ item, open }: { item: TreeItem; open: boolean }) {
  const className = 'size-4 shrink-0 text-muted-foreground'
  if (item.kind === 'dir')
    return open ? (
      <FolderOpen aria-hidden className={className} />
    ) : (
      <Folder aria-hidden className={className} />
    )
  if (item.kind === 'link') return <Link2 aria-hidden className={className} />
  if (item.kind === 'outside') return <Link2Off aria-hidden className={className} />
  if (/\.json$/i.test(item.name)) return <FileJson aria-hidden className={className} />
  if (CODE.test(item.name)) return <FileCode aria-hidden className={className} />
  if (TEXT.test(item.name)) return <FileText aria-hidden className={className} />
  if (IMAGE.test(item.name)) return <Image aria-hidden className={className} />
  return <File aria-hidden className={className} />
}

const MARK = {
  add: { letter: 'A', label: 'Added by the agent', tone: 'text-success' },
  modify: { letter: 'M', label: 'Changed by the agent', tone: 'text-warning' },
  move: { letter: 'R', label: 'Moved by the agent', tone: 'text-info' },
  delete: { letter: 'D', label: 'Deleted by the agent', tone: 'text-destructive' },
} as const

function Node({ node, style }: NodeRendererProps<TreeItem>) {
  const item = node.data
  const marks = use(MarksContext)
  if (item.kind === 'note')
    return (
      <div
        style={style}
        className={cn(
          'flex h-full items-center gap-1.5 pr-2 pl-5 text-xs text-muted-foreground',
          item.note === 'failed' && 'text-destructive',
        )}
      >
        {item.note === 'loading' ? (
          <Loader2 aria-hidden className="size-3.5 animate-spin motion-reduce:animate-none" />
        ) : null}
        <span className="truncate">{item.name}</span>
      </div>
    )
  const mark = item.kind === 'dir' ? undefined : marks.get(item.path)
  const quiet = item.kind === 'outside' || item.kind === 'other'
  return (
    <div
      style={style}
      title={
        item.kind === 'outside'
          ? copy.entry.outside
          : item.kind === 'other'
            ? copy.entry.other
            : undefined
      }
      className={cn(
        'flex h-full min-w-0 items-center gap-1.5 pr-2 text-sm',
        quiet && 'text-muted-foreground',
      )}
    >
      {item.kind === 'dir' ? (
        <ChevronRight
          aria-hidden
          className={cn(
            'size-3.5 shrink-0 text-muted-foreground transition-transform motion-reduce:transition-none',
            node.isOpen && 'rotate-90',
          )}
        />
      ) : (
        <span aria-hidden className="w-3.5 shrink-0" />
      )}
      <EntryIcon item={item} open={node.isOpen} />
      <span className="truncate">{item.name}</span>
      {quiet ? (
        <span className="sr-only">
          , {item.kind === 'outside' ? copy.entry.outside : copy.entry.other}
        </span>
      ) : null}
      {mark ? (
        <span
          title={MARK[mark].label}
          className={cn('ml-auto shrink-0 font-mono text-2xs font-semibold', MARK[mark].tone)}
        >
          <span aria-hidden>{MARK[mark].letter}</span>
          <span className="sr-only">, {MARK[mark].label}</span>
        </span>
      ) : null}
    </div>
  )
}

/** The row: react-arborist's own, minus `aria-expanded` on files (only a folder expands), with the app's states. */
function Row({ node, attrs, innerRef, children }: RowRendererProps<TreeItem>) {
  return (
    // eslint-disable-next-line jsx-a11y/click-events-have-key-events, jsx-a11y/no-static-element-interactions -- a treeitem (its role comes in `attrs`); the tree's container handles the keys
    <div
      {...attrs}
      aria-expanded={node.isInternal ? node.isOpen : undefined}
      ref={innerRef}
      onFocus={(e) => e.stopPropagation()}
      onClick={node.handleClick}
      className={cn(
        'cursor-default rounded-md outline-none select-none focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring',
        node.isSelected ? 'bg-accent text-accent-foreground' : 'hover:bg-muted',
      )}
    >
      {children}
    </div>
  )
}

/** The element's height as laid out, or 0 before (and where nothing is laid out). */
function useHeight(ref: RefObject<HTMLElement | null>): number {
  const [height, setHeight] = useState(0)
  useEffect(() => {
    const el = ref.current
    if (!el) return
    const observer = new ResizeObserver(([entry]) => {
      if (entry) setHeight(Math.floor(entry.contentRect.height))
    })
    observer.observe(el)
    return () => observer.disconnect()
  }, [ref])
  return height
}

export function FileTree({
  items,
  expanded,
  selected,
  changes,
  treeRef,
  onToggle,
  onOpen,
  onRetry,
}: {
  items: TreeItem[]
  /** The folders open when the tree mounts (it keeps its own after that, and reports each change). */
  expanded: readonly string[]
  /** The open file. */
  selected: string | null
  changes: ReadonlyMap<string, FileDiff['op']>
  treeRef: RefObject<TreeApi<TreeItem> | null>
  onToggle(path: string, open: boolean): void
  onOpen(item: TreeItem): void
  /** A folder's read failed: read it again. */
  onRetry(dir: string): void
}) {
  const box = useRef<HTMLDivElement>(null)
  const height = useHeight(box)
  const coarse = useMediaQuery('(pointer: coarse)', false)
  const [initialOpen] = useState(() => Object.fromEntries(expanded.map((p) => [p, true])))
  const activate = (node: NodeApi<TreeItem>) => {
    const item = node.data
    if (item.kind === 'dir') node.toggle()
    else if (item.kind === 'note') {
      if (item.note === 'failed') onRetry(item.path)
    } else if (item.kind === 'file' || item.kind === 'link') onOpen(item)
  }
  return (
    <MarksContext value={changes}>
      {/* eslint-disable-next-line jsx-a11y/no-static-element-interactions -- Enter bubbling up from a treeitem row; the tree itself is the interactive element */}
      <div
        ref={box}
        className="min-h-0 flex-1 px-1"
        onKeyDown={(e) => {
          // react-arborist keeps Enter for renaming, which the panel doesn't offer: Enter opens, as a click does.
          if (e.key !== 'Enter' || e.defaultPrevented) return
          const node = treeRef.current?.focusedNode
          if (!node) return
          e.preventDefault()
          activate(node)
        }}
      >
        <Tree<TreeItem>
          ref={treeRef as RefObject<TreeApi<TreeItem> | undefined>}
          data={items}
          idAccessor="id"
          childrenAccessor={(d) => (d.kind === 'dir' ? d.children : null)}
          openByDefault={false}
          initialOpenState={initialOpen}
          width="100%"
          height={height || tuning.TREE_FALLBACK_PX}
          rowHeight={coarse ? tuning.ROW_COARSE_PX : tuning.ROW_PX}
          indent={tuning.INDENT_PX}
          overscanCount={8}
          disableEdit
          disableDrag
          disableDrop
          disableMultiSelection
          disableSelect={(d) => d.kind === 'note'}
          selection={selected ?? undefined}
          onActivate={activate}
          onToggle={(id) => onToggle(id, treeRef.current?.isOpen(id) ?? false)}
          renderRow={Row}
          aria-label={copy.workspace.tree}
          className="outline-none"
        >
          {Node}
        </Tree>
      </div>
    </MarksContext>
  )
}
