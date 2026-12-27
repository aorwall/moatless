/**
 * Chain: Sealed data gate (Task access, phase 3)
 *
 * An open task and a sealed one, each read through the other's own sandbox
 * token. A sealed Sandbox reads the open task's files; the open one gets "not
 * found" for the sealed task's, and the refusal is in the decision log.
 *
 * Chain: DATA-01 → DATA-02 → DATA-03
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

/** The workspace refusals the backend logged for the caller `sandboxId`. */
async function refusals(sandboxId: string): Promise<string[]> {
  const log = await readFile(process.env.E2E_BACKEND_LOG!, 'utf8')
  return log
    .split('\n')
    .filter(
      (line) =>
        line.includes('clearance does not cover the Sealed workspace') &&
        line.includes(`"sandbox_id":"${sandboxId}"`),
    )
}

/** A client logged in with the token of the task's own sandbox. */
async function sandboxOf(taskId: string): Promise<Moat> {
  const runtimeDir = join(process.env.E2E_LOCAL_SANDBOX_ROOT!, 'tasks', taskId, 'runtime')
  const path = join(runtimeDir, '.user_auth_token')
  await expect
    .poll(() => stat(path).then(Boolean, () => false), { message: `no sandbox token at ${path}` })
    .toBe(true)
  return new Moat(profile(), {
    USER_AUTH_TOKEN: (await readFile(path, 'utf8')).trim(),
    RUNTIME_DIR: runtimeDir,
    MOATLESS_API_KEY: '',
  })
}

const listFiles = (sandbox: Moat, taskId: string) =>
  sandbox.raw('GET', `/api/sandbox/v1/tasks/${taskId}/files/list?path=.&recursive=false`)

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
    testInfo.setTimeout(budget('sandboxReady', 'sandboxReady'))
    const workspace = await api.ensureTemplateWorkspace()
    const open = await api.createVibeTask({ workspaceId: workspace.id, name: 'data-gate-open' })
    ctx.set('openTaskId', open.taskId)
    const sealed = await api.createVibeTask({ workspaceId: SEALED_WORKSPACE, name: 'data-gate' })
    ctx.taskId = sealed.taskId
    for (const taskId of [open.taskId, sealed.taskId]) {
      const { ready } = await waitForSandboxReady(api, taskId)
      expect(ready, `the sandbox of ${taskId} did not become ready`).toBe(true)
    }
    const task = (await api.getTask(open.taskId)) as TaskResponse & { sandboxId?: string | null }
    expect(task.sandboxId, 'the open task names no Sandbox').toBeTruthy()
    ctx.set('openSandboxId', task.sandboxId!)
    progress(`Sealed task ${sealed.taskId} beside open task ${open.taskId}`)
  })

  test('DATA-02: The sealed task reads the open one', async () => {
    const openTask = ctx.get<string>('openTaskId')!
    const sealed = await sandboxOf(ctx.taskId!)
    const response = await sealed.raw('GET', '/api/v1/tasks?limit=200')
    expect(response.status).toBe(200)
    const listed = (response.body as { items?: { taskId: string }[] }).items ?? []
    expect(listed.map((task) => task.taskId)).toContain(openTask)
    expect((await listFiles(sealed, openTask)).status).toBe(200)
  })

  test('DATA-03: The open task reads no file of the sealed one', async () => {
    const open = await sandboxOf(ctx.get<string>('openTaskId')!)
    expect((await listFiles(open, ctx.get<string>('openTaskId')!)).status).toBe(200)
    expect((await listFiles(open, ctx.taskId!)).status).toBe(404)
    expect(await refusals(ctx.get<string>('openSandboxId')!)).not.toEqual([])
  })
})
