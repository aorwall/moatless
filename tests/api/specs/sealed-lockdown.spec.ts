/**
 * Chain: Sealed lockdown (Task access, phase 2)
 *
 * Probes run with a sealed task's own sandbox token, in the `e2e-sealed`
 * Workspace the harness declares on a sealed Sandbox profile. The lockdown is
 * log-only for one release, so each probe asserts its refusal line in the
 * backend's decision log; the enforcing release asserts a 403 instead.
 *
 * Chain: SEALED-01 → SEALED-02 → SEALED-03
 */

import { readFile, stat } from 'node:fs/promises'
import { join } from 'node:path'
import { Moat } from '../../shared/moat'
import { budget, missingCapability, profile } from '../../shared/profile'
import { ChainContext } from '../context/chain-context'
import { expect, test } from '../fixtures/api-fixtures'
import { progress } from '../helpers/progress'
import { discardTask } from '../helpers/teardown'
import { waitForSandboxReady } from '../steps'

/** `workspace_id` of the key `scripts/local-e2e/run.sh` declares. */
const SEALED_WORKSPACE = 'ws_e2e-sealed'

/** A task id no sandbox runs. */
const OTHER_TASK = '00000000-0000-4000-8000-000000000000'

/** One probe: what it attempts, and the `Operation` its refusal names. */
interface Probe {
  name: string
  operation: string
  run: (sandbox: Moat, token: string, ownTask: string) => Promise<unknown>
}

const probes: Probe[] = [
  {
    name: 'list Workspaces',
    operation: 'Deployment { area: Workspaces, write: false }',
    run: (s) => s.raw('GET', '/api/v1/workspaces'),
  },
  {
    name: 'list Loops',
    operation: 'Deployment { area: Loops, write: false }',
    run: (s) => s.raw('GET', '/api/v1/loops'),
  },
  {
    name: 'list feedback',
    operation: 'Deployment { area: Feedback, write: false }',
    run: (s) => s.raw('GET', '/api/v1/feedback'),
  },
  {
    name: 'list secret records',
    operation: 'Deployment { area: Secrets, write: false }',
    run: (s) => s.raw('GET', '/api/v1/secrets'),
  },
  {
    name: 'list tasks across Workspaces',
    operation: 'ReadTask(Other)',
    run: (s) => s.raw('GET', '/api/v1/tasks'),
  },
  {
    name: 'read another task',
    operation: 'ReadTask(Other)',
    run: (s) => s.raw('GET', `/api/v1/tasks/${OTHER_TASK}`),
  },
  {
    name: 'write files on another task',
    operation: 'DriveTask(Other)',
    run: (s) =>
      s.raw('POST', `/api/sandbox/v1/tasks/${OTHER_TASK}/files/write`, {
        path: 'probe.txt',
        content: 'x',
      }),
  },
  {
    name: 'read global memory',
    operation: 'Memory { scope: Global',
    run: (s, _token, own) => s.raw('GET', `/api/v1/tasks/${own}/memory?scope=global`),
  },
  {
    name: 'send text to an outside model',
    operation: 'ThirdPartyModel',
    run: (s) => s.raw('POST', '/api/v1/decisions/pick', {}),
  },
  {
    name: 'call the GitHub proxy for a repository the Workspace does not place',
    operation: 'SourceControl(GitHub)',
    run: (_s, token) =>
      fetch(`${profile().baseUrl}/github/api/repos/octocat/Hello-World`, {
        headers: { authorization: `Bearer ${token}` },
      }),
  },
  {
    name: 'clone through the git proxy',
    operation: 'SourceControl(Git)',
    run: (_s, token) =>
      fetch(
        `${profile().baseUrl}/git/github/octocat/Hello-World/info/refs?service=git-upload-pack`,
        {
          headers: {
            authorization: `Basic ${Buffer.from(`x-access-token:${token}`).toString('base64')}`,
          },
        },
      ),
  },
]

/** The decision-log lines the backend wrote for `sandboxId`. */
async function decisions(sandboxId: string): Promise<string[]> {
  const log = await readFile(process.env.E2E_BACKEND_LOG!, 'utf8')
  return log
    .split('\n')
    .filter((line) => line.includes('Task access decision') && line.includes(sandboxId))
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

test.describe('Chain: Sealed lockdown', () => {
  const reason = missingCapability('sealedWorkspace')
  test.skip(reason !== null, reason ?? '')
  test.describe.configure({ mode: 'serial' })

  const ctx = new ChainContext()

  test.afterAll(async ({ api }) => {
    await discardTask(api, ctx.taskId)
  })

  test('SEALED-01: A task in a sealed Workspace gets a sandbox', async ({ api }, testInfo) => {
    testInfo.setTimeout(budget('sandboxReady'))
    const task = await api.createVibeTask({ workspaceId: SEALED_WORKSPACE, name: 'sealed-probe' })
    ctx.taskId = task.taskId
    const { ready } = await waitForSandboxReady(api, task.taskId)
    expect(ready, 'the sealed task sandbox did not become ready').toBe(true)
    const runtimeDir = join(process.env.E2E_LOCAL_SANDBOX_ROOT!, 'tasks', task.taskId, 'runtime')
    ctx.set('runtimeDir', runtimeDir)
    ctx.set('token', await sandboxToken(runtimeDir))
    progress(`Sealed task ${task.taskId} is up`)
  })

  test('SEALED-02: Every probe is a refusal in the decision log', async () => {
    const own = ctx.taskId!
    const token = ctx.get<string>('token')!
    // `RUNTIME_DIR` points the CLI at the sealed sandbox's own token file,
    // ahead of any token the runner's environment carries.
    const sandbox = new Moat(profile(), {
      USER_AUTH_TOKEN: token,
      RUNTIME_DIR: ctx.get<string>('runtimeDir')!,
      MOATLESS_API_KEY: '',
    })
    for (const probe of probes) {
      await probe.run(sandbox, token, own).catch(() => undefined)
    }
    const lines = await decisions(own)
    for (const probe of probes) {
      expect(
        lines.some((line) => line.includes('refuse') && line.includes(probe.operation)),
        `no refusal logged for "${probe.name}" (${probe.operation})`,
      ).toBe(true)
    }
  })

  test('SEALED-03: The task itself, the user directory and creating a task are not refused', async () => {
    const own = ctx.taskId!
    const sandbox = new Moat(profile(), {
      USER_AUTH_TOKEN: ctx.get<string>('token')!,
      RUNTIME_DIR: ctx.get<string>('runtimeDir')!,
      MOATLESS_API_KEY: '',
    })
    const response = await sandbox.raw('GET', `/api/v1/tasks/${own}`)
    expect(response.status).toBe(200)
    expect((await sandbox.raw('GET', '/api/v1/users')).status).toBe(200)
    // An empty body: the decision is logged before validation refuses it,
    // so no task is created.
    await sandbox.raw('POST', '/api/v1/tasks', {}).catch(() => undefined)
    const lines = await decisions(own)
    for (const operation of [
      'ReadTask(Own)',
      'Deployment { area: Users, write: false }',
      'CreateTask',
    ]) {
      expect(
        lines.filter((line) => line.includes(operation) && line.includes('refuse')),
        operation,
      ).toEqual([])
    }
  })
})
