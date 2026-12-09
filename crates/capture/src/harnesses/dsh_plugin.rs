#[cfg_attr(dylint_lib = "rr_lints", expect(jsmodel))]
pub(super) const TEMPLATE: &str = r"import { spawn } from 'node:child_process'

const RH_PATH = '__RH_PATH__'
const ARGS = 'capture hook --harness dsh'.split(' ')

export const name = 'rivethub-capture'
export const inject = ['sessions']

function capture(id, event, cwd, eventId) {
  if (typeof id !== 'string' || id.length === 0) return
  try {
    const payload = JSON.stringify({
      session_id: id,
      hook_event_name: event,
      cwd: typeof cwd === 'string' ? cwd : undefined,
      event_id: eventId,
    })
    const child = spawn(RH_PATH, ARGS, {
      stdio: ['pipe', 'ignore', 'ignore'],
      detached: true,
      windowsHide: true,
    })
    child.on('error', () => {})
    child.stdin?.on('error', () => {})
    child.stdin?.end(payload)
    child.unref()
  } catch {}
}

export function apply(ctx) {
  try {
    ctx.on('session/event', (session, event) => {
      if (event?.type !== 'turn/end') return
      capture(session?.id || session?.header?.id, event.type, session?.header?.cwd || session?.cwd)
    })
    ctx.on('subagent/end', (info) => {
      if (info?.local !== true) return
      capture(info.id, 'subagent/end', undefined, info.runId)
    })
  } catch {}
}
";
