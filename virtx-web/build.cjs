// Builds `virtx-web` for `wasm32-unknown-unknown` and writes the module and its bindings into
// `pkg/`, which `index.js` imports: in `release` as `npm install` and `npm pack` run it, and
// in `dev` as `npm test` does.
//
//   node build.cjs [--release]
//
// The bindings are written by `wasm-bindgen`, `$WASM_BINDGEN` or the one on `PATH`, whose
// version has to be the `wasm-bindgen` crate's in `Cargo.lock`:
// `cargo install wasm-bindgen-cli --version <it>`.

const { execFileSync } = require('node:child_process')
const fs = require('node:fs')
const path = require('node:path')

const release = process.argv.slice(2).includes('--release')
const root = path.join(__dirname, '..')

const lock = fs.readFileSync(path.join(root, 'Cargo.lock'), 'utf8')
const wanted = lock.match(/name = "wasm-bindgen"\nversion = "([^"]+)"/)[1]
const bindgen = process.env.WASM_BINDGEN || 'wasm-bindgen'
const have = execFileSync(bindgen, ['--version'], { encoding: 'utf8' }).trim().split(' ')[1]
if (have !== wanted) {
  throw new Error(
    `${bindgen} is ${have}, and the crate is ${wanted}: cargo install wasm-bindgen-cli --version ${wanted}`,
  )
}

const out = execFileSync(
  'cargo',
  [
    'build',
    '--message-format=json-render-diagnostics',
    '--manifest-path',
    path.join(__dirname, 'Cargo.toml'),
    '--target',
    'wasm32-unknown-unknown',
    ...(release ? ['--release'] : []),
  ],
  { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'], maxBuffer: 256 << 20 },
)
const built = out
  .split('\n')
  .filter((line) => line.startsWith('{'))
  .map((line) => JSON.parse(line))
  .filter((message) => message.reason === 'compiler-artifact')
  .flatMap((message) => message.filenames)
  .find((file) => path.basename(file) === 'virtx_web.wasm')
if (!built) throw new Error('cargo built no virtx_web.wasm')

const pkg = path.join(__dirname, 'pkg')
fs.rmSync(pkg, { recursive: true, force: true })
execFileSync(bindgen, ['--target', 'web', '--out-dir', pkg, built], { stdio: 'inherit' })
