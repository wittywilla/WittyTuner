// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

// askPatiently asks, giving up on a try that takes longer than timeoutMs and trying again after
// gapMs, up to tries times. Right after WittyTuner is installed its service can still be starting,
// and a request made then may fail at once or never be answered at all (WittyTuner #33). gone
// stops it: the page was left.
export type Patience = { tries: number; timeoutMs: number; gapMs: number }

export const setupPatience: Patience = { tries: 3, timeoutMs: 10_000, gapMs: 2_000 }

export async function askPatiently<T>(ask: (signal: AbortSignal) => Promise<T>, p: Patience = setupPatience, gone?: AbortSignal): Promise<T> {
  let last: unknown = new Error('not asked')
  for (let i = 0; i < p.tries; i++) {
    if (gone?.aborted) throw gone.reason ?? new Error('left')
    if (i > 0) await pause(p.gapMs, gone)
    if (gone?.aborted) throw gone.reason ?? new Error('left')
    const one = new AbortController()
    const stop = () => one.abort(gone?.reason)
    gone?.addEventListener('abort', stop, { once: true })
    const timer = setTimeout(() => one.abort(new Error('no answer in time')), p.timeoutMs)
    try {
      return await ask(one.signal)
    } catch (e) {
      last = e
    } finally {
      clearTimeout(timer)
      gone?.removeEventListener('abort', stop)
    }
  }
  throw last
}

function pause(ms: number, gone?: AbortSignal) {
  return new Promise<void>((done) => {
    const t = setTimeout(finish, ms)
    function finish() { clearTimeout(t); gone?.removeEventListener('abort', finish); done() }
    gone?.addEventListener('abort', finish, { once: true })
  })
}
