import { existsSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { describe, expect, it } from 'vitest'
import { MCP_LOGOS } from './mcpLogos'

// The crate sits under `oss/` here and at the root of the public repo. CI's public-layout job copies `ui/` alone, so
// there is nothing to compare against there: skip, and the private UI tests still compare.
const source = ['../../../../oss/mcp-gateway/src/logos.rs', '../../../../mcp-gateway/src/logos.rs']
  .map((p) => join(import.meta.dirname, p))
  .find(existsSync)

describe('mock MCP logos', () => {
  it.skipIf(!source)('match the marks the server ships', () => {
    const rust = readFileSync(source!, 'utf8')
    const shipped = Object.fromEntries(
      [...rust.matchAll(/^pub const (\w+): &str = "(data:[^"]+)";$/gm)].map(([, n, uri]) => [
        n.toLowerCase(),
        uri,
      ]),
    )
    expect(Object.keys(shipped).length).toBeGreaterThan(0)
    expect(MCP_LOGOS).toEqual(shipped)
  })
})
