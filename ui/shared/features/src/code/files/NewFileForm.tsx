/**
 * New file: a path (prefilled with the open file's folder), created empty with `PUT …/files/content` and `version: ""`,
 * which only creates (its folders too) and never writes over a file that is there. The panel then opens it.
 */
import { useState } from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import { Input } from '@nasiko/ui/primitives/input'
import { announce } from '@nasiko/features/chat/announce'
import { FormField } from '../components/FormField'
import { useSaveFile } from './api'
import { copy } from './copy'
import { saveProblem } from './errors'
import { newFilePath } from './logic'

type Problem = { text: string; open?: string }

export function NewFileForm({
  sessionId,
  folder,
  onCreated,
  onOpen,
  onCancel,
}: {
  sessionId: string
  /** Where the path starts: the open file's folder, else the workspace. */
  folder: string
  /** The file exists now (empty): refresh the tree and open it. */
  onCreated(path: string): void
  /** Open a file that was already there. */
  onOpen(path: string): void
  onCancel(): void
}) {
  const [value, setValue] = useState(folder ? `${folder}/` : '')
  const [problem, setProblem] = useState<Problem | null>(null)
  const save = useSaveFile(sessionId)
  const existing = problem?.open
  const submit = () => {
    const parsed = newFilePath(value)
    if ('problem' in parsed) {
      setProblem({ text: copy.newFile.problem[parsed.problem] })
      return
    }
    const { path } = parsed
    setProblem(null)
    save.mutate(
      { path, content: '', version: '' },
      {
        onSuccess: () => {
          announce(copy.newFile.created(path))
          onCreated(path)
        },
        onError: (error) => {
          const p = saveProblem(error)
          const next: Problem =
            p.kind === 'conflict'
              ? p.currentVersion === null
                ? { text: copy.newFile.folder }
                : { text: copy.newFile.exists, open: path }
              : p.kind === 'forbidden'
                ? { text: copy.newFile.problem.home }
                : { text: copy.newFile.failed }
          setProblem(next)
          announce(next.text)
        },
      },
    )
  }
  return (
    <form
      noValidate
      className="flex flex-col gap-2 border-b border-border p-3"
      onSubmit={(e) => {
        e.preventDefault()
        submit()
      }}
    >
      <FormField
        id="files-new-path"
        label={copy.newFile.label}
        help={copy.newFile.hint}
        error={
          problem ? (
            <>
              {problem.text}{' '}
              {existing ? (
                <Button
                  type="button"
                  variant="link"
                  size="sm"
                  className="h-auto p-0 text-xs"
                  onClick={() => onOpen(existing)}
                >
                  {copy.newFile.open}
                </Button>
              ) : null}
            </>
          ) : null
        }
        errorTestId="files-new-problem"
      >
        {(aria) => (
          <Input
            id="files-new-path"
            // The form opens on a click of New file: its one field is where the person types next.
            // eslint-disable-next-line jsx-a11y/no-autofocus -- opened by the person's own click on New file
            autoFocus
            autoComplete="off"
            spellCheck={false}
            className="font-mono text-code"
            placeholder={copy.newFile.placeholder}
            value={value}
            onKeyDown={(e) => {
              if (e.key === 'Escape') {
                e.stopPropagation()
                onCancel()
              }
            }}
            onChange={(e) => {
              setValue(e.target.value)
              if (problem) setProblem(null)
            }}
            {...aria}
          />
        )}
      </FormField>
      <div className="flex justify-end gap-2">
        <Button type="button" size="sm" variant="ghost" onClick={onCancel}>
          {copy.newFile.cancel}
        </Button>
        <Button type="submit" size="sm" disabled={save.isPending}>
          {save.isPending ? copy.newFile.creating : copy.newFile.create}
        </Button>
      </div>
    </form>
  )
}
