/**
 * Response shapes the generated `@moatless/api-client` does not carry.
 *
 * Everything declared here is either a projection the suite builds for
 * readability (the loop fixture), or an endpoint whose response type is not
 * exported by the generated client. Anything that exists upstream is imported,
 * not redeclared — the re-export block at the bottom of this file is how a test
 * gets those, so it imports every response shape from one place.
 */

export interface ListTasksFilters {
  limit?: number
  offset?: number
  status?: string
  repositoryId?: string
  tag?: string
}

export interface SearchByNameResult {
  files: Array<{ path: string; name: string }>
}

/** One account of an entry in Helm's `connections`, as the backend declares it. */
export interface DeclaredConnection {
  /** The entry's `key`: the connection id Loops name. */
  id: string
  provider: string
  /** The organization, workspace or host the entry declares first. */
  account: string
}

// Re-exported so a test imports every response shape from one place.
export type {
  AgentStatus,
  CreateRepositoryRequest,
  EffectivePluginResponse,
  FileTreeNodeDto,
  FileTreeResponse,
  GetMessagesResponse,
  ListTasksResponse,
  PluginResponse,
  PluginSkillResponse,
  RepositoryResponse,
  SandboxStatus,
  SandboxStatusFullResponse,
  TaskResponse,
  UiMessage,
  UpdateRepositoryRequest,
} from '@moatless/api-client/sandbox/model'

/** `output` of `moat tasks status --result --json`. */
export interface TaskOutput {
  turnNumber?: number
  status: 'pending' | 'submitted' | 'missing'
  value?: unknown
  refusal?: string
}
