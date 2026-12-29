// Images, volumes and their sources, sandboxes, and the jobs of images and sandboxes,
// against the fixture's `virtx-stdio`, and its `virtx-server-tcp` where a port is forwarded.

import assert from 'node:assert/strict'
import fs from 'node:fs'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { afterEach, beforeEach, describe, test } from 'node:test'

import virtx from '../index.js'

import { ALPINE, alpine, fixture, tags, unique } from './fixture.mjs'

const { Client, PortForwarder, VirtxError } = virtx

// Each test here has a client of a `virtx-stdio` of its own, closed after it.
describe('against virtx-stdio', () => {
  let client
  beforeEach(() => {
    client = Client.spawn(fixture().stdio)
  })
  afterEach(() => client.close())

  test('a sandbox is answered with its state, size, making and tag, resized, its disk never shrunk', async () => {
    await alpine(client)
    const sandbox = await client.createSandbox(ALPINE, { memoryMib: 512, diskGib: 2 })
    assert.deepEqual([sandbox.state, sandbox.running], ['up', true])
    assert.equal(sandbox.tag, ALPINE)
    assert.deepEqual([sandbox.memoryMib, sandbox.diskGib], [512, 2])
    assert.ok(Number.isInteger(sandbox.vcpus) && sandbox.vcpus > 0, `${sandbox.vcpus}`)
    assert.ok(!Number.isNaN(Date.parse(sandbox.createdAt)), sandbox.createdAt)

    const resized = await sandbox.resize({ vcpus: 2, diskGib: 3 })
    assert.ok(resized instanceof virtx.Sandbox)
    assert.equal(resized.id, sandbox.id)
    assert.deepEqual([resized.state, resized.running], ['parked', true])
    assert.deepEqual([resized.vcpus, resized.memoryMib, resized.diskGib], [2, 512, 3])
    assert.equal(resized.createdAt, sandbox.createdAt)
    await assert.rejects(sandbox.resize({ diskGib: 1 }), { status: 400 })
    await sandbox.remove()
  })

  test('a volume is created and got', async () => {
    const name = unique('volume')
    const volume = await client.createVolume(name)
    assert.equal(volume.name, name)
    assert.deepEqual(await client.getVolume(name), volume)
    await volume.remove()
    await assert.rejects(client.getVolume(name), { status: 404 })
  })

  test('a command in a sandbox is a job whose log ends with its code', async () => {
    await alpine(client)
    const volume = await client.createVolume(unique('volume'))
    const sandbox = await client.createSandbox(ALPINE, {
      diskGib: 4,
      abins: ['index'],
      ports: [8000, { port: 5173, label: 'dev server' }],
      volumes: [{ path: '/data', volume, readonly: true }, { path: '/scratch' }],
    })
    assert.deepEqual([sandbox.state, sandbox.running], ['up', true])
    assert.deepEqual(sandbox.abins, ['index'])
    assert.deepEqual(sandbox.volumes, [{ volume: volume.name, path: '/data', readonly: true }])
    assert.deepEqual(
      sandbox.ports.map(({ url, ...port }) => port),
      [
        { port: 8000, on: 'sandbox' },
        { port: 5173, on: 'sandbox', label: 'dev server' },
      ],
    )
    assert.ok(sandbox.ports.every(({ url }) => typeof url === 'string'))
    const again = await client.getSandbox(sandbox.id)
    assert.deepEqual(again.abins, ['index'])
    assert.deepEqual(again.volumes, sandbox.volumes)
    assert.equal(again.id, sandbox.id)
    // Over stdio each port's loopback address, made or asked for again.
    assert.deepEqual(again.ports, sandbox.ports)
    const found = (await client.listSandbox()).find(({ id }) => id === sandbox.id)
    assert.deepEqual(found.ports, sandbox.ports)

    const job = await sandbox.exec(['echo', 'hi'])
    assert.ok(job instanceof virtx.SandboxJob)
    assert.equal(job.sandboxId, sandbox.id)
    assert.equal(job.kind, 'exec')
    assert.deepEqual(job.cmd, ['echo', 'hi'])
    const log = await Array.fromAsync(job.log())
    assert.deepEqual(
      log.map(({ id, ...entry }) => entry),
      [{ stdout: 'hi' }, { end: { code: 0 } }],
    )
    // Read again after the first entry, from the second.
    assert.deepEqual(await Array.fromAsync(job.log(log[0].id)), log.slice(1))
    assert.equal((await job.get()).code, 0)
    const got = await client.getSandbox(sandbox.id)
    assert.equal((await got.job(job.id)).code, 0)
    assert.ok((await got.jobs()).some((j) => j.id === job.id))

    const failed = await sandbox.exec(['sh', '-c', 'echo failed >&2; exit 1'])
    assert.deepEqual(
      (await Array.fromAsync(failed.log())).map(({ id, ...entry }) => entry),
      [{ stderr: 'failed' }, { end: { code: 1 } }],
    )
    assert.equal(await job.complete(), 0)
    assert.equal(await failed.complete(), 1)

    await (await sandbox.job(job.id)).remove()
    await assert.rejects(got.job(job.id), { status: 404 })
    await sandbox.remove()
    await assert.rejects(client.getSandbox(sandbox.id), { status: 404 })
    await volume.remove()
  })

  test('a sandbox is found by its name, which no other has', async () => {
    await alpine(client)
    const name = unique('named')
    const made = await client.createSandbox(ALPINE, { name })
    assert.equal(made.name, name)
    const found = await client.findSandbox(name)
    assert.ok(found instanceof virtx.Sandbox)
    assert.equal(found.id, made.id)
    assert.equal(found.name, name)
    assert.equal(await client.findSandbox(unique('nobody')), undefined)
    await assert.rejects(client.createSandbox(ALPINE, { name }), {
      source: 'server',
      status: 409,
    })
    await made.remove()
    assert.equal(await client.findSandbox(name), undefined)
  })

  test('a job reads its stdin until it is closed', async () => {
    await alpine(client)
    const sandbox = await client.createSandbox(ALPINE)
    try {
      const cat = await sandbox.exec(['cat'], { stdin: true })
      await cat.writeStdin('one\n')
      await cat.writeStdin('two\n', true)
      const log = await Array.fromAsync(cat.log())
      assert.deepEqual(
        log.filter((entry) => 'stdout' in entry).map((entry) => entry.stdout),
        ['one', 'two'],
      )

      // Its process closes its stdin under a write: refused, saying how much of it went in.
      const cut = await sandbox.exec(['sh', '-c', 'head -c 1 >/dev/null; exec 0<&-; sleep 300'], {
        stdin: true,
      })
      const of = 1 << 20
      const refused = await cut.writeStdin('x'.repeat(of)).then(
        () => assert.fail('a write its stdin closed under is refused'),
        (error) => error,
      )
      assert.ok(refused instanceof virtx.VirtxError)
      assert.deepEqual([refused.status, refused.code], [409, 'ended'])
      assert.ok(refused.written > 0 && refused.written < of, `${refused.written} of ${of}`)
      await assert.rejects(cut.writeStdin('x'), { code: 'ended', written: null })
    } finally {
      await sandbox.remove()
    }
  })

  test('a command completed prints its output and answers its code', async (t) => {
    await alpine(client)
    const sandbox = await client.createSandbox(ALPINE)
    try {
      const cmd = ['sh', '-c', 'echo out; echo err >&2; exit 3']
      const log = t.mock.method(console, 'log', () => {})
      const error = t.mock.method(console, 'error', () => {})
      assert.equal(await sandbox.exec(cmd).complete(), 3)
      assert.equal(log.mock.callCount() + error.mock.callCount(), 0)
      assert.equal(await sandbox.exec(cmd).complete({ print: true }), 3)
      assert.deepEqual(
        log.mock.calls.map((call) => call.arguments),
        [['out']],
      )
      assert.deepEqual(
        error.mock.calls.map((call) => call.arguments),
        [['err']],
      )
    } finally {
      await sandbox.remove()
    }
  })

  test('a port on local is reached while it is forwarded', async () => {
    await alpine(client)
    const server = net.createServer((socket) => {
      socket.once('data', (line) => socket.end(Buffer.concat([Buffer.from('back '), line])))
    })
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
    const { port } = server.address()
    const ask = ['sh', '-c', `echo hi | nc -w 5 10.0.2.2 ${port}`]
    const ports = [{ port, on: 'local', label: 'answers back' }]
    const sandbox = await client.createSandbox(ALPINE, { network: false, ports })
    try {
      assert.deepEqual(sandbox.ports, ports)
      assert.deepEqual((await client.getSandbox(sandbox.id)).ports, ports)
      assert.notEqual(await sandbox.exec(ask).complete(), 0)
      const taken = await PortForwarder.open(sandbox, port, { on: 'local' })
      assert.deepEqual([taken.port, taken.on, taken.local], [port, 'local', `127.0.0.1:${port}`])
      assert.equal(await sandbox.exec(ask).complete(), 0)
      // Closed while it is waited on, it is answered so.
      const waiting = taken.waitClosed()
      taken.close()
      assert.ok((await waiting) instanceof VirtxError)
      await assert.rejects(PortForwarder.open(sandbox, port + 1, { on: 'local' }), {
        status: 404,
      })
    } finally {
      await sandbox.remove()
      server.close()
    }
  })

  test('a job is signalled', async () => {
    await alpine(client)
    const sandbox = await client.createSandbox(ALPINE)
    const sleep = await sandbox.exec(['sleep', '60'])
    assert.match(sleep.startedAt, /Z$/)
    assert.equal(sleep.endedAt, undefined)
    await sleep.signal('SIGTERM')
    const end = (await Array.fromAsync(sleep.log())).at(-1)
    assert.deepEqual(end.end, { code: 128 + 15 })
    assert.equal(await sleep.complete(), 128 + 15)
    const ended = await (await client.getSandbox(sandbox.id)).job(sleep.id)
    assert.deepEqual([ended.running, ended.reason], [false, undefined])
    assert.equal(ended.startedAt, sleep.startedAt)
    assert.ok(Date.parse(ended.endedAt) >= Date.parse(ended.startedAt), ended.endedAt)
    await sandbox.remove()
  })

  test('a process past its timeout ends with the reason', async () => {
    await alpine(client)
    const sandbox = await client.createSandbox(ALPINE)
    const sleep = await sandbox.exec(['sleep', '60'], { timeoutMs: 200 })
    const end = (await Array.fromAsync(sleep.log())).at(-1)
    assert.deepEqual(end.end, { code: 137, reason: 'timeout' })
    const ended = await sleep.get()
    assert.deepEqual([ended.code, ended.reason], [137, 'timeout'])
    await sandbox.remove()
  })

  test('an egress policy is sent with its rules, and refused without a network', async () => {
    await alpine(client)
    const egressPolicy = { rules: [{ effect: 'allow', target: { domain: 'example.com' } }] }
    const sandbox = await client.createSandbox(ALPINE, { egressPolicy })
    await sandbox.remove()
    await assert.rejects(client.createSandbox(ALPINE, { network: false, egressPolicy }), {
      status: 400,
    })
  })

  test('a process runs with the variables and in the directory it is given', async () => {
    await alpine(client)
    const sandbox = await client.createSandbox(ALPINE)
    // Each variable's name goes as it is, a camelCase one too.
    const env = { GREETING: 'hi', camelName: 'kept' }
    const script = 'echo "$GREETING $camelName"; pwd'
    const job = await sandbox.exec(['sh', '-c', script], { env, cwd: '/work' })
    const log = await Array.fromAsync(job.log())
    assert.deepEqual(
      log.filter((entry) => 'stdout' in entry).map((entry) => entry.stdout),
      ['hi kept', '/work'],
    )
    await sandbox.remove()
  })

  test('a process whose sandbox is removed ends with the reason', async () => {
    await alpine(client)
    const sandbox = await client.createSandbox(ALPINE)
    const up = await sandbox.exec(['sh', '-c', 'echo up; sleep 60'])
    const log = up.log()[Symbol.asyncIterator]()
    assert.equal((await log.next()).value.stdout, 'up')
    await sandbox.remove()
    const rest = []
    for (let next = await log.next(); !next.done; next = await log.next()) rest.push(next.value)
    assert.deepEqual(rest.at(-1).end, { code: 137, reason: 'sandbox_deleted' })
  })

  test('an image build is a job whose log ends with its digest', async () => {
    await alpine(client)
    const reference = `${unique('built')}:latest`
    const job = await client.buildImage(
      new virtx.Recipe(ALPINE).run(`echo ${reference} > /built`),
      reference,
    )
    assert.equal(job.kind, 'build')
    assert.equal(job.reference, reference)
    assert.ok(job instanceof virtx.ImageJob)
    assert.equal(job.client, client)
    const log = await Array.fromAsync(job.log())
    const digest = (await tags(client))[reference]
    assert.deepEqual(log.at(-1).end, { digest })
    assert.deepEqual(await Array.fromAsync(job.log(log[0].id)), log.slice(1))
    assert.equal((await job.get()).digest, digest)
    assert.equal(await job.complete(), digest)
    assert.equal((await client.getImageJob(job.id)).digest, digest)
    assert.ok((await client.listImageJob()).some((j) => j.id === job.id))

    await job.remove()
    await assert.rejects(job.get(), { status: 404 })
    await client.removeImage(reference)
  })

  test('a started build is iterated to its end', async () => {
    await alpine(client)
    const reference = `${unique('iterated')}:latest`
    const log = await Array.fromAsync(
      client.buildImage(new virtx.Recipe(ALPINE).run(`echo ${reference} > /built`), reference),
    )
    assert.deepEqual(log.at(-1).end, { digest: (await tags(client))[reference] })
    await client.removeImage(reference)
  })

  test('a started build completed prints its log and answers its digest', async (t) => {
    await alpine(client)
    const reference = `${unique('completed')}:latest`
    const printed = t.mock.method(console, 'log', () => {})
    const recipe = new virtx.Recipe(ALPINE).run(`echo ${reference}-step | tee /built`)
    const digest = await client.buildImage(recipe, reference).complete({ print: true })
    assert.equal((await tags(client))[reference], digest)
    assert.ok(
      printed.mock.calls.some((call) => String(call.arguments[0]).includes(`${reference}-step`)),
    )
    await client.removeImage(reference)
  })

  test('a started command is iterated to its end', async () => {
    await alpine(client)
    const sandbox = await client.createSandbox(ALPINE)
    const started = sandbox.exec(['echo', 'hi'])
    const log = await Array.fromAsync(started)
    assert.deepEqual(
      log.map(({ id, ...entry }) => entry),
      [{ stdout: 'hi' }, { end: { code: 0 } }],
    )
    // Iterated at once, read with its job: the job is the one it started, awaited after.
    const job = await started
    assert.ok(job instanceof virtx.SandboxJob)
    assert.deepEqual(job.cmd, ['echo', 'hi'])
    assert.equal((await sandbox.job(job.id)).code, 0)
    assert.deepEqual(
      (await sandbox.jobs()).map((j) => j.id),
      [job.id],
    )
    await sandbox.remove()
  })

  test('a started job awaited and iterated is one job', async () => {
    await alpine(client)
    const reference = `${unique('once')}:latest`
    const before = (await client.listImageJob()).length
    const build = client.buildImage(
      new virtx.Recipe(ALPINE).run(`echo ${reference} > /built`),
      reference,
    )
    const job = await build
    assert.equal(job.kind, 'build')
    const log = await Array.fromAsync(build)
    const digest = (await tags(client))[reference]
    assert.deepEqual(log.at(-1).end, { digest })
    assert.equal((await client.listImageJob()).length, before + 1)
    assert.equal((await client.getImageJob(job.id)).digest, digest)
    await client.removeImage(reference)
  })

  test('an image is tagged, downloaded, removed and uploaded back', async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'virtx-node-'))
    try {
      const digest = await alpine(client)
      const reference = `${unique('copy')}:1`
      await client.tagImage(ALPINE, reference)
      assert.equal((await tags(client))[reference], digest)

      const archive = path.join(dir, 'copy.tar')
      assert.deepEqual((await Array.fromAsync(client.downloadImage(reference, archive))).at(-1), {
        output: { digest },
      })
      await client.removeImage(reference)
      assert.ok(!(reference in (await tags(client))))
      assert.deepEqual((await Array.fromAsync(client.uploadImage(archive, reference))).at(-1), {
        output: { digest },
      })
      assert.equal((await tags(client))[reference], digest)

      await client.untagImage(reference)
      assert.ok(!(reference in (await tags(client))))
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })

  test('a push that fails throws its error from its log and its complete', async () => {
    await alpine(client)
    // A registry that does not resolve, so the push fails before it reaches anyone.
    const reference = `registry.invalid/${unique('pushed')}:latest`
    await client.tagImage(ALPINE, reference)
    const push = await client.pushImage(reference, { type: 'bearer', token: 'test-secret' })
    assert.equal(push.kind, 'push')
    const read = []
    const failed = await (async () => {
      try {
        for await (const entry of push.log()) read.push(entry)
      } catch (error) {
        return error
      }
    })()
    assert.ok(failed instanceof virtx.VirtxError, `${failed}`)
    assert.ok(!read.some((entry) => 'end' in entry))
    assert.equal(failed.source, 'job')
    assert.equal(failed.status, null)
    assert.equal((await push.get()).error, failed.message)
    await assert.rejects(push.complete(), { name: 'VirtxError', message: failed.message })
    await client.removeImage(reference)
  })
})

test('a forwarded port nothing listens on says so', async () => {
  const { url, token, project } = fixture()
  const client = Client.connect(url, { type: 'bearer', token }, project)
  const warned = []
  const warning = (w) => w.name === 'VirtxWarning' && warned.push(w.message)
  process.on('warning', warning)
  try {
    await alpine(client)
    const sandbox = await client.createSandbox(ALPINE, { ports: [7000] })
    // Asked for again, it forwards its port as the one made does.
    const again = await client.getSandbox(sandbox.id)
    const forwarder = await PortForwarder.open(again, 7000)
    try {
      assert.equal(forwarder.lastError, null)
      const read = await new Promise((resolve, reject) => {
        const at = forwarder.local.lastIndexOf(':')
        const socket = net.connect(
          Number(forwarder.local.slice(at + 1)),
          forwarder.local.slice(0, at),
        )
        const chunks = []
        socket.on('data', (chunk) => chunks.push(chunk))
        socket.on('end', () => resolve(Buffer.concat(chunks)))
        socket.on('error', reject)
      })
      assert.equal(read.length, 0)

      // Kept once the connection that failed has closed, and warned of: looked for a minute.
      const deadline = Date.now() + 60_000
      while (forwarder.lastError === null && Date.now() < deadline) {
        await new Promise((resolve) => setTimeout(resolve, 10))
      }
      const error = forwarder.lastError
      assert.ok(error instanceof VirtxError, 'no error was kept')
      assert.ok(
        error.message.startsWith(`port 7000, forwarded at ${forwarder.local}: `),
        error.message,
      )
      assert.match(error.message, /before the port sent a byte/)
      while (!warned.includes(error.message) && Date.now() < deadline) {
        await new Promise((resolve) => setTimeout(resolve, 10))
      }
      assert.ok(warned.includes(error.message), `not warned of: ${warned}`)
    } finally {
      forwarder.close()
      await sandbox.remove()
    }
  } finally {
    process.off('warning', warning)
    await client.close()
  }
})
