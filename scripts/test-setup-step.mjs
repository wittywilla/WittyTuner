// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors
// The first-run Live TV step (web/app/SetupStep.tsx), without a browser: asking WittyTuner gives up
// and tries again on its own, and while it's asking the step can still be left (WittyTuner #33).
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { rmSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { build } from 'esbuild'

const root = resolve(fileURLToPath(new URL('..', import.meta.url)))

async function bundle(entry, plugins = []) {
  const out = join(root, 'web/app', `.${Math.random().toString(36).slice(2)}.tmp.mjs`)
  await build({ entryPoints: [join(root, entry)], outfile: out, bundle: true, format: 'esm', platform: 'node', jsx: 'automatic', logLevel: 'warning', plugins, external: ['react', 'react/jsx-runtime', 'react-dom', 'react-dom/server'] })
  try { return await import(pathToFileURL(out).href) } finally { rmSync(out, { force: true }) }
}

test('a request that never answers is given up on, and asked again', async () => {
  const { askPatiently } = await bundle('web/app/askPatiently.ts')
  let calls = 0
  const never = (signal) => { calls++; return new Promise((_, no) => signal.addEventListener('abort', () => no(new Error('aborted')))) }
  const started = Date.now()
  await assert.rejects(askPatiently(never, { tries: 3, timeoutMs: 30, gapMs: 5 }))
  assert.equal(calls, 3)
  assert.ok(Date.now() - started < 2000)
})

test('a service still starting answers on a later try', async () => {
  const { askPatiently } = await bundle('web/app/askPatiently.ts')
  let calls = 0
  const late = async () => { if (++calls < 2) throw new Error('502'); return ['demo'] }
  assert.deepEqual(await askPatiently(late, { tries: 3, timeoutMs: 1000, gapMs: 5 }), ['demo'])
  assert.equal(calls, 2)
})

test('leaving the page stops the asking', async () => {
  const { askPatiently } = await bundle('web/app/askPatiently.ts')
  const gone = new AbortController()
  let calls = 0
  const p = askPatiently(async () => { calls++; throw new Error('502') }, { tries: 5, timeoutMs: 1000, gapMs: 50 }, gone.signal)
  gone.abort()
  await assert.rejects(p)
  assert.ok(calls <= 1, `asked ${calls} times after the page went`)
})

test('while it asks, the step has Back and a way on', async () => {
  const marks = { name: 'app', setup(b) {
    b.onResolve({ filter: /^@wms\/app\/|^\.\/TunerSetup$|\.css$/ }, (a) => ({ path: a.path, namespace: 'stub' }))
    b.onLoad({ filter: /.*/, namespace: 'stub' }, (a) => ({ loader: 'jsx', contents: a.path === '@wms/app/api'
      ? 'export const api = { get: () => new Promise(() => {}), post: () => new Promise(() => {}) }'
      : `import { createElement as h } from 'react'
         export default () => null
         export const Spinner = () => h('i', null, 'spinner')
         export const Button = ({ children }) => h('button', null, children)
         export const Notice = ({ children }) => h('div', null, children)
         export const IconCheck = () => null, IconPlus = () => null
         export const LaterNote = () => null
         export const StepHead = ({ title }) => h('h1', null, title)
         export const StepActions = ({ back, children }) => h('nav', null, back ? h('button', null, 'Back') : null, children)` }))
  } }
  const { default: SetupStep } = await bundle('web/app/SetupStep.tsx', [marks])
  const { createElement } = await import('react')
  const { renderToStaticMarkup } = await import('react-dom/server')
  const html = renderToStaticMarkup(createElement(SetupStep, { next() {}, back() {} }))
  assert.match(html, /Asking WittyTuner/)
  assert.match(html, /<nav><button>Back<\/button><button>Set it up later<\/button><\/nav>/)
})

test('a demo tuner that can’t be added says why', async () => {
  const src = (await import('node:fs')).readFileSync(join(root, 'web/app/SetupStep.tsx'), 'utf8')
  assert.match(src, /setDemoErr\(sentence\(e\?\.message\)/)
  assert.match(src, /role="alert">\{demoErr\}/)
})
