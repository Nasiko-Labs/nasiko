/**
 * The design system's primitives (`Nds*`): each renders on the app's accessible primitive with the right role, name
 * and state, carries its variant's utilities, and keeps keyboard behaviour (menus, dialogs, choices).
 */
import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { CodeXml } from 'lucide-react'
import { useState } from 'react'
import { describe, expect, it, vi } from 'vitest'
import { NdsBanner } from './banner'
import { NdsButton, asNdsButton, ndsButtonVariants } from './button'
import { NdsCard, NdsCardTitle } from './card'
import { NdsChip } from './chip'
import { NdsChoice, NdsChoiceGroup } from './choice'
import {
  NdsAlertDialog,
  NdsAlertDialogCancel,
  NdsAlertDialogContent,
  NdsAlertDialogDescription,
  NdsAlertDialogTitle,
  NdsDialog,
  NdsDialogContent,
  NdsDialogFooter,
  NdsDialogHeader,
  NdsDialogTitle,
} from './dialog'
import { NdsInput, NdsTextarea } from './field'
import { NdsListItem } from './list-item'
import { NdsMenu, NdsMenuContent, NdsMenuItem, NdsMenuTrigger } from './menu'
import { NDS_LINK, NdsCaption, NdsTitle } from './typography'

describe('NdsButton', () => {
  it('is a button in the variant and size asked for, primary md by default', () => {
    render(
      <>
        <NdsButton>Start</NdsButton>
        <NdsButton variant="secondary" size="sm">
          Pick
        </NdsButton>
        <NdsButton variant="destructive" size="lg">
          Delete
        </NdsButton>
      </>,
    )
    const start = screen.getByRole('button', { name: 'Start' })
    expect(start).toHaveAttribute('data-variant', 'primary')
    expect(start).toHaveAttribute('data-size', 'md')
    expect(start.className).toMatch(/\bbg-nds-action\b/)
    expect(start.className).toMatch(/\brounded-nds-8\b/)
    expect(screen.getByRole('button', { name: 'Pick' }).className).toMatch(
      /\bbg-nds-secondary-brand\b.*\btext-nds-button-small\b|\btext-nds-button-small\b.*\bbg-nds-secondary-brand\b/,
    )
    expect(screen.getByRole('button', { name: 'Delete' }).className).toMatch(/\brounded-nds-10\b/)
  })

  it('clicks, and a disabled one neither clicks nor takes the hover colors', async () => {
    const onClick = vi.fn()
    render(
      <>
        <NdsButton onClick={onClick}>Go</NdsButton>
        <NdsButton disabled onClick={onClick}>
          Held
        </NdsButton>
      </>,
    )
    await userEvent.click(screen.getByRole('button', { name: 'Go' }))
    await userEvent.click(screen.getByRole('button', { name: 'Held' }))
    expect(onClick).toHaveBeenCalledTimes(1)
    expect(screen.getByRole('button', { name: 'Held' })).toBeDisabled()
    expect(screen.getByRole('button', { name: 'Held' }).className).toMatch(
      /data-disabled:bg-nds-disabled/,
    )
  })

  it('draws the focus ring outside, in the focus color', () => {
    expect(ndsButtonVariants()).toMatch(/focus-visible:outline-nds-focus/)
    expect(ndsButtonVariants()).toMatch(/focus-visible:outline-offset-0/)
  })

  it('styles a link as a button without making it one', () => {
    render(
      <a href="/code" {...asNdsButton({ variant: 'tertiary', size: 'sm' })}>
        Code
      </a>,
    )
    const link = screen.getByRole('link', { name: 'Code' })
    expect(link).toHaveAttribute('data-variant', 'tertiary')
    expect(link.className).toMatch(/\bborder-nds-primary\b/)
    expect(screen.queryByRole('button')).toBeNull()
  })
})

describe('NdsChip', () => {
  it.each([
    ['neutral', 'bg-nds-chip'],
    ['brand', 'bg-nds-secondary-brand'],
    ['success', 'bg-nds-success'],
    ['warning', 'bg-nds-warning'],
    ['error', 'bg-nds-error'],
    ['information', 'bg-nds-information'],
  ] as const)('%s fills with %s and keeps its word', (variant, fill) => {
    render(
      <NdsChip variant={variant} size="sm">
        Running
      </NdsChip>,
    )
    const chip = screen.getByText('Running')
    expect(chip.className).toMatch(new RegExp(`\\b${fill}\\b`))
    expect(chip.className).toMatch(/\btext-nds-body-tertiary\b/)
  })
})

describe('NdsCard', () => {
  it('is a named section when asked, and only an interactive one lifts on hover', () => {
    render(
      <>
        <NdsCard render={<section aria-label="Sessions" />}>
          <NdsCardTitle>Your sessions</NdsCardTitle>
        </NdsCard>
        <NdsCard interactive data-testid="lift">
          x
        </NdsCard>
      </>,
    )
    const section = screen.getByRole('region', { name: 'Sessions' })
    expect(section.className).toMatch(/\brounded-nds-12\b/)
    expect(section.className).not.toMatch(/hover:shadow-nds-card/)
    expect(within(section).getByRole('heading', { level: 3, name: 'Your sessions' })).toBeVisible()
    expect(screen.getByTestId('lift').className).toMatch(/hover:shadow-nds-card/)
  })
})

describe('NdsInput and NdsTextarea', () => {
  it('label the control with a real label, and describe it with the help', () => {
    render(<NdsInput label="Repository" help="Cloned anonymously." placeholder="https://" />)
    const input = screen.getByRole('textbox', { name: 'Repository' })
    expect(input).toHaveAccessibleDescription('Cloned anonymously.')
    expect(input).not.toHaveAttribute('aria-invalid')
    expect(screen.getByText('Repository').closest('label')).toHaveAttribute('for', input.id)
  })

  it('an error marks it invalid and comes first in its description', () => {
    render(
      <NdsInput
        label="Repository"
        help="Cloned anonymously."
        error="Use an https:// URL."
        errorProps={{ 'data-testid': 'problem' }}
      />,
    )
    const input = screen.getByRole('textbox', { name: 'Repository' })
    expect(input).toHaveAttribute('aria-invalid', 'true')
    expect(input).toHaveAccessibleDescription('Use an https:// URL. Cloned anonymously.')
    expect(screen.getByTestId('problem')).toHaveTextContent('Use an https:// URL.')
  })

  it('a required one shows the star but keeps its name, and says it is required', () => {
    render(<NdsTextarea label="First message" required />)
    const area = screen.getByRole('textbox', { name: 'First message' })
    expect(area.tagName).toBe('TEXTAREA')
    expect(area).toHaveAttribute('aria-required', 'true')
    expect(area).not.toHaveAttribute('required')
    expect(screen.getByText('*', { exact: false })).toHaveAttribute('aria-hidden', 'true')
  })
})

describe('NdsChoiceGroup', () => {
  function Host() {
    const [v, setV] = useState('ask')
    return (
      <NdsChoiceGroup aria-label="Mode" value={v} onValueChange={(x) => setV(String(x))}>
        <NdsChoice value="plan">Plan</NdsChoice>
        <NdsChoice value="ask">Ask</NdsChoice>
        <NdsChoice value="auto" disabled>
          Auto
        </NdsChoice>
      </NdsChoiceGroup>
    )
  }

  it('is a radio group whose buttons are the radios’ labels; a click or an arrow picks', async () => {
    render(<Host />)
    const group = screen.getByRole('radiogroup', { name: 'Mode' })
    expect(within(group).getByRole('radio', { name: 'Ask' })).toBeChecked()
    await userEvent.click(screen.getByText('Plan'))
    expect(within(group).getByRole('radio', { name: 'Plan' })).toBeChecked()
    within(group).getByRole('radio', { name: 'Plan' }).focus()
    await userEvent.keyboard('{ArrowRight}')
    await waitFor(() => expect(within(group).getByRole('radio', { name: 'Ask' })).toBeChecked())
    expect(within(group).getByRole('radio', { name: 'Auto' })).toBeDisabled()
    expect(screen.getByText('Ask').closest('label')?.className).toMatch(
      /has-\[\[data-checked\]\]:bg-nds-secondary-brand/,
    )
  })
})

describe('NdsListItem', () => {
  it('renders as the element given, with its title and subtitle, and marks the selected one', () => {
    render(
      <ul>
        <li>
          <NdsListItem
            render={<a href="/code/1" aria-current="page" />}
            selected
            title="Fix the date helper"
            subtitle="Codex · 2 hours ago"
          />
        </li>
        <li>
          <NdsListItem render={<a href="/code/2" />} title="Other" />
        </li>
      </ul>,
    )
    const open = screen.getByRole('link', { name: /Fix the date helper/ })
    expect(open).toHaveAttribute('aria-current', 'page')
    expect(open).toHaveTextContent('Codex · 2 hours ago')
    expect(open.className).toMatch(/\bborder-nds-secondary\b/)
    expect(screen.getByRole('link', { name: 'Other' }).className).not.toMatch(
      /\bbg-nds-secondary-brand\b/,
    )
  })
})

describe('NdsMenu', () => {
  it('opens from its trigger, moves by keyboard, and marks the destructive item', async () => {
    const onRename = vi.fn()
    render(
      <NdsMenu>
        <NdsMenuTrigger render={<NdsButton variant="tertiary" size="icon-sm" aria-label="More" />}>
          …
        </NdsMenuTrigger>
        <NdsMenuContent>
          <NdsMenuItem onClick={onRename}>Rename</NdsMenuItem>
          <NdsMenuItem destructive>Delete</NdsMenuItem>
        </NdsMenuContent>
      </NdsMenu>,
    )
    await userEvent.click(screen.getByRole('button', { name: 'More' }))
    const menu = await screen.findByRole('menu')
    expect(menu.className).toMatch(/\bshadow-nds-menu\b/)
    expect(within(menu).getByRole('menuitem', { name: 'Delete' }).className).toMatch(
      /\btext-nds-error\b/,
    )
    await userEvent.keyboard('{ArrowDown}')
    await userEvent.click(within(menu).getByRole('menuitem', { name: 'Rename' }))
    expect(onRename).toHaveBeenCalledTimes(1)
  })
})

describe('NdsDialog and NdsAlertDialog', () => {
  it('a dialog is named by its title, has the kit’s rules, and closes on Escape', async () => {
    function Host() {
      const [open, setOpen] = useState(true)
      return (
        <NdsDialog open={open} onOpenChange={setOpen}>
          <NdsDialogContent>
            <NdsDialogHeader>
              <NdsDialogTitle>Rename session</NdsDialogTitle>
            </NdsDialogHeader>
            <NdsDialogFooter data-testid="footer">
              <NdsButton>Save</NdsButton>
            </NdsDialogFooter>
          </NdsDialogContent>
        </NdsDialog>
      )
    }
    render(<Host />)
    const dialog = await screen.findByRole('dialog', { name: 'Rename session' })
    expect(dialog.className).toMatch(/\bsm:max-w-nds-modal\b/)
    expect(screen.getByTestId('footer').className).toMatch(/\bborder-t\b/)
    await userEvent.keyboard('{Escape}')
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
  })

  it('an alert dialog is named and described, and Cancel closes it', async () => {
    function Host() {
      const [open, setOpen] = useState(true)
      return (
        <NdsAlertDialog open={open} onOpenChange={setOpen}>
          <NdsAlertDialogContent>
            <NdsDialogHeader>
              <NdsAlertDialogTitle>Delete this session?</NdsAlertDialogTitle>
              <NdsAlertDialogDescription>This can’t be undone.</NdsAlertDialogDescription>
            </NdsDialogHeader>
            <NdsDialogFooter>
              <NdsAlertDialogCancel>Cancel</NdsAlertDialogCancel>
            </NdsDialogFooter>
          </NdsAlertDialogContent>
        </NdsAlertDialog>
      )
    }
    render(<Host />)
    const dialog = await screen.findByRole('alertdialog', { name: 'Delete this session?' })
    expect(dialog).toHaveAccessibleDescription('This can’t be undone.')
    const cancel = within(dialog).getByRole('button', { name: 'Cancel' })
    expect(cancel).toHaveAttribute('data-variant', 'tertiary')
    await userEvent.click(cancel)
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
  })
})

describe('NdsBanner', () => {
  it('names itself by its title, hides its icon, and holds an action', () => {
    render(
      <NdsBanner
        render={<section aria-labelledby="b-title" />}
        icon={<CodeXml />}
        title="Run a coding agent"
        titleAs="h2"
        titleId="b-title"
        body="A harness works on your repository."
        action={<NdsButton>Open</NdsButton>}
      />,
    )
    const banner = screen.getByRole('region', { name: 'Run a coding agent' })
    expect(
      within(banner).getByRole('heading', { level: 2, name: 'Run a coding agent' }),
    ).toBeVisible()
    expect(banner).toHaveTextContent('A harness works on your repository.')
    expect(within(banner).getByRole('button', { name: 'Open' })).toBeVisible()
    expect(banner.querySelector('svg')?.closest('[aria-hidden]')).not.toBeNull()
  })
})

describe('type helpers', () => {
  it('a title is a heading in the display face; a caption is italic', () => {
    render(
      <>
        <NdsTitle>Code</NdsTitle>
        <NdsTitle as="h2" size="primary">
          Big
        </NdsTitle>
        <NdsCaption>Sleeping.</NdsCaption>
        <a href="https://github.com/org/repo" className={NDS_LINK}>
          org/repo
        </a>
      </>,
    )
    const h1 = screen.getByRole('heading', { level: 1, name: 'Code' })
    expect(h1.className).toMatch(/\bfont-nds-display\b/)
    expect(h1.className).toMatch(/\btext-nds-title-secondary\b/)
    expect(screen.getByRole('heading', { level: 2 }).className).toMatch(
      /\btext-nds-title-primary\b/,
    )
    expect(screen.getByText('Sleeping.').className).toMatch(/\bitalic\b/)
    expect(screen.getByRole('link', { name: 'org/repo' }).className).toMatch(
      /\btext-nds-brand-link\b/,
    )
  })
})
