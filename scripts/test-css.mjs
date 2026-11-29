// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors
// What WittyTuner's stylesheets must keep: checked on the CSS itself, as the layout check needs a server.
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { test } from 'node:test'

const css = readFileSync(new URL('../web/app/tvsettings.css', import.meta.url), 'utf8').replace(/\/\*[\s\S]*?\*\//g, '')
const rules = [...css.matchAll(/([^{}]+)\{([^}]*)\}/g)].map((m) => ({ sel: m[1].trim(), body: m[2] }))
const defined = (cls) => rules.filter((r) => r.sel.split(',').some((s) => new RegExp(`(^|\s)\.${cls}$`).test(s.trim())))

// The encrypted channels page and a field's hint were both .tvs-help, so the whole page was drawn
// in the hint's small grey letters.
test('a class names one thing', () => {
  for (const cls of ['tvs-help', 'tvs-helppage']) assert.ok(defined(cls).length <= 1, `.${cls} is defined ${defined(cls).length} times`)
})

// In TV mode a link on the encrypted channels page was 20 pixels high: too small to land on with a remote.
test('the encrypted channels page has links a remote can reach in TV mode', () => {
  const tv = rules.filter((r) => /html\.tv-mode\s+\.tvs-helppage\b[^,]*\ba\b/.test(r.sel))
  assert.ok(tv.some((r) => /min-height:\s*48px/.test(r.body) && /min-width:\s*48px/.test(r.body)), 'no 48px links in TV mode')
})
