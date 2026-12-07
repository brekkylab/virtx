// The browser's package as a user installs it, in Node: the module it carries loads, and a
// call through it answers.
//
// Run from a project that installed `@brekkylab/virtx-web`, so it resolves the way that
// project's code would.
import fs from 'node:fs'
import { createRequire } from 'node:module'
import path from 'node:path'
import { pathToFileURL } from 'node:url'

const require = createRequire(path.join(process.cwd(), 'noop.js'))
const failures = []
const check = (ok, what) => {
  console.log(`${ok ? 'PASS' : 'FAIL'} ${what}`)
  if (!ok) failures.push(what)
}

const main = require.resolve('@brekkylab/virtx-web')
const virtx = await import(pathToFileURL(main))
check(typeof virtx.Client === 'function', `the package loads from ${path.dirname(main)}`)

// Node's fetch takes no `file:` URL, so the module is handed over as its bytes, as a bundler
// that inlines it would.
await virtx.init(fs.readFileSync(path.join(path.dirname(main), 'pkg', 'virtx_web_bg.wasm')))
check(true, 'the module loads')

const digest = `sha256:${'0'.repeat(64)}`
check(virtx.imageName(digest).type === 'digest', 'an image name reads as a digest')

// A server nothing listens at is the one answer that needs no server.
const client = virtx.Client.connect('http://127.0.0.1:9')
try {
  await client.listVolume()
  check(false, 'a call to no server rejects')
} catch (e) {
  check(
    e instanceof virtx.VirtxError && e.source === 'transport',
    `a call to no server rejects: ${e.source}: ${e.message}`,
  )
} finally {
  await client.close()
}

if (failures.length) {
  console.log(`\n${failures.length} failed`)
  process.exit(1)
}
