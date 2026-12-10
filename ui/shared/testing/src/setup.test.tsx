/**
 * The shared setup's teardown. Sonner keeps every undismissed toast in a module-level store and replays it to the next
 * `Toaster` that mounts, so a toast one test leaves on screen would show in the next test of the file, its action
 * still bound to the previous test's router (the MCP upload toast's Open clicked that one and went nowhere).
 */
import { render, screen } from '@testing-library/react'
import { toast } from 'sonner'
import { expect, it } from 'vitest'
import { Toaster } from '@nasiko/ui/primitives/sonner'

it('leaves a toast on screen when it ends', async () => {
  render(<Toaster />)
  toast.success('left over from the last test')
  expect(await screen.findByText('left over from the last test')).toBeInTheDocument()
})

it('starts the next test with none', async () => {
  render(<Toaster />)
  toast.success('this test’s own toast')
  expect(await screen.findByText('this test’s own toast')).toBeInTheDocument()
  expect(screen.queryByText('left over from the last test')).not.toBeInTheDocument()
})
