/**
 * Chain: Sealed data gate (Task access, phase 3)
 *
 * A sealed task's sandbox lists tasks with its own token. Its clearance reaches
 * only the Tasks its Sandbox runs, so it lists only itself.
 * The data gate is log-only for one release: the listing still returns the
 * owner's other tasks, and the call writes one `gate="data"` line counting
 * them and sampling a few. The enforcing release asserts the listing instead.
 *
 * Chain: DATA-01 → DATA-02
 */

import { readFile, stat } from 'node:fs/promises'
import { join } from 'node:path'
import { Moat } from '../../shared/moat'
import { budget, missingCapability, profile } from '../../shared/profile'
import type { TaskResponse } from '../../shared/types'
import { ChainContext } from '../context/chain-context'
import { expect, test } from '../fixtures/api-fixtures'
import { progress } from '../helpers/progress'
import { discardTask } from '../helpers/teardown'
import { waitForSandboxReady } from '../steps'

/** `workspace_id` of the key `scripts/local-e2e/run.sh` declares. */
const SEALED_WORKSPACE = 'ws_e2e-sealed'

/** The data gate's lines the backend wrote for `sandboxId`. */
async function hidden(sandboxId: string): Promise<string[]> {
  const log = await readFile(process.env.E2E_BACKEND_LOG!, 'utf8')
  return log
    .split('\n')
    .filter(
      (line) =>
        line.includes('clearance does not cover the writer') &&
        (line.includes(`sandbox_id=${sandboxId}`) || line.includes(`"sandbox_id":"${sandboxId}"`)),
    )
}

/** How many records a decision line says it hides. */
function hiddenCount(line: string): number {
  return Number(/hidden[=:"]+(\d+)/.exec(line)?.[1] ?? 0)
}

/** Whether a decision line samples `id` among the records it hides. */
function samples(line: string, id: string): boolean {
  const ids = /record_ids[=:"]+(\[[^\]]*\])/.exec(line)?.[1] ?? ''
  return ids.includes(id)
}

/** The sandbox token `sandbox-local` persisted under the task's runtime dir. */
async function sandboxToken(runtimeDir: string): Promise<string> {
  const path = join(runtimeDir, '.user_auth_token')
  const deadline = Date.now() + 30_000
  while (Date.now() < deadline) {
    if (await stat(path).catch(() => null)) {
      return (await readFile(path, 'utf8')).trim()
    }
    await new Promise((resolve) => setTimeout(resolve, 500))
  }
  throw new Error(`no sandbox token at ${path}`)
}

test.describe('Chain: Sealed data gate', () => {
  const reason = missingCapability('sealedWorkspace')
  test.skip(reason !== null, reason ?? '')
  test.describe.configure({ mode: 'serial' })

  const ctx = new ChainContext()

  test.afterAll(async ({ api }) => {
    await discardTask(api, ctx.get<string>('openTaskId'))
    await discardTask(api, ctx.taskId)
  })

  test('DATA-01: The owner has an open task and a sealed one', async ({ api }, testInfo) => {
    testInfo.setTimeout(budget('sandboxReady'))
    const workspace = await api.ensureTemplateWorkspace()
    const open = await api.createVibeTask({ workspaceId: workspace.id, name: 'data-gate-open' })
    ctx.set('openTaskId', open.taskId)
    const sealed = await api.createVibeTask({ workspaceId: SEALED_WORKSPACE, name: 'data-gate' })
    ctx.taskId = sealed.taskId
    const { ready } = await waitForSandboxReady(api, sealed.taskId)
    expect(ready, 'the sealed task sandbox did not become ready').toBe(true)
    const runtimeDir = join(process.env.E2E_LOCAL_SANDBOX_ROOT!, 'tasks', sealed.taskId, 'runtime')
    ctx.set('runtimeDir', runtimeDir)
    ctx.set('token', await sandboxToken(runtimeDir))
    const task = (await api.getTask(sealed.taskId)) as TaskResponse & { sandboxId?: string | null }
    expect(task.sandboxId, 'the sealed task names no Sandbox').toBeTruthy()
    ctx.set('sandboxId', task.sandboxId!)
    progress(`Sealed task ${sealed.taskId} beside open task ${open.taskId}`)
  })

  test('DATA-02: The sealed task lists only itself', async () => {
    const own = ctx.taskId!
    const openTask = ctx.get<string>('openTaskId')!
    const sandbox = new Moat(profile(), {
      USER_AUTH_TOKEN: ctx.get<string>('token')!,
      RUNTIME_DIR: ctx.get<string>('runtimeDir')!,
      MOATLESS_API_KEY: '',
    })
    const response = await sandbox.raw('GET', '/api/v1/tasks?limit=200')
    expect(response.status).toBe(200)
    const listed = ((response.body as { items?: { taskId: string }[] }).items ?? []).map(
      (task) => task.taskId,
    )
    expect(listed, 'the log-only gate still lists the open task').toContain(openTask)

    const lines = (await hidden(ctx.get<string>('sandboxId')!)).filter((line) =>
      /record[=:"]+task_list/.test(line),
    )
    const others = listed.filter((id) => id !== own)
    expect(
      Math.max(0, ...lines.map(hiddenCount)),
      'one data-gate line counts every other listed task',
    ).toBeGreaterThanOrEqual(others.length)
    expect(
      lines.filter((line) => samples(line, own)),
      'the sealed task would hide itself',
    ).toEqual([])
  })
})
