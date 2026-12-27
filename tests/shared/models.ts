/** The models the suite runs its agents on: the cheapest each vendor offers. */

export const CLAUDE_MODEL = 'haiku'
export const CODEX_MODEL = 'gpt-6-luna'

/** The same models by the vendor-qualified ids Pi and mini-swe-agent take. */
export const VENDORED_MODEL = {
  anthropic: 'anthropic/claude-haiku-5-5',
  openai: `openai/${CODEX_MODEL}`,
} as const

/**
 * The model for a task that names none, or `undefined` to leave the choice to
 * the backend. The deployment's own default costs many times as much.
 */
export function defaultModel(agentProfile: string): string | undefined {
  if (agentProfile === 'codex') return CODEX_MODEL
  return ['claude-code', 'claude-code-cli', 'claude-code-tui'].includes(agentProfile)
    ? CLAUDE_MODEL
    : undefined
}
