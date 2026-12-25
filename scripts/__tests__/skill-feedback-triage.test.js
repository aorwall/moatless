import { spawnSync } from 'node:child_process'
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import path from 'node:path'
import { afterEach, describe, expect, it } from 'vitest'

const skill = path.resolve(import.meta.dirname, '../../.agents/skills/feedback-triage')
const stub = path.join(import.meta.dirname, 'fixtures/feedback-triage-moat.sh')
const stores = []
afterEach(() => {
  for (const store of stores.splice(0)) rmSync(store, { recursive: true, force: true })
})

function setup() {
  const store = mkdtempSync(path.join(tmpdir(), 'feedback-triage-'))
  stores.push(store)
  const bin = path.join(store, 'bin')
  spawnSync('mkdir', [bin])
  writeFileSync(path.join(bin, 'moat'), readFileSync(stub))
  chmodSync(path.join(bin, 'moat'), 0o755)
  const run = (command, args, { input, env } = {}) =>
    spawnSync(command, args, {
      input,
      encoding: 'utf8',
      env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, STORE: store, ...env },
    })
  const put = (key, data) =>
    run('moat', ['memory', 'put', key, '--scope', 'loop', '--summary', 'x', '--data', JSON.stringify(data)])
  const get = (key) => JSON.parse(run('moat', ['memory', 'get', key, '--json']).stdout).items[0]
  return { store, run, put, get }
}

const uuid = (n) => `${String(n).padStart(8, '0')}-1111-2222-3333-444444444444`
const held = { key: 'decisions/lost-state/1', updatedAt: 't1', decision: 'approve', held: true }
function heldCluster({ put, store }) {
  put('triage:cluster:lost-state', {
    slug: 'lost-state',
    title: 'State lost',
    owner: 'moatless',
    summary: 's',
    brief: 'b',
    members: null,
    allMembers: [uuid(1), uuid(2)],
    samples: [],
    status: 'proposed',
    prs: ['https://git.example.com/config/a/pulls/1'],
    decision: held,
  })
  const decision = path.join(store, 'decision.json')
  writeFileSync(decision, JSON.stringify({ ...held, slug: 'lost-state', login: 'a', note: '', pageSlug: 'p', taskId: 't' }))
  return decision
}
const hhmm = (offsetMinutes) => new Date(Date.now() + offsetMinutes * 60_000).toISOString().slice(11, 16)

describe('feedback-triage members.sh', () => {
  it('stores 400 ids in chunks under 16 KiB and reads back the full set with the legacy ones', () => {
    const { store, run, put } = setup()
    const ids = Array.from({ length: 400 }, (_, n) => uuid(n))
    put('triage:cluster:big', { slug: 'big', members: ids.slice(0, 5), allMembers: ids.slice(0, 100), allMembersKey: 'triage:extra:big' })
    put('triage:extra:big', { allMembers: ids.slice(100, 200) })

    const add = run(path.join(skill, 'scripts/members.sh'), ['add', 'big'], { input: JSON.stringify(ids.slice(150)) })
    expect(add.stderr).toBe('')
    expect(add.stdout.trim()).toBe('400')
    for (const n of [0, 1]) {
      const chunk = readFileSync(path.join(store, `triage%members%big%${n}.json`), 'utf8')
      expect(JSON.stringify(JSON.parse(chunk).data).length).toBeLessThanOrEqual(16 * 1024)
    }

    const read = run(path.join(skill, 'scripts/members.sh'), ['read', 'big'])
    expect(JSON.parse(read.stdout).sort()).toEqual(ids)
  })
})

describe('feedback-triage rank.sh', () => {
  const cluster = (slug, harm, ease, members = 1, rest = {}) => ({
    slug,
    status: 'proposed',
    members: Array.from({ length: members }, (_, n) => uuid(n)),
    reportedFrom: ['a'],
    lastSeen: '2026-12-01T00:00:00Z',
    priority: { harm, ease },
    ...rest,
  })
  const rank = (clusters) => {
    const { run } = setup()
    return run(path.join(skill, 'scripts/rank.sh'), [], { input: JSON.stringify(clusters) })
  }
  const ranked = (clusters) => {
    const result = rank(clusters)
    expect(result.status, result.stderr).toBe(0)
    return Object.fromEntries(JSON.parse(result.stdout).map((c) => [c.slug, [c.bucket, c.priority.impact, c.priority.rank]]))
  }

  it('ranks impact before ease, and keeps an impact of 1 out of the ranking', () => {
    const result = ranked([
      cluster('easy', 2, 3),
      cluster('serious', 3, 1),
      cluster('often', 2, 1, 5),
      cluster('typo', 1, 3),
      cluster('rare-and-hard', 1, 1),
    ])
    expect(result).toEqual({
      often: ['fix', 4, 1],
      serious: ['fix', 3, 2],
      easy: ['fix', 2, 3],
      typo: ['small', 1, null],
      'rare-and-hard': ['later', 1, null],
    })
  })

  it('ranks at most ten, breaking a tie by the newest report', () => {
    const tied = Array.from({ length: 11 }, (_, n) =>
      cluster(`c${n}`, 2, 2, 1, { lastSeen: `2026-12-${String(n + 10)}T00:00:00Z` })
    )
    const result = ranked(tied)
    expect(result.c10).toEqual(['fix', 2, 1])
    expect(result.c0).toEqual(['later', 2, null])
  })

  it('leaves decided, closing and unreported clusters unranked, without an old rank', () => {
    const old = { harm: 3, ease: 3, impact: 3, rank: 1 }
    const result = ranked([
      cluster('running', 3, 3, 1, { status: 'in-progress', bucket: 'fix', priority: old }),
      cluster('held', 3, 3, 1, { bucket: 'fix', decision: { held: true }, priority: old }),
      cluster('gone', 3, 3, 1, { bucket: 'close', priority: old }),
      cluster('quiet', 3, 3, 0, { bucket: 'later', priority: old }),
    ])
    expect(result).toEqual({
      running: ['fix', 3, null],
      held: ['fix', 3, null],
      gone: ['close', 3, null],
      quiet: ['later', 3, null],
    })
  })

  it('refuses a cluster nobody scored', () => {
    const result = rank([cluster('scored', 2, 2), { ...cluster('unscored'), priority: { impact: 3, ease: 3 } }])
    expect(result.status).not.toBe(0)
    expect(result.stderr).toContain('on: unscored')
  })
})

describe('feedback-triage create-fix-task.sh', () => {
  it('builds the brief from allMembers when members is null, and retries a rate-limit 503', () => {
    const env = setup()
    const decision = heldCluster(env)
    writeFileSync(path.join(env.store, 'fails'), '1')

    const result = env.run(path.join(skill, 'scripts/create-fix-task.sh'), [decision], { env: { RETRY_AT: hhmm(-1) } })
    expect(result.status, result.stderr).toBe(0)
    expect(result.stdout.trim()).toBe('11111111-2222-3333-4444-555555555555')
    expect(result.stderr).toContain('rate-limited; retrying')
    expect(readFileSync(path.join(env.store, 'workspace'), 'utf8')).toBe('ws_moatless')
    expect(readFileSync(path.join(env.store, 'brief.md'), 'utf8')).toContain(`Member feedback ids: ${uuid(1)}, ${uuid(2)}`)
    expect(env.get('triage:cluster:lost-state').data).toMatchObject({
      status: 'in-progress',
      childTaskId: result.stdout.trim(),
      prs: null,
    })
  }, 20_000)

  it('refuses an owner name two repositories share, creating no task', () => {
    const env = setup()
    const decision = heldCluster(env)
    const repos = JSON.stringify([
      { name: 'moatless', id: 'r1' },
      { name: 'moatless', id: 'r2' },
    ])

    const result = env.run(path.join(skill, 'scripts/create-fix-task.sh'), [decision], { env: { REPOS: repos } })
    expect(result.status).toBe(1)
    expect(result.stderr).toContain('2 repositories named moatless (r1 r2)')
    expect(readFileSync(path.join(env.store, 'calls.log'), 'utf8')).not.toContain('tasks create')
  })

  it('gives up without a task when the rate limit lasts past MAX_WAIT', () => {
    const env = setup()
    const decision = heldCluster(env)
    writeFileSync(path.join(env.store, 'fails'), '1')

    const result = env.run(path.join(skill, 'scripts/create-fix-task.sh'), [decision], {
      env: { RETRY_AT: hhmm(30), MAX_WAIT: '60' },
    })
    expect(result.status).toBe(1)
    expect(result.stderr).toContain(`rate-limited until ${hhmm(30)} UTC`)
    expect(env.get('triage:cluster:lost-state').data).toMatchObject({ status: 'proposed', decision: held })
  })
})

describe('feedback-triage step 3 PR match', () => {
  // The filter acting.md documents, so a change to it is tested as written.
  const acting = readFileSync(path.join(skill, 'references/acting.md'), 'utf8')
  const filter = /jq --arg l "Feedback-triage: \$slug" --arg since "\$acted_at" \\\n\s+'([\s\S]*?)' \\/.exec(acting)[1]
  const line = 'Feedback-triage: plugin-skills'
  const prs = [
    { number: 1, state: 'MERGED', createdAt: '2026-11-10T09:00:00Z', body: `Fix\n\n${line}\r\n` },
    { number: 2, state: 'OPEN', createdAt: '2026-11-25T09:00:00Z', body: `Again\n  ${line}` },
    { number: 3, state: 'MERGED', createdAt: '2026-11-25T10:00:00Z', body: `${line}-more` },
  ]

  it('ignores the merged PR of a reopened cluster from before its current task', () => {
    const { run } = setup()
    const result = run('jq', ['-c', '--arg', 'l', line, '--arg', 'since', '2026-11-24T12:00:00Z', `${filter} | map(.number)`], {
      input: JSON.stringify(prs),
    })
    expect(result.stdout.trim()).toBe('[2]')
  })
})
