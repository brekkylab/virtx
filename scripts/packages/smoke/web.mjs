// The browser's package as a page loads it, in headless Chromium: served over HTTP from a
// project that installed it, `init()` fetches the module from beside `pkg/virtx_web.js`, and a
// call through it answers.
//
// Run from a project that installed `@brekkylab/virtx-web` and `playwright`, with Playwright's
// Chromium installed.
import fs from 'node:fs'
import http from 'node:http'
import { createRequire } from 'node:module'
import path from 'node:path'

const require = createRequire(path.join(process.cwd(), 'noop.js'))
const { chromium } = require('playwright')
const failures = []
const check = (ok, what) => {
  console.log(`${ok ? 'PASS' : 'FAIL'} ${what}`)
  if (!ok) failures.push(what)
}

// The package's own files, by the path an import names; `application/wasm`, which streaming
// compilation takes the module by.
const dir = path.dirname(require.resolve('@brekkylab/virtx-web'))
const types = { '.js': 'text/javascript', '.wasm': 'application/wasm', '.html': 'text/html' }
const server = http.createServer((req, res) => {
  const name = decodeURIComponent(new URL(req.url, 'http://localhost').pathname)
  const file = path.join(dir, name)
  if (name === '/') {
    res.writeHead(200, { 'content-type': types['.html'] })
    res.end('<!doctype html><title>smoke</title>')
  } else if (file.startsWith(dir + path.sep) && fs.existsSync(file)) {
    res.writeHead(200, { 'content-type': types[path.extname(file)] ?? 'application/octet-stream' })
    fs.createReadStream(file).pipe(res)
  } else {
    res.writeHead(404)
    res.end()
  }
})
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
const origin = `http://127.0.0.1:${server.address().port}`

// A port nothing listens at: one held and closed again. Not a fixed low port, which Chromium
// may refuse to fetch from before connecting (port 9 is `ERR_UNSAFE_PORT`).
const held = http.createServer()
await new Promise((resolve) => held.listen(0, '127.0.0.1', resolve))
const closed = `http://127.0.0.1:${held.address().port}`
await new Promise((resolve) => held.close(resolve))

const browser = await chromium.launch()
try {
  const page = await browser.newPage()
  const errors = []
  page.on('pageerror', (e) => errors.push(e.message))
  const refusals = []
  page.on('requestfailed', (r) => {
    if (r.url().startsWith(closed)) refusals.push(r.failure()?.errorText)
  })
  await page.goto(origin)
  check(true, `${await browser.version()} serves the package from ${dir}`)

  const result = await page.evaluate(async (closed) => {
    const virtx = await import('/index.js')
    await virtx.init()
    const digest = `sha256:${'0'.repeat(64)}`
    const answer = { loads: typeof virtx.Client === 'function', name: virtx.imageName(digest).type }
    // A connection refused is the one answer that needs no server.
    const client = virtx.Client.connect(closed)
    try {
      await client.listVolume()
      answer.call = 'answered'
    } catch (e) {
      answer.call = e instanceof virtx.VirtxError ? `${e.source}: ${e.message}` : String(e)
    } finally {
      await client.close()
    }
    return answer
  }, closed)
  check(result.loads, 'the package loads, and init() fetches the module beside it')
  check(result.name === 'digest', 'an image name reads as a digest')
  check(result.call.startsWith('transport: '), `a call to no server rejects: ${result.call}`)
  check(
    refusals.length > 0 && refusals.every((e) => e === 'net::ERR_CONNECTION_REFUSED'),
    `its request reached the port and was refused: ${refusals.join(', ') || 'no request'}`,
  )
  check(
    errors.length === 0,
    `the page throws nothing uncaught${errors.length ? `: ${errors.join('; ')}` : ''}`,
  )
} finally {
  await browser.close()
  server.close()
}

if (failures.length) {
  console.log(`\n${failures.length} failed`)
  process.exit(1)
}
