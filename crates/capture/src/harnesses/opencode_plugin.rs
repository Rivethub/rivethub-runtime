#[cfg_attr(dylint_lib = "rr_lints", expect(jsmodel))]
pub(super) const TEMPLATE: &str = r"import { spawn } from 'node:child_process'

const RH_PATH: string = '__RH_PATH__'
const ARGS: string[] = 'capture hook --harness opencode'.split(' ')

const FINISHED = new Set(['session.execution.succeeded', 'session.execution.failed', 'session.execution.interrupted'])

type SessionEvent = {
  id?: string
  type?: string
  location?: { directory?: string }
  data?: { sessionID?: string }
}

type Context = {
  location?: { directory?: string }
  event: { subscribe: (options: { signal: AbortSignal }) => AsyncIterable<SessionEvent> }
}

type ServerInput = { directory?: string }

type ServerEvent = {
  id?: string
  type?: string
  properties?: { sessionID?: string }
}

function capture(sessionID: unknown, event: string, directory?: string, eventID?: string): void {
  if (typeof sessionID !== 'string' || sessionID.length === 0) return
  try {
    const payload = JSON.stringify({ session_id: sessionID, hook_event_name: event, cwd: directory, event_id: eventID })
    const child = spawn(RH_PATH, ARGS, { stdio: ['pipe', 'ignore', 'ignore'], detached: true, windowsHide: true })
    child.on('error', () => {})
    child.stdin?.on('error', () => {})
    child.stdin?.end(payload)
    child.unref()
  } catch {}
}

async function watch(ctx: Context, signal: AbortSignal): Promise<void> {
  try {
    for await (const event of ctx.event.subscribe({ signal })) {
      if (typeof event?.type !== 'string' || !FINISHED.has(event.type)) continue
      capture(event.data?.sessionID, event.type, event.location?.directory ?? ctx.location?.directory, event.id)
    }
  } catch {}
}

export default {
  id: 'rivethub-capture',
  setup: (ctx: Context) => {
    const controller = new AbortController()
    void watch(ctx, controller.signal)
    return () => controller.abort()
  },
  server: async (input?: ServerInput) => ({
    event: async (hook?: { event?: ServerEvent }) => {
      const event = hook?.event
      if (event?.type === 'session.idle') capture(event.properties?.sessionID, event.type, input?.directory, event.id)
    },
  }),
}
";
