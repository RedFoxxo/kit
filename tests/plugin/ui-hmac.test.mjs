import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { describe, it } from 'node:test'

// plugin/ui.html proves the bridge key with HMAC-SHA256 in plain JavaScript; run just that part.
const html = readFileSync(new URL('../../plugin/ui.html', import.meta.url), 'utf8')
const source = html.slice(html.indexOf('// --- hmac:'), html.indexOf('// --- end hmac ---'))
const hmacHex = new Function(`${source}\nreturn hmacHex`)()

describe('plugin window: HMAC-SHA256', () => {
  it('matches RFC 4231 test case 2', () => {
    assert.equal(hmacHex('Jefe', 'what do ya want for nothing?'), '5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843')
  })

  it('matches the proof kit makes (same vector as src/bridge/mod.rs)', () => {
    assert.equal(hmacHex('k', 'plugin:47000:abc:def'), '39950cba7d22c561ff4f2edb39a21a33a47e7af0b1152bfebf1f73453b2bbdd4')
  })

  it('handles a key and a message longer than one block', () => {
    assert.equal(hmacHex('x'.repeat(100), 'y'.repeat(200)), '7b4c9ca02aa1835cb8a12a1f13e915dc44f1370e56f951c1b86298c71f6c8fb9')
  })
})
