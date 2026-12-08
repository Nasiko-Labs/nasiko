/** Pure display helpers for the router page (kept out of component files for fast refresh). */
import { copy } from './copy'
import type { RoutingSource } from './types'

/** "Your default" to the owner, "Owner's default" to a superuser on someone else's agent. */
export function sourceLabel(source: RoutingSource, viewerIsOwner: boolean): string {
  if (source === 'attached') return copy.source.attached
  if (source === 'owner-default')
    return viewerIsOwner ? copy.source.default : copy.source.ownerDefault
  return copy.source.none
}

/** The built-in providers' names as people write them; an added provider keeps the name it was given. */
const PROVIDER_NAMES: Readonly<Record<string, string>> = {
  openai: 'OpenAI',
  anthropic: 'Anthropic',
  google: 'Google',
  gemini: 'Google Gemini',
  openrouter: 'OpenRouter',
  mistral: 'Mistral',
  groq: 'Groq',
  xai: 'xAI',
  deepseek: 'DeepSeek',
  bedrock: 'AWS Bedrock',
  azure: 'Azure OpenAI',
}

export const providerName = (provider: string, displayName?: string | null): string =>
  displayName || PROVIDER_NAMES[provider] || provider
