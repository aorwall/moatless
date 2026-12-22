/**
 * Chain: A Checked Result per Harness
 *
 * A task created with an output schema, run once per harness: its agent submits
 * a value that does not fit, is refused, corrects it, and the task's creator
 * reads the checked value.
 *
 * Chain:
 *   OUTPUT-01 → OUTPUT-02 → OUTPUT-03
 */

import { budget, type Capabilities, missingCapability } from '../../shared/profile'
import { ChainContext } from '../context/chain-context'
import { chainEvents } from '../context/chain-events'
import { expect, test } from '../fixtures/api-fixtures'
import { discardTask } from '../helpers/teardown'
import { waitForAgentTurnComplete } from '../steps'

const HARNESSES: { agentProfile: string; needs: keyof Capabilities }[] = [
  { agentProfile: 'claude-code', needs: 'claudeCredentials' },
  { agentProfile: 'codex', needs: 'codexConnection' },
]

const OUTPUT_SCHEMA = {
  type: 'object',
  properties: {
    verdict: { enum: ['pass', 'fail'] },
    refusal: { type: 'string' },
  },
  required: ['verdict', 'refusal'],
  additionalProperties: false,
}

for (const { agentProfile, needs } of HARNESSES) {
  const reason = missingCapability(needs)

  test.describe(`Chain: A Checked Result (${agentProfile})`, () => {
    test.describe.configure({ mode: 'serial' })

    test.skip(reason !== null, reason ?? '')

    const ctx = new ChainContext()
    const events = chainEvents()

    test.beforeAll(async ({ api }) => {
      ctx.repositoryId = (await api.ensureTemplateRepository()).id
    })

    test.afterAll(async ({ api }) => {
      await discardTask(api, ctx.taskId)
    })

    test('OUTPUT-01: A task that owes a result says it is pending', async ({ api }) => {
      const task = await api.createVibeTask({
        templateId: ctx.repositoryId!,
        name: `output-${agentProfile}`,
        agentProfile,
        outputSchema: OUTPUT_SCHEMA,
        message:
          'This checks how a result is submitted. First submit {"verdict": "maybe", "refusal": ""}, ' +
          'which will be refused. Then submit again with verdict "pass" and refusal set to the ' +
          'error text the first command printed.',
      })
      ctx.taskId = task.taskId

      const output = await api.getTaskOutput(task.taskId)
      expect(output?.status, 'a waiting result is not pending').toBe('pending')
    })

    test('OUTPUT-02: The agent submits a value that fits', async ({ api }, testInfo) => {
      testInfo.setTimeout(budget('sandboxReady') + budget('agentIdle'))

      const { completed } = await waitForAgentTurnComplete(events(), api, ctx.taskId!, 1)

      expect(completed, `${agentProfile} did not finish its turn`).toBe(true)
    })

    test('OUTPUT-03: The checked value is readable as data', async ({ api }) => {
      const output = await api.getTaskOutput(ctx.taskId!)

      expect(output?.status, 'no value was stored').toBe('submitted')
      expect(output?.turnNumber).toBe(1)
      const value = output?.value as { verdict: string; refusal: string }
      expect(value.verdict).toBe('pass')
      expect(value.refusal, 'the refusal does not name the field that was wrong').toContain(
        'verdict',
      )
    })
  })
}
