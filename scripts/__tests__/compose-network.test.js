import { readFileSync } from 'node:fs'
import path from 'node:path'
import { load } from 'js-yaml'
import { describe, expect, it } from 'vitest'

const compose = path.resolve(import.meta.dirname, '../../docker-compose')
const read = (name) => load(readFileSync(path.join(compose, name), 'utf8'))

const base = read('docker-compose.yml')
const overlays = ['docker-compose.ci.yml', 'docker-compose.e2e.yml', 'docker-compose.t3-rpc.yml']

// Sandboxes join `DOCKER_NETWORK`, which names this network under a project prefix.
const SANDBOX_NETWORK = 'moatless'

const mountsDockerSocket = (service) =>
  (service.volumes ?? []).some((volume) =>
    (typeof volume === 'string' ? volume : (volume.source ?? '')).includes('docker.sock'),
  )

describe('Docker Compose exposure', () => {
  it('defaults DOCKER_NETWORK to the sandbox network', () => {
    expect(base.services.backend.environment.DOCKER_NETWORK).toBe(
      `\${DOCKER_NETWORK:-moatless_${SANDBOX_NETWORK}}`,
    )
    expect(Object.keys(base.networks)).toContain(SANDBOX_NETWORK)
  })

  it('publishes only the backend beyond loopback', () => {
    for (const [name, service] of Object.entries(base.services)) {
      if (name === 'backend') continue
      for (const port of service.ports ?? []) {
        expect(port, name).toMatch(/^127\.0\.0\.1:/)
      }
    }
  })

  it('keeps every service but the backend off the sandbox network', () => {
    const joined = Object.entries(base.services)
      .filter(([, service]) => (service.networks ?? ['default']).includes(SANDBOX_NETWORK))
      .map(([name]) => name)
    expect(joined).toEqual(['backend'])
  })

  it('lets the backend reach Postgres', () => {
    const { backend, postgres } = base.services
    expect(backend.networks.some((network) => postgres.networks.includes(network))).toBe(true)
  })

  // The backend is the one exception: it creates the sandboxes and serves them.
  for (const file of ['docker-compose.yml', ...overlays]) {
    it(`mounts no Docker socket beside sandboxes in ${file}`, () => {
      for (const [name, service] of Object.entries(read(file).services)) {
        if (name === 'backend' || !mountsDockerSocket(service)) continue
        expect(service.networks, name).toBeDefined()
        expect(service.networks, name).not.toContain(SANDBOX_NETWORK)
      }
    })
  }
})
