// A virtx client for the browser, over `virtx-core` built for `wasm32` (`src/lib.rs`), which
// `pkg/` holds as wasm-bindgen writes it. Its classes are virtx-node's (`../virtx-node/index.js`),
// copied, each call by the same name and the same JSON; what needs a host of its own -- a server
// spawned, an image to or from a file, a port forwarded -- is not here.
//
// `init()`, awaited once, loads the module before the first client.

import load, { Client as Library } from './pkg/virtx_web.js'

const utf8 = new TextEncoder()
const utf8decoder = new TextDecoder()

// Load the module, from `module` (its URL, or its bytes) or from beside `pkg/virtx_web.js`.
// Loading it again does nothing.
function init(module) {
  return load(module === undefined ? undefined : { module_or_path: module })
}

class VirtxError extends Error {
  constructor(
    message,
    status = null,
    body = null,
    source = 'client',
    code = null,
    written = null,
    reason = null,
    retryAfter = null,
  ) {
    super(message)
    this.name = 'VirtxError'
    // Where it failed: `server`, `job`, `transport` or `client`.
    this.source = source
    // The HTTP status the server refused the request with, if it did.
    this.status = status
    // The protocol's code it refused with, where it answered one: `not_found`, `in_use` and the
    // like -- what to branch on, not the message.
    this.code = code
    // The server's response body, where it was not a JSON error.
    this.body = body
    // How many bytes of a write to a job's stdin went in before its process closed the stdin
    // under it: that `409`, `ended`, alone has it.
    this.written = written
    this.reason = reason
    this.retryAfter = retryAfter
  }

  static _fromFailure(failure) {
    const delay = failure.retry_after
    return new VirtxError(
      failure.message,
      failure.status,
      failure.body,
      failure.source,
      failure.code,
      failure.written,
      failure.reason,
      Number.isSafeInteger(delay) && delay >= 0 ? delay : null,
    )
  }
}

// The members whose value is the caller's own, its keys sent and answered as they are: a JSON
// Web Token's claims, which a package's access names, and the variables an exec sets.
const VERBATIM = new Set(['claims', 'env'])

// camelCase keys to the wire's snake_case, and back, through plain objects and arrays.
function rekey(value, key) {
  if (Array.isArray(value)) return value.map((item) => rekey(item, key))
  if (value === null || typeof value !== 'object' || ArrayBuffer.isView(value)) return value
  const rekeyed = {}
  for (const [name, item] of Object.entries(value)) {
    if (item === undefined || item === null) continue
    rekeyed[key(name)] = VERBATIM.has(name) ? item : rekey(item, key)
  }
  return rekeyed
}
// The members naming each kind of entry a log of this version has. An entry of a kind a later
// version adds is passed over, its `id` still counting where a log is read from.
const SANDBOX_ENTRIES = ['stdout', 'stderr', 'truncated', 'end']
const IMAGE_ENTRIES = ['log', 'truncated', 'end']
const knownEntry = (entry, kinds) => kinds.some((kind) => kind in entry)

async function* knownEntries(entries, kinds) {
  for await (const entry of entries) if (knownEntry(entry, kinds)) yield entry
}

const snake = (name) => name.replace(/[A-Z]/g, (c) => `_${c.toLowerCase()}`)
const camel = (name) => name.replace(/_([a-z])/g, (_, c) => c.toUpperCase())

function encode(args) {
  return utf8.encode(JSON.stringify(rekey(args, snake)))
}

const DIGEST = /^(sha256:[0-9a-f]{64}|sha512:[0-9a-f]{128})$/

// `image` as the wire names one: a full `sha256:` or `sha512:` digest is a digest, any other
// string a tag. An object is taken as already named.
function imageName(image) {
  if (typeof image !== 'string') return image
  return DIGEST.test(image) ? { type: 'digest', digest: image } : { type: 'tag', tag: image }
}

// A base and the steps over it, which the server builds: `new Recipe('alpine:3.20').run('apk add
// jq')`. Each step returns the recipe, so they chain.
class Recipe {
  constructor(base, steps = []) {
    this.base = base
    this.steps = [...steps]
  }

  run(command, mounts) {
    this.steps.push(
      mounts === undefined ? { run: command } : { run_with_secrets: { command, mounts } },
    )
    return this
  }

  env(key, value) {
    this.steps.push({ env: { key, value } })
    return this
  }

  workdir(directory) {
    this.steps.push({ workdir: directory })
    return this
  }

  toJSON() {
    return { v: 1, base: this.base, steps: this.steps }
  }
}

// A job as it starts: a promise of the job, an async iterable of its log's entries, read once the
// job has started, until its `end` entry, and `complete`, the job's own once started. The job
// starts when it is made, once however it is used; leaving the loop leaves the job running.
class StartedJob extends Promise {
  // `then` and the rest answer plain promises.
  static get [Symbol.species]() {
    return Promise
  }

  constructor(executor, log) {
    super(executor)
    this._log = log
  }

  // `start()`, the request that answers the job, sent as the call returns, as a promise's work
  // is; `log`, its log by the job. Given `run()`, one iterated at once -- before that -- starts
  // the job and reads its log as one: `run` settles the job, and yields the log's entries.
  static of(start, log, run = null) {
    let started = null
    let settle = null
    const job = new StartedJob((resolve, reject) => {
      settle = { resolve, reject }
    }, log)
    job._start = () => {
      if (!started) {
        started = start()
        started.then(settle.resolve, settle.reject)
      }
    }
    job._run =
      run &&
      (() => {
        if (started) return null
        started = true
        return run(settle)
      })
    queueMicrotask(job._start)
    return job
  }

  // biome-ignore lint/suspicious/noThenProperty: a started job is awaited as the job it starts.
  then(resolved, rejected) {
    this._start?.()
    return super.then(resolved, rejected)
  }

  async complete(options) {
    return (await this).complete(options)
  }

  async *[Symbol.asyncIterator]() {
    const items = this._run?.()
    if (!items) {
      yield* this._log(await this)
      return
    }
    // Read as one with its log, a start that fails is the loop's to throw: the job's own
    // promise, rejected with it, is not left unheard -- which would end the process.
    Promise.prototype.then.call(this, undefined, () => {})
    yield* items
  }
}

// Each hold not let go of, released when its client is collected; the ending is not waited
// for.
const holds = new FinalizationRegistry((wasm) => {
  wasm.close()
})

// The `VirtxError` a call was refused with: the library's failure, as JSON text, or what the
// module itself threw.
function refused(error) {
  if (typeof error !== 'string') return error
  return VirtxError._fromFailure(JSON.parse(error))
}

// What a call's name is in the module: the C ABI's, `virtx_client_` left off.
const callName = (name) => name.slice('virtx_client_'.length)

// `auth` as `connect` takes it: JSON, or nothing for none.
const authJson = (auth) => (auth ? JSON.stringify(auth) : undefined)

// A client of one server over HTTP, made by the library built for the browser.
//
// Each method returns a promise, or an async iterable for a request that streams: a job's log.
// One that starts a job returns a `StartedJob`, both. Holds of one client are counted: `clone`
// takes another, `close` lets this one go, and the client ends with the last.
class Client {
  constructor(wasm) {
    this._wasm = wasm
    this._token = {}
    holds.register(this, wasm, this._token)
  }

  // Reach the server at `url`, its base `http` or `https` URL, sending `auth`, the credentials
  // it wants as `{ type: 'bearer', token }` or null for none, and `project`, the project every
  // request is in (the user's own without one), with every request. Refused when a token would
  // go in the clear: over `http` to any host but this machine.
  static connect(url, auth = null, project = null) {
    let wasm
    try {
      wasm = Library.connect(url, authJson(auth))
    } catch (e) {
      throw refused(e)
    }
    const client = new Client(wasm)
    try {
      client.setProject(project)
    } catch (e) {
      client.close()
      throw e
    }
    return client
  }

  // Send `auth` with every request from now on, in place of what was given at `connect`: a
  // new token, when the server's are short-lived. Refused as at `connect`, the auth unchanged.
  setAuth(auth) {
    try {
      this._held().setAuth(authJson(auth))
    } catch (e) {
      throw refused(e)
    }
  }

  // Name `project` in every request from now on. With null, none is named, for the user's own
  // project. A name no header carries throws, the project unchanged.
  setProject(project) {
    try {
      this._held().setProject(project ?? undefined)
    } catch (e) {
      throw refused(e)
    }
  }

  // Another hold of the same client.
  clone() {
    return new Client(this._held().clone())
  }

  // Let go of this hold; the last ends the client, which the promise waits for. Closing twice
  // does nothing.
  async close() {
    const wasm = this._wasm
    if (wasm === null) return
    this._wasm = null
    holds.unregister(this._token)
    await wasm.close()
  }

  _held() {
    if (this._wasm === null) throw new VirtxError('the client is closed')
    return this._wasm
  }

  async _call(name, args, raw = false, data = undefined) {
    const bytes = args === undefined ? new Uint8Array() : encode(args)
    let answer
    try {
      answer = await this._held().call(callName(name), bytes, data ?? new Uint8Array())
    } catch (e) {
      throw refused(e)
    }
    return raw ? answer : rekey(JSON.parse(utf8decoder.decode(answer)), camel)
  }

  async *_items(name, args) {
    const items = this._held().callStream(callName(name), encode(args))
    try {
      for (;;) {
        let item
        try {
          item = await items.next()
        } catch (e) {
          throw refused(e)
        }
        if (item === undefined) return
        yield rekey(JSON.parse(item), camel)
      }
    } finally {
      items.free()
    }
  }

  _imageJob(name, args) {
    return StartedJob.of(
      () => this._call(name, args).then((info) => new ImageJob(this, info)),
      (job) => job.log(),
    )
  }

  // Starts the build: the job, and its log as the job's `log`.
  buildImage(recipe, reference, secrets) {
    const declared = recipe instanceof Recipe ? recipe.toJSON() : recipe
    return this._imageJob('virtx_client_build_image', { recipe: declared, reference, secrets })
  }

  pullImage(reference, auth) {
    return this._imageJob('virtx_client_pull_image', { reference, auth })
  }

  pushImage(reference, auth) {
    return this._imageJob('virtx_client_push_image', { reference, auth })
  }

  async listImageJob() {
    const infos = await this._call('virtx_client_list_image_job')
    return infos.map((info) => new ImageJob(this, info))
  }

  async getImageJob(id) {
    return new ImageJob(this, await this._call('virtx_client_get_image_job', { id }))
  }

  listImage() {
    return this._call('virtx_client_list_image')
  }

  async tagImage(source, target) {
    await this._call('virtx_client_tag_image', { source, target })
  }

  async untagImage(reference) {
    await this._call('virtx_client_untag_image', { reference })
  }

  async removeImage(reference) {
    await this._call('virtx_client_remove_image', { reference })
  }

  pruneImage() {
    return this._call('virtx_client_prune_image')
  }

  // Every project the client has a role in.
  async listProject() {
    const infos = await this._call('virtx_client_list_project')
    return infos.map((info) => new Project(this, info))
  }

  // Makes the project `name`, the client its owner.
  async createProject(name) {
    return new Project(this, await this._call('virtx_client_create_project', { name }))
  }

  // The project `name` names -- a project of the user's by name, or any by its id -- with the
  // client's role in it.
  async getProject(name) {
    return new Project(this, await this._call('virtx_client_get_project', { name }))
  }

  async listVolume() {
    const infos = await this._call('virtx_client_list_volume')
    return infos.map((info) => new Volume(this, info))
  }

  async createVolume(name) {
    return new Volume(this, await this._call('virtx_client_create_volume', { name }))
  }

  async getVolume(name) {
    return new Volume(this, await this._call('virtx_client_get_volume', { name }))
  }

  async listSandbox() {
    const infos = await this._call('virtx_client_list_sandbox')
    return infos.map((info) => new Sandbox(this, info))
  }

  async createSandbox(image, options = {}) {
    const info = await this._call('virtx_client_create_sandbox', sandboxArgs(image, options))
    return new Sandbox(this, info)
  }

  async listPackage() {
    const infos = await this._call('virtx_client_list_package')
    return infos.map((info) => new Package(this, info))
  }

  // Each sandbox made of it is made of `image` as `createSandbox` makes one with the rest of
  // `options`; `max`, `access`, `origins` and `limits` are the package's own.
  async putPackage(name, image, options = {}) {
    const { max, access, origins, limits, ...sandbox } = options
    const args = { sandbox: sandboxArgs(image, sandbox), max, access, origins, limits }
    return new Package(this, await this._call('virtx_client_put_package', { name, args }))
  }

  async getPackage(pkg) {
    return new Package(this, await this._call('virtx_client_get_package', { package: pkg }))
  }

  // `ports` are its ports on local, each `on: 'local'`, beside those the package gives it.
  async createPackageSandbox(pkg, { name, ports } = {}) {
    const args = { package: pkg, name, ports }
    return new Sandbox(this, await this._call('virtx_client_create_package_sandbox', args))
  }

  // Those made of the package `pkg` names that this client's credentials made: a member's,
  // every one; one its access let in, those of the same issuer and subject.
  async listPackageSandbox(pkg) {
    const infos = await this._call('virtx_client_list_package_sandbox', { package: pkg })
    return infos.map((info) => new Sandbox(this, info))
  }

  async getSandbox(id) {
    return new Sandbox(this, await this._call('virtx_client_get_sandbox', { id }))
  }

  // `undefined` where no sandbox has the name.
  async findSandbox(name) {
    const info = await this._call('virtx_client_find_sandbox', { name })
    return info ? new Sandbox(this, info) : undefined
  }
}

// `await using`, where the runtime has it.
if (Symbol.asyncDispose) Client.prototype[Symbol.asyncDispose] = Client.prototype.close

// What making a sandbox of `image` as `options` say takes, as the wire has it: each of
// `volumes`' `volume` a handle or its name.
function sandboxArgs(image, options) {
  const { volumes } = options
  return {
    ...options,
    image: imageName(image),
    volumes: volumes?.map((v) =>
      v.volume instanceof Volume ? { ...v, volume: v.volume.name } : v,
    ),
  }
}

// What the server answered about something, and the client that reaches it. The client is not
// enumerable, so it reads, logs and compares as what the server answered.
function held(handle, client, info) {
  Object.defineProperty(handle, 'client', { value: client })
  Object.assign(handle, info)
}

// The files of a volume or a sandbox, at its `_root`, the `{ volume }` or `{ sandbox }` each
// request names. A path is relative to the root, as
// `dir/file.txt`.
class Files {
  _call(name, args, raw = false, data = undefined) {
    return this.client._call(name, { ...this._root, ...args }, raw, data)
  }

  // What is at `at`.
  statFile(at) {
    return this._call('virtx_client_stat_file', { path: at })
  }

  // Whether anything, a file, or a directory is at `at`.
  exists(at) {
    return this._call('virtx_client_file_exists', { path: at })
  }

  isFile(at) {
    return this._call('virtx_client_is_file', { path: at })
  }

  isDir(at) {
    return this._call('virtx_client_is_dir', { path: at })
  }

  readDir(at) {
    return this._call('virtx_client_read_dir', { path: at })
  }

  // The file at `at`, from `offset`, `length` bytes of it or all that is left, as a `Uint8Array`.
  readFile(at, offset, length) {
    return this._call('virtx_client_read_file', { path: at, offset, length }, true)
  }

  // The whole file as text, which it has to be: UTF-8.
  readText(at) {
    return this._call('virtx_client_read_text', { path: at })
  }

  // Writes `content` (a `Uint8Array` or a string, as UTF-8) as the whole file at `at`, creating
  // it if it does not exist. Its parent directory must exist. With `ifMatch`, the `etag` a stat
  // gave, the write goes only while the file still has it, and is refused with a `412`
  // otherwise.
  async writeFile(at, content, ifMatch) {
    const data = typeof content === 'string' ? utf8.encode(content) : content
    await this._call('virtx_client_write_file', { path: at, ifMatch }, false, data)
  }

  async createDir(at) {
    await this._call('virtx_client_create_dir', { path: at })
  }

  async createDirAll(at) {
    await this._call('virtx_client_create_dir_all', { path: at })
  }

  // Removes what is at `at`: a directory with everything in it. With `missingOk`, nothing being
  // there is fine, as `rm -f`; without it, a `404`.
  async removeFile(at, missingOk = false) {
    await this._call('virtx_client_remove_file', { path: at, missingOk: missingOk || undefined })
  }

  // Moves what is at `from` to `to`, replacing what is at `to` if `overwrite`, and refused if not
  // and something is there.
  async renameFile(from, to, overwrite = false) {
    await this._call('virtx_client_rename_file', { from, to, overwrite })
  }

  // Copies what is at `from` to `to`, a directory with everything in it, as `renameFile`
  // replaces what is at `to`.
  async copyFile(from, to, overwrite = false) {
    await this._call('virtx_client_copy_file', { from, to, overwrite })
  }
}

// A build, pull or push the server runs (`id`, `kind`, `reference`, `running`, `digest`,
// `error`), and the client that reaches it. Dropping it leaves the job; `remove` removes it.
class ImageJob {
  constructor(client, info) {
    held(this, client, info)
  }

  // It as the server has it now.
  async get() {
    return new ImageJob(
      this.client,
      await this.client._call('virtx_client_get_image_job', { id: this.id }),
    )
  }

  // Its log entries, from its start or after the entry numbered `after`, ending after its `end`
  // entry, or throwing the error it failed with in that entry's place.
  log(after) {
    return knownEntries(
      this.client._items('virtx_client_image_job_log', { id: this.id, after }),
      IMAGE_ENTRIES,
    )
  }

  // Follows it to its end, each line of its log printed if `print`: the digest it ended with.
  async complete({ print = false } = {}) {
    for await (const entry of this.log()) {
      if ('log' in entry && print) console.log(entry.log)
      else if ('truncated' in entry && print)
        console.error("(the log reached the server's limit; the rest is not kept)")
      else if ('end' in entry) return entry.end.digest
    }
    throw new VirtxError('the job was removed before it ended', null, null, 'job')
  }

  // Cancels it if it runs, and forgets it.
  async remove() {
    await this.client._call('virtx_client_remove_image_job', { id: this.id })
  }
}

// A volume the server holds (`name`, `size`), and the client that reaches it: its files and the
// sources in it. Dropping it leaves the volume; `remove` removes it.
class Volume extends Files {
  constructor(client, info) {
    super()
    held(this, client, info)
  }

  get _root() {
    return { volume: this.name }
  }

  // The sources in it, without their credentials.
  sources() {
    return this.client._call('virtx_client_list_volume_source', { volume: this.name })
  }

  // Adds `source` at `at` in it, a directory the source creates.
  addSource(at, source) {
    return this.client._call('virtx_client_create_volume_source', {
      volume: this.name,
      path: at,
      source,
    })
  }

  // Takes away the source at `at`, leaving what it reaches as it is.
  async removeSource(at) {
    await this.client._call('virtx_client_remove_volume_source', { volume: this.name, path: at })
  }

  // Deletes it and everything in it.
  async remove() {
    await this.client._call('virtx_client_remove_volume', { name: this.name })
  }
}

// A project the client has a role in (`id`, `name`, `owner`, `role`), and the client that reaches it: its
// members, and its removal. What is in it, a client reaches with the project set
// (`setProject`). Dropping it leaves the project; `remove` removes it.
class Project {
  constructor(client, info) {
    held(this, client, info)
  }

  // Its members, with their roles.
  members() {
    return this.client._call('virtx_client_list_project_member', { project: this.id })
  }

  // Gives `user` `role` in it, adding them if they are no member.
  setMember(user, role) {
    return this.client._call('virtx_client_set_project_member', { project: this.id, user, role })
  }

  // Takes `user`'s role in it away: theirs to do, leaving it, or an owner's.
  async removeMember(user) {
    await this.client._call('virtx_client_remove_project_member', { project: this.id, user })
  }

  // Deletes it and everything in it.
  async remove() {
    await this.client._call('virtx_client_remove_project', { name: this.id })
  }
}

// A sandbox the server holds, as making it or asking for it answered (`id`, `image`, `tag`,
// `state`, `running`, `vcpus`, `memoryMib`, `diskGib`, `createdAt`, `ports`), and the client that
// reaches it, to run processes in it and read and write its files, its root as its processes see
// it. Dropping it leaves the sandbox; `remove` removes it.
class Sandbox extends Files {
  constructor(client, info) {
    super()
    held(this, client, info)
  }

  get _root() {
    return { sandbox: this.id }
  }

  // Starts `cmd` in it, its stdin open for `writeStdin` if `stdin`, killed after `timeoutMs` if
  // given, with the variables `env` sets, in `cwd` if given: the job, and its output as its
  // `log`. Iterated before the code awaits anything else, the job is started and its log read as
  // one request, where the server answers so; the job is started on its own at the next
  // microtask otherwise, and its log is a second request.
  exec(cmd, options = {}) {
    const { client, id } = this
    const args = { ...options, sandbox: id, cmd }
    const handle = (info) => new SandboxJob(client, id, info)
    return StartedJob.of(
      () => client._call('virtx_client_exec_sandbox', args).then(handle),
      (job) => job.log(),
      async function* (settle) {
        let answered = false
        try {
          for await (const item of client._items('virtx_client_exec_sandbox_log', args)) {
            if (item.job) {
              answered = true
              settle.resolve(handle(item.job))
            } else if (knownEntry(item, SANDBOX_ENTRIES)) {
              yield item
            }
          }
          if (!answered) settle.reject(new VirtxError("the job's log ended before its job"))
        } catch (e) {
          if (!answered) settle.reject(e)
          throw e
        }
      },
    )
  }

  // Every job in it.
  async jobs() {
    const infos = await this.client._call('virtx_client_list_sandbox_job', { sandbox: this.id })
    return infos.map((info) => new SandboxJob(this.client, this.id, info))
  }

  // The job `id` in it.
  async job(id) {
    const info = await this.client._call('virtx_client_get_sandbox_job', {
      sandbox: this.id,
      job: id,
    })
    return new SandboxJob(this.client, this.id, info)
  }

  // Resizes it: its `vcpus` and `memoryMib` from its VM's next boot on, and its disk grown, never
  // shrunk, to `diskGib` as its VM next boots. Answers it as it is to be, with its `state` now.
  async resize(options = {}) {
    const info = await this.client._call('virtx_client_resize_sandbox', { ...options, id: this.id })
    return new Sandbox(this.client, info)
  }

  // Stops it, ends its jobs and forgets it, with everything it wrote outside its named volumes.
  async remove() {
    await this.client._call('virtx_client_remove_sandbox', { id: this.id })
  }
}

// A package the server keeps, as keeping it or asking for it answered, and the client that
// reaches it: what makes sandboxes of it. Dropping it leaves the package; `remove` removes it.
class Package {
  constructor(client, info) {
    held(this, client, info)
  }

  // A sandbox made of it, named `name` where one is given.
  createSandbox({ name, ports } = {}) {
    return this.client.createPackageSandbox(this.id, { name, ports })
  }

  // The sandboxes made of it that the client's credentials made.
  listSandbox() {
    return this.client.listPackageSandbox(this.id)
  }

  // The sandboxes made of it stay, each reached by who made it.
  async remove() {
    await this.client._call('virtx_client_remove_package', { package: this.id })
  }
}

// One sandbox, made of a package for whom its access lets in, and reached as they are: what an
// app's user runs processes in, reads and writes the files of, and forwards the ports of, as
// `sandbox`. Every request carries the token it was made with, which reaches the sandboxes that
// user made of the package and nothing else. The sandbox lives until `remove`: closed, this
// leaves it, to be come back to with `open` by its id.
class AppClient {
  constructor(sandbox) {
    this.sandbox = sandbox
  }

  // Make a sandbox of the package named `pkg` in the project `project`, by the project's id, on
  // the server at `url`, as `auth` lets in -- `{ type: 'bearer', token }` of the issuer its
  // access names, sent with every request from then on.
  static create(url, project, pkg, auth, { ports } = {}) {
    const args = { package: pkg, ports }
    return AppClient._open(url, project, auth, 'virtx_client_create_package_sandbox', args)
  }

  // Reach again `sandbox` in the project `project`, each by its id, one made of a package as
  // `auth` lets in.
  static open(url, project, auth, sandbox) {
    return AppClient._open(url, project, auth, 'virtx_client_get_sandbox', { id: sandbox })
  }

  // A client of the project `project` on the server at `url` with `auth`, made one of a
  // sandbox's by the library's `request`, which answers the sandbox: closed where it fails.
  static async _open(url, project, auth, request, args) {
    const client = Client.connect(url, auth, project)
    try {
      return new AppClient(new Sandbox(client, await client._call(request, args)))
    } catch (e) {
      await client.close()
      throw e
    }
  }

  // Close the client, leaving its sandbox as it is.
  async close() {
    await this.sandbox.client.close()
  }

  // Delete its sandbox, and close the client.
  async remove() {
    try {
      await this.sandbox.remove()
    } finally {
      await this.sandbox.client.close()
    }
  }
}

if (Symbol.asyncDispose) AppClient.prototype[Symbol.asyncDispose] = AppClient.prototype.close

// A process run in a sandbox (`id`, `kind`, `pid`, `cmd`, `running`, `startedAt`, `endedAt`,
// `code`, `reason`), and the client and sandbox, `sandboxId`, that reach it. Dropping it leaves
// the job; `remove` removes it.
class SandboxJob {
  constructor(client, sandbox, info) {
    Object.defineProperty(this, 'sandboxId', { value: sandbox })
    held(this, client, info)
  }

  _call(name, args) {
    return this.client._call(name, { sandbox: this.sandboxId, job: this.id, ...args })
  }

  // It as the server has it now.
  async get() {
    return new SandboxJob(
      this.client,
      this.sandboxId,
      await this._call('virtx_client_get_sandbox_job'),
    )
  }

  // Sends `signal`, a name such as `'SIGTERM'`, to its process and every one it started.
  async signal(signal) {
    await this._call('virtx_client_signal_sandbox_job', { signal })
  }

  // Writes `data`, text, to its stdin, then closes it if `eof`; resolves once written.
  async writeStdin(data, eof = false) {
    await this._call('virtx_client_write_sandbox_job_stdin', { data, eof: eof || undefined })
  }

  // Its log entries, from its start or after the entry numbered `after`, ending after its `end`
  // entry.
  log(after) {
    return knownEntries(
      this.client._items('virtx_client_sandbox_job_log', {
        sandbox: this.sandboxId,
        job: this.id,
        after,
      }),
      SANDBOX_ENTRIES,
    )
  }

  // Follows it to its end, what its process writes to stdout and stderr printed there if
  // `print`: its exit code, `128 + signal` for one a signal ended.
  async complete({ print = false } = {}) {
    for await (const entry of this.log()) {
      if ('stdout' in entry && print) console.log(entry.stdout)
      else if ('stderr' in entry && print) console.error(entry.stderr)
      else if ('truncated' in entry && print)
        console.error("(the log reached the server's limit; the rest is not kept)")
      else if ('end' in entry) return entry.end.code
    }
    throw new VirtxError('the job was removed before it ended', null, null, 'job')
  }

  // Cancels it if it runs, killing its process, and forgets it.
  async remove() {
    await this._call('virtx_client_remove_sandbox_job')
  }
}

export {
  AppClient,
  Client,
  Files,
  ImageJob,
  imageName,
  init,
  Package,
  Project,
  Recipe,
  Sandbox,
  SandboxJob,
  StartedJob,
  VirtxError,
  Volume,
}
