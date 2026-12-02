// The Nasiko UI Design System's primitives (`Nds*`, nasiko-ds.css), one story per primitive. Every story runs as a
// browser test with axe (`npm run test:stories`), in light and dark.
import type { Meta, StoryObj } from '@storybook/react-vite'
import { CodeXml, MoreHorizontal } from 'lucide-react'
import { useState } from 'react'
import { expect, userEvent, within } from 'storybook/test'
import { NdsBanner } from './banner'
import { NdsButton, asNdsButton } from './button'
import { NdsCard, NdsCardTitle } from './card'
import { NdsChip } from './chip'
import { NdsChoice, NdsChoiceGroup } from './choice'
import {
  NdsAlertDialog,
  NdsAlertDialogCancel,
  NdsAlertDialogContent,
  NdsAlertDialogDescription,
  NdsAlertDialogTitle,
  NdsDialogFooter,
  NdsDialogHeader,
} from './dialog'
import { NdsInput, NdsTextarea } from './field'
import { NdsListItem } from './list-item'
import { NdsMenu, NdsMenuContent, NdsMenuItem, NdsMenuSeparator, NdsMenuTrigger } from './menu'
import { NDS_LINK, NdsCaption, NdsTitle } from './typography'

const meta: Meta = { title: 'Shared/Nasiko design system' }
export default meta
type Story = StoryObj

export const Buttons: Story = {
  render: () => (
    <div className="flex flex-col gap-4">
      {(['sm', 'md', 'lg'] as const).map((size) => (
        <div key={size} className="flex flex-wrap items-center gap-3">
          <NdsButton size={size}>Primary</NdsButton>
          <NdsButton size={size} variant="secondary">
            Secondary
          </NdsButton>
          <NdsButton size={size} variant="tertiary">
            Tertiary
          </NdsButton>
          <NdsButton size={size} variant="destructive">
            Delete
          </NdsButton>
          <NdsButton size={size} variant="link">
            Link
          </NdsButton>
          <NdsButton size={size} disabled>
            Disabled
          </NdsButton>
        </div>
      ))}
      <div className="flex items-center gap-3">
        <a href="#code" {...asNdsButton({ variant: 'tertiary', size: 'sm' })}>
          A link as a button
        </a>
        <NdsButton variant="tertiary" size="icon-sm" aria-label="More">
          <MoreHorizontal aria-hidden />
        </NdsButton>
      </div>
    </div>
  ),
}

export const Chips: Story = {
  render: () => (
    <div className="flex flex-wrap gap-2">
      {(['neutral', 'brand', 'success', 'warning', 'error', 'information'] as const).map((v) => (
        <NdsChip key={v} variant={v} size="sm">
          {v}
        </NdsChip>
      ))}
      <NdsChip variant="brand">Medium</NdsChip>
    </div>
  ),
}

export const Fields: Story = {
  render: () => (
    <form noValidate className="flex max-w-md flex-col gap-5">
      <NdsInput label="Repository" help="Private repositories need GitHub connected." />
      <NdsInput
        label="Repository"
        defaultValue="http://github.com/org/repo"
        error="Use an https:// or ssh:// URL."
      />
      <NdsTextarea label="First message" required placeholder="What should it do?" />
    </form>
  ),
}

export const Choices: Story = {
  render: function Render() {
    const [value, setValue] = useState('ask')
    return (
      <NdsChoiceGroup aria-label="Mode" value={value} onValueChange={(v) => setValue(String(v))}>
        {['Plan', 'Ask', 'Auto-edit', 'Auto'].map((name) => (
          <NdsChoice key={name} value={name.toLowerCase()}>
            {name}
          </NdsChoice>
        ))}
      </NdsChoiceGroup>
    )
  },
  play: async ({ canvasElement }) => {
    const c = within(canvasElement)
    await userEvent.click(c.getByText('Plan'))
    await expect(c.getByRole('radio', { name: 'Plan' })).toBeChecked()
  },
}

export const CardsAndList: Story = {
  render: () => (
    <div className="flex max-w-md flex-col gap-4">
      <NdsCard interactive className="gap-2 p-5">
        <NdsCardTitle>Interactive card</NdsCardTitle>
        <p className="text-nds-body-secondary">Hover lifts it.</p>
      </NdsCard>
      <ul className="flex flex-col gap-1">
        <li>
          <NdsListItem
            render={<a href="#one" aria-current="page" />}
            selected
            title="Add a test for the date helper"
            subtitle="Codex · date-utils · 2 hours ago"
          />
        </li>
        <li>
          <NdsListItem
            render={<a href="#two" />}
            title="Rename the build script"
            subtitle="Claude Code · 1 day ago"
          />
        </li>
      </ul>
    </div>
  ),
}

export const Menu: Story = {
  render: () => (
    <NdsMenu>
      <NdsMenuTrigger render={<NdsButton variant="tertiary" size="icon-sm" aria-label="Actions" />}>
        <MoreHorizontal aria-hidden />
      </NdsMenuTrigger>
      <NdsMenuContent align="start">
        <NdsMenuItem>Suspend</NdsMenuItem>
        <NdsMenuItem>Rename</NdsMenuItem>
        <NdsMenuSeparator />
        <NdsMenuItem destructive>Delete</NdsMenuItem>
      </NdsMenuContent>
    </NdsMenu>
  ),
  play: async ({ canvasElement }) => {
    await userEvent.click(within(canvasElement).getByRole('button', { name: 'Actions' }))
    const menu = await within(canvasElement.ownerDocument.body).findByRole('menu')
    await expect(within(menu).getByRole('menuitem', { name: 'Delete' })).toBeVisible()
  },
}

export const Dialog: Story = {
  render: () => (
    <NdsAlertDialog open>
      <NdsAlertDialogContent>
        <NdsDialogHeader>
          <NdsAlertDialogTitle>Delete this session?</NdsAlertDialogTitle>
          <NdsAlertDialogDescription>
            Deletes this conversation and the session’s files. This can’t be undone.
          </NdsAlertDialogDescription>
        </NdsDialogHeader>
        <NdsDialogFooter>
          <NdsAlertDialogCancel>Cancel</NdsAlertDialogCancel>
          <NdsButton variant="destructive">Delete</NdsButton>
        </NdsDialogFooter>
      </NdsAlertDialogContent>
    </NdsAlertDialog>
  ),
}

export const BannerAndType: Story = {
  render: () => (
    <div className="flex max-w-2xl flex-col gap-4">
      <NdsTitle>Code</NdsTitle>
      <NdsCaption>Sleeping. Files are kept; your next message wakes it.</NdsCaption>
      <p className="font-nds-body text-nds-body-secondary text-nds-primary">
        Cloned from{' '}
        <a className={NDS_LINK} href="#repo">
          nasiko-labs/date-utils
        </a>
        .
      </p>
      <NdsBanner
        render={<section aria-labelledby="story-banner" />}
        icon={<CodeXml />}
        title="Run a coding agent"
        titleAs="h2"
        titleId="story-banner"
        body="A harness works on your repository in a sandbox of its own."
        action={
          <a href="#code" {...asNdsButton({ variant: 'link' })}>
            Code
          </a>
        }
      >
        <div className="mt-2 flex flex-wrap gap-2">
          <a href="#codex" {...asNdsButton({ variant: 'tertiary', size: 'sm' })}>
            Codex
          </a>
        </div>
      </NdsBanner>
    </div>
  ),
}
