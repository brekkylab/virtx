// The browser's package, against the fixture's `virtx-server-tcp`: each call reaching the server
// through the module, its arguments as JavaScript takes them, its answer as JavaScript's types,
// its log as an async iterable, and its refusal as a `VirtxError`.

import assert from 'node:assert/strict'
import fs from 'node:fs'
import { before, test } from 'node:test'

import { Client, init, Sandbox, VirtxError } from '../index.js'

// The image the sandbox here is made of, pulled unless the server has it.
const ALPINE = 'alpine:3.20'

function fixture() {
  for (const name of ['VIRTX_TEST_URL', 'VIRTX_TEST_TOKEN', 'VIRTX_TEST_PROJECT']) {
    assert.ok(process.env[name], `${name} is not set: run these with \`npm test\``)
  }
  const { VIRTX_TEST_URL: url, VIRTX_TEST_TOKEN: token, VIRTX_TEST_PROJECT: project } = process.env
  return Client.connect(url, { type: 'bearer', token }, project)
}

before(async () => {
  await init(fs.readFileSync(new URL('../pkg/virtx_web_bg.wasm', import.meta.url)))
})

test('a quota names its limit and how long to wait', () => {
  const failure = { source: 'server', status: 429, code: 'quota', message: 'denied' }
  const error = VirtxError._fromFailure({ ...failure, reason: 'requests', retry_after: 0 })
  assert.equal(error.reason, 'requests')
  assert.equal(error.retryAfter, 0)
  const other = VirtxError._fromFailure(failure)
  assert.equal(other.reason, null)
  assert.equal(other.retryAfter, null)
  const large = { ...failure, retry_after: Number.MAX_SAFE_INTEGER + 1 }
  assert.equal(VirtxError._fromFailure(large).retryAfter, null)
})

test('a refusal is a VirtxError with the server status and code', async () => {
  const client = fixture()
  try {
    await assert.rejects(client.getSandbox('no-such-sandbox'), (e) => {
      assert.ok(e instanceof VirtxError)
      assert.equal(e.source, 'server')
      assert.equal(e.status, 404)
      return true
    })
  } finally {
    await client.close()
  }
})

test('a closed client refuses its calls', async () => {
  const client = fixture()
  const other = client.clone()
  await client.close()
  await assert.rejects(client.listVolume(), /the client is closed/)
  assert.ok(Array.isArray(await other.listVolume()))
  await other.close()
})

test("the last close ends a job's log still being read", async () => {
  const client = fixture()
  if (!(await client.listImage()).some((image) => image.reference.endsWith(ALPINE))) {
    await client.pullImage(ALPINE).complete()
  }
  const sandbox = await client.createSandbox(ALPINE)
  const { id } = sandbox
  const job = await sandbox.exec(['sh', '-c', 'echo up; sleep 600'])
  const log = job.log()
  assert.equal((await log.next()).value.stdout, 'up')
  const waiting = log.next()
  const other = client.clone()
  await client.close()
  assert.ok(Array.isArray(await other.listVolume()), 'another hold keeps the client')
  await other.close()
  try {
    await assert.rejects(waiting, {
      name: 'VirtxError',
      source: 'transport',
      message: 'the call ended before it finished',
    })
  } finally {
    const cleanup = fixture()
    await (await cleanup.getSandbox(id)).remove()
    await cleanup.close()
  }
})

test("a volume's files are written and read as bytes and text", async () => {
  const client = fixture()
  const volume = await client.createVolume()
  try {
    await volume.writeFile('a.txt', 'hello world')
    await volume.writeFile('b.bin', new Uint8Array([0, 1, 255]))
    const read = await volume.readFile('a.txt', 6, 5)
    assert.ok(read instanceof Uint8Array)
    assert.equal(new TextDecoder().decode(read), 'world')
    assert.deepEqual([...(await volume.readFile('b.bin'))], [0, 1, 255])
    assert.equal(await volume.readText('a.txt'), 'hello world')
    const metadata = await volume.statFile('a.txt')
    assert.equal(metadata.isDir, false)
    assert.equal(metadata.size, 11)
    assert.deepEqual((await volume.readDir('')).map((entry) => entry.name).sort(), [
      'a.txt',
      'b.bin',
    ])
  } finally {
    await volume.remove()
    await client.close()
  }
})

test("a sandbox's job is started, its log iterated and its end answered, and it is resized", async () => {
  const client = fixture()
  if (!(await client.listImage()).some((image) => image.reference.endsWith(ALPINE))) {
    await client.pullImage(ALPINE).complete()
  }
  const sandbox = await client.createSandbox(ALPINE, { memoryMib: 512 })
  try {
    assert.deepEqual([sandbox.state, sandbox.running], ['up', true])
    assert.equal(sandbox.tag, ALPINE)
    assert.equal(sandbox.memoryMib, 512)
    assert.ok(Number.isInteger(sandbox.vcpus) && Number.isInteger(sandbox.diskGib))
    assert.ok(!Number.isNaN(Date.parse(sandbox.createdAt)), sandbox.createdAt)

    const entries = []
    for await (const entry of sandbox.exec(['sh', '-c', 'echo out; echo err >&2; exit 3'])) {
      entries.push(entry)
    }
    assert.deepEqual(
      entries.filter((entry) => 'stdout' in entry).map((entry) => entry.stdout),
      ['out'],
    )
    assert.deepEqual(
      entries.filter((entry) => 'stderr' in entry).map((entry) => entry.stderr),
      ['err'],
    )
    assert.equal(entries.at(-1).end.code, 3)

    // Each variable's name goes as it is, a camelCase one too.
    const placed = []
    const env = { GREETING: 'hi', camelName: 'kept' }
    const script = 'echo "$GREETING $camelName"; pwd'
    for await (const entry of sandbox.exec(['sh', '-c', script], { env, cwd: '/work' })) {
      placed.push(entry)
    }
    assert.deepEqual(
      placed.filter((entry) => 'stdout' in entry).map((entry) => entry.stdout),
      ['hi kept', '/work'],
    )

    const job = await sandbox.exec(['true'])
    assert.equal(await job.complete(), 0)
    const ended = await job.get()
    assert.equal(ended.running, false)
    assert.equal(ended.startedAt, job.startedAt)
    assert.ok(Date.parse(ended.endedAt) >= Date.parse(ended.startedAt), ended.endedAt)

    const resized = await sandbox.resize({ vcpus: 1 })
    assert.ok(resized instanceof Sandbox)
    assert.equal(resized.id, sandbox.id)
    assert.deepEqual([resized.state, resized.running], ['parked', true])
    assert.deepEqual([resized.vcpus, resized.memoryMib], [1, 512])
    assert.equal(resized.createdAt, sandbox.createdAt)
  } finally {
    await sandbox.remove()
    await client.close()
  }
})
