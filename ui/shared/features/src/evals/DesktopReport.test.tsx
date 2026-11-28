import { render, screen, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { describe, expect, it, vi } from 'vitest'
import { DesktopReport } from './DesktopReport'

const first = {
  id: 'a00001',
  task: 'confirm',
  harness: 'scripted',
  model: 'control',
  trial: 1,
  outcome: 'time_limit',
  resolved: true,
  seconds: 1.5,
  screenshots: ['https://example.test/frame.png'],
  router_usd: 0,
  usage_status: 'recorded',
}
function upload(body: unknown) {
  const file = new File([JSON.stringify(body)], 'report.json', { type: 'application/json' })
  return userEvent.upload(screen.getByLabelText('Report JSON'), file)
}
describe('Desktop report import', () => {
  it('keeps grade, outcome and cost distinct and only loads explicitly selected screenshots', async () => {
    render(<DesktopReport />)
    await upload({
      version: 1,
      run_id: 'smoke',
      tasks: [{ id: 'confirm', prompt: 'Confirm the ticket.' }],
      attempts: [
        first,
        {
          ...first,
          id: 'a00002',
          trial: 2,
          outcome: 'grader_error',
          harness_outcome: 'time_limit',
          resolved: null,
          router_usd: null,
          usage_status: 'unavailable',
          screenshots: [],
        },
      ],
    })
    const table = await screen.findByRole('table', {
      name: 'Desktop attempts for the selected task',
    })
    expect(within(table).getByText('Passed')).toBeInTheDocument()
    expect(within(table).getByText('time limit')).toBeInTheDocument()
    const graderFailure = within(table).getByText('grader error').closest('tr')!
    expect(within(graderFailure).getByText('Harness stop reason: time limit')).toBeInTheDocument()
    expect(within(table).getByText('$0.00')).toBeInTheDocument()
    expect(within(table).getByText('unavailable')).toBeInTheDocument()
    expect(screen.queryByRole('img')).toBeNull()
    expect(screen.getByText(/Screenshot unavailable/)).toBeInTheDocument()
    await userEvent.click(
      within(table).getByRole('button', { name: 'Show scripted, control, trial 2' }),
    )
    expect(screen.getByText('No screenshots recorded.')).toBeInTheDocument()
  })
  it('reads the root report and pages through its local screenshots', async () => {
    const original = { createObjectURL: URL.createObjectURL, revokeObjectURL: URL.revokeObjectURL }
    const revoke = vi.fn()
    Object.assign(URL, {
      createObjectURL: vi.fn().mockReturnValueOnce('blob:first').mockReturnValueOnce('blob:second'),
      revokeObjectURL: revoke,
    })
    const { unmount } = render(<DesktopReport />)
    const folderFile = (path: string, content: string) => {
      const file = new File([content], path.split('/').pop()!)
      Object.defineProperty(file, 'webkitRelativePath', { value: path })
      return file
    }
    try {
      const input = screen.getByLabelText('Report folder')
      const body = JSON.stringify({
        version: 1,
        run_id: 'local',
        tasks: [{ id: 'confirm', prompt: 'Confirm the ticket.' }],
        attempts: [{ ...first, resolved: false, screenshots: ['frames/a.png', 'frames/b.png'] }],
      })
      const nested = folderFile('bundle/attempt/report.json', body)
      await userEvent.upload(input, nested)
      expect(await screen.findByRole('alert')).toHaveTextContent('containing report.json')
      await userEvent.upload(input, [
        nested,
        folderFile('bundle/report.json', body),
        folderFile('bundle/frames/a.png', 'first'),
        folderFile('bundle/frames/b.png', 'second'),
      ])
      expect(await screen.findByRole('img', { name: 'Screenshot 1 of 2' })).toHaveAttribute(
        'src',
        'blob:first',
      )
      expect(screen.getByText('Failed')).toBeInTheDocument()
      await userEvent.click(screen.getByRole('button', { name: 'Next' }))
      expect(screen.getByRole('img', { name: 'Screenshot 2 of 2' })).toHaveAttribute(
        'src',
        'blob:second',
      )
      expect(revoke).toHaveBeenCalledWith('blob:first')
      expect(screen.getByRole('button', { name: 'Next' })).toBeDisabled()
    } finally {
      unmount()
      Object.assign(URL, original)
    }
    expect(revoke).toHaveBeenCalledWith('blob:second')
  })
  it('rejects an unknown report version and recovers on a valid report', async () => {
    render(<DesktopReport />)
    await upload({ version: 2 })
    expect(await screen.findByRole('alert')).toHaveTextContent('version 1')
    await upload({ version: 1, run_id: 'empty', tasks: [], attempts: [] })
    expect(await screen.findByText('No attempts for this task.')).toBeInTheDocument()
    expect(screen.queryByRole('alert')).toBeNull()
  })
})
