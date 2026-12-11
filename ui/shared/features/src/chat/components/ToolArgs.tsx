/**
 * What a harness session's tool call will do, drawn from the server's `args` view (tagged by `view`):
 * a file change, a command, the paths it touches, a web request, an MCP tool's form, or the raw
 * input when nothing reads better. The server has already masked secrets and cut what is long; the
 * caps here only keep a draw from growing without bound if it did not.
 */
import { Badge } from '@nasiko/ui/primitives/badge'
import { cn } from '@nasiko/ui/lib/utils'
import type { ArgsView } from '../codingEvents'
import { copy } from '../copy'
import { keyed } from '../keyed'
import { FileDiffView } from './FileDiffView'

/** Files of one change drawn before "N more files not shown". */
const FILES_SHOWN = 10
/** Characters of one value, or of a raw input, drawn. */
const VALUE_CHARS = 300
const RAW_CHARS = 4000

const PRE =
  'max-h-48 overflow-auto rounded-md border bg-muted/40 p-2 font-mono text-xs whitespace-pre-wrap'

/** A command as a terminal shows it: a muted `$` prompt before it (drawn by CSS, so copying takes the command alone). */
export const PROMPT = "before:text-muted-foreground before:content-['$_'] before:select-none"

function cut(text: string, max: number): string {
  return text.length > max ? `${text.slice(0, max)}…` : text
}

/** A form value or raw input as text: a string as it is, anything else as JSON. */
function valueText(value: unknown, max: number): string {
  if (typeof value === 'string') return cut(value, max)
  try {
    return cut(JSON.stringify(value, null, 2) ?? String(value), max)
  } catch {
    return String(value)
  }
}

export function ToolArgs({ args }: { args: ArgsView }) {
  switch (args.view) {
    case 'diff': {
      const files = args.files.slice(0, FILES_SHOWN)
      const hidden = args.files.length - files.length
      return (
        <div className="space-y-2" data-testid="args-diff">
          {keyed(files, 'f').map((file) => (
            <FileDiffView key={file.key} file={file} />
          ))}
          {hidden > 0 ? (
            <p className="text-xs text-muted-foreground">{copy.coding.moreFiles(hidden)}</p>
          ) : null}
        </div>
      )
    }
    case 'command': {
      const env = args.env_changes ?? []
      return (
        <div className="space-y-1" data-testid="args-command">
          <pre className={cn(PRE, PROMPT)}>{args.cmd}</pre>
          {args.cwd ? (
            <p className="text-xs text-muted-foreground">{copy.coding.runsIn(args.cwd)}</p>
          ) : null}
          {env.length ? (
            <p className="text-xs break-all text-muted-foreground">
              {copy.coding.setsEnv} {env.map((e) => e.key).join(', ')}
            </p>
          ) : null}
        </div>
      )
    }
    case 'paths': {
      return (
        <div className="space-y-1 text-xs" data-testid="args-paths">
          <p className="text-muted-foreground">
            {copy.coding.paths[args.op] ?? args.op}{' '}
            {copy.coding.pathCount(args.paths.length, args.count)}
            {args.query ? ` ${copy.coding.searchFor(args.query)}` : ''}
            {args.matches != null ? ` · ${copy.coding.matches(args.matches)}` : ''}
          </p>
          <ul className="space-y-0.5 font-mono">
            {keyed(args.paths, 'p').map((p) => (
              <li key={p.key} className="break-all">
                {p.path}
                {p.line != null ? `:${p.line}` : ''}
              </li>
            ))}
          </ul>
        </div>
      )
    }
    case 'fetch':
      return (
        <div className="space-y-1 text-xs" data-testid="args-fetch">
          <div className="flex flex-wrap items-center gap-2">
            <Badge variant="muted">{args.method}</Badge>
            <span className="font-mono break-all">{args.url}</span>
            {args.domain ? (
              <span className="text-muted-foreground">{copy.coding.fetchTo(args.domain)}</span>
            ) : null}
          </div>
          {args.body_preview ? (
            <pre className={PRE}>{cut(args.body_preview, RAW_CHARS)}</pre>
          ) : null}
        </div>
      )
    case 'form':
      return (
        <div className="space-y-1" data-testid="args-form">
          <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-xs">
            {keyed(args.fields, 'k').map((field) => {
              const given = field.value !== undefined && field.value !== null
              return (
                <div key={field.key} className="contents">
                  <dt className="text-muted-foreground">{field.label}</dt>
                  <dd className="font-mono break-all whitespace-pre-wrap">
                    {given ? (
                      valueText(field.value, VALUE_CHARS)
                    ) : (
                      <span className="text-muted-foreground">
                        {field.default !== undefined
                          ? copy.coding.defaultValue(valueText(field.default, VALUE_CHARS))
                          : copy.coding.notGiven}
                      </span>
                    )}
                  </dd>
                </div>
              )
            })}
          </dl>
          {args.truncated ? (
            <p className="text-xs text-muted-foreground">{copy.coding.formCut}</p>
          ) : null}
        </div>
      )
    case 'raw':
      return (
        <div className="space-y-1" data-testid="args-raw">
          {args.binary ? (
            <p className="font-mono text-xs">
              {copy.coding.binary(`${args.binary.size_bytes} bytes`, args.binary.mime)}
            </p>
          ) : (
            <pre className={PRE}>{valueText(args.input, RAW_CHARS)}</pre>
          )}
          {args.note || args.truncated ? (
            <p className="text-xs text-muted-foreground">
              {args.note ?? ''} {args.truncated ? copy.coding.rawCut : ''}
            </p>
          ) : null}
        </div>
      )
  }
}
