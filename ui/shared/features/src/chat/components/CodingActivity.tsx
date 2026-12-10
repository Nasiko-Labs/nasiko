/**
 * What a harness turn did, laid out for the mode it ran in (TECH-2026-019 §9), from the stream's own events:
 *
 * - `plan`: the checklist first, then the calls, the ones that only read or search as one quiet line each;
 * - `ask`: every call as a row (its approval is the card above the composer), then the changed files;
 * - `auto_edit`: the changed files first, open, with a diff each, then the calls;
 * - `auto`: the calls folded into one timeline, and once the turn is over a summary of the files changed and the
 *   commands run, with the diffs behind it;
 * - no mode known (a path that sends none): the calls, then the changed files.
 *
 * In every mode: the mode line and any notices (a switch the agent made, a call refused), the plan when there is
 * one, and what the agent thought, folded.
 */
import { changedFiles, codingTools, type CodingState } from '../codingEvents'
import { summarize } from '../codingSummary'
import { ChangedFiles } from './ChangedFiles'
import { ModeNotes } from './ModeNotes'
import { PlanChecklist } from './PlanChecklist'
import { Thoughts } from './Thoughts'
import { ToolCallList } from './ToolCallList'
import { TurnSummary } from './TurnSummary'

export function CodingActivity({
  coding,
  turnOver,
}: {
  coding: CodingState
  /** The turn has ended: only then is there a summary to give. */
  turnOver: boolean
}) {
  const mode = coding.mode?.canonical ?? null
  const files = changedFiles(coding)
  const tools = codingTools(coding)
  const changes = <ChangedFiles files={files} defaultOpen={mode !== 'auto'} />
  return (
    <div className="space-y-3" data-testid="coding-activity" data-mode={mode ?? undefined}>
      <ModeNotes coding={coding} />
      {coding.plan?.length ? <PlanChecklist entries={coding.plan} /> : null}
      <Thoughts text={coding.thoughts} />
      {mode === 'auto_edit' ? changes : null}
      <ToolCallList tools={tools} mode={mode} />
      {mode === 'auto' && turnOver ? <TurnSummary summary={summarize(coding)} /> : null}
      {mode === 'auto_edit' ? null : changes}
    </div>
  )
}
