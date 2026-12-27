/** Pure display helpers for the router page (kept out of component files for fast refresh). */
import { copy } from './copy'
import type { ProviderCatalog, RoutingSource } from './types'

/** The parts of one catalog model that [`modelPriceLabel`] reads. */
type CatalogModelPrice = Pick<
  ProviderCatalog['models'][number],
  | 'pricing_available'
  | 'input_price_per_1m'
  | 'output_price_per_1m'
  | 'is_voice'
  | 'unit_price'
  | 'price_unit'
>

const dollars = (v: number | null | undefined) => (v === null || v === undefined ? null : `$${v}`)

/**
 * What a provider's model list shows beside a model: its token price when it has one, else the
 * per-unit price its provider states (a speech model's per audio minute or per 1M characters),
 * else "no price". A speech model is marked "voice". A unit price whose unit is not recognised is
 * not shown: a number without its unit would read as a token price.
 */
export function modelPriceLabel(m: CatalogModelPrice): string {
  const unit = m.price_unit ? copy.priceUnit[m.price_unit] : undefined
  const price = m.pricing_available
    ? `${dollars(m.input_price_per_1m)} / ${dollars(m.output_price_per_1m)}`
    : m.unit_price != null && unit
      ? `${dollars(m.unit_price)} / ${unit}`
      : copy.noPrice
  return m.is_voice ? `${copy.voice} · ${price}` : price
}

/** "Your default" to the owner, "Owner's default" to a superuser on someone else's agent; a key grant overrides both. */
export function sourceLabel(
  source: RoutingSource,
  viewerIsOwner: boolean,
  granted = false,
): string {
  if (granted) return copy.providedKey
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
